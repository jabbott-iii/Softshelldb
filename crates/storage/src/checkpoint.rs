// Copyright 2026 Joseph Anthony Abbott III
//
// Licensed under the Apache License, Version 2.0 (the "License");
// you may not use this file except in compliance with the License.
// You may obtain a copy of the License at
//
//     http://www.apache.org/licenses/LICENSE-2.0
//
// Unless required by applicable law or agreed to in writing, software
// distributed under the License is distributed on an "AS IS" BASIS,
// WITHOUT WARRANTIES OR CONDITIONS OF ANY KIND, either express or implied.
// See the License for the specific language governing permissions and
// limitations under the License.

//! Checkpoints: [`Storage::checkpoint`] writes a copy of the database, as
//! of one snapshot, into another directory, where it opens as a database.
//!
//! The copy is built from a snapshot at the visible sequence number,
//! which pins the snapshot's version, so no compaction deletes the files
//! it lists while they are copied, and its memtables:
//!
//! 1. Each SST file of the version is copied, byte for byte, through the
//!    `Vfs`, and synced. Every commit a flushed file holds was visible
//!    before the flush, because a memtable switch syncs the WAL first, so
//!    the version holds no commit past the snapshot.
//! 2. Each memtable, oldest first, is written to a new level-0 SST file,
//!    with only the versions at or before the snapshot's sequence number.
//!    A memtable holds commits appended after the snapshot too, which a
//!    flush would copy, so the checkpoint writes the memtables itself
//!    instead of flushing them.
//! 3. A manifest that lists those files, with the snapshot's sequence
//!    number as its last one, `IDENTITY` with the same database ID, and
//!    `CURRENT` are written and synced, `CURRENT` last.
//!
//! The copy has no WAL segment: every commit it holds is in its SST files.
//! Commits, flushes, and compactions go on while it is written. A
//! checkpoint that fails leaves the destination without `CURRENT`, so it
//! doesn't open as a database; delete it and try again.
//!
//! [`Storage::checkpoint`]: crate::db::Storage::checkpoint

#![deny(clippy::indexing_slicing, clippy::arithmetic_side_effects)]

use std::path::Path;

use softshell_core::limits::Limits;
use softshell_platform::vfs::Vfs;

use crate::error::{CorruptionDetail, InvalidInput, StorageError};
use crate::key::Sequence;
use crate::manifest::{
    ManifestWriter, VersionEdit, corruption, edit_error, manifest_name, write_current,
    write_identity,
};
use crate::memtable::MemTable;
use crate::sst::{TableOptions, TableWriter, table_name};
use crate::tree::Tree;
use crate::version::{FileMeta, Level, Version, VersionSet};

/// The most bytes a copy reads and writes at a time.
const COPY_CHUNK_BYTES: usize = 1024 * 1024;

/// What a snapshot pins: its sequence number, its memtables, newest first,
/// and its version.
pub(crate) struct Pinned<'a> {
    pub(crate) sequence: Sequence,
    pub(crate) memtables: &'a [MemTable],
    pub(crate) version: &'a Version,
}

/// Writes a checkpoint of the database whose tree is `tree`, as of `at`,
/// into `dest`, as the [module docs](self) describe. `limits` are the
/// database's.
///
/// # Errors
///
/// - [`InvalidInput::DestinationNotEmpty`] when `dest` holds anything.
/// - [`StorageError::Corruption`] with [`CorruptionDetail::DiffersFromManifest`]
///   when an SST file to copy isn't the size the manifest records.
/// - [`StorageError::Io`] when a file can't be read, written, or synced.
/// - [`StorageError::Limit`] when a memtable's versions don't fit one SST
///   file under `limits`.
pub(crate) fn write(
    tree: &Tree,
    limits: &Limits,
    at: &Pinned<'_>,
    dest: &Path,
) -> Result<(), StorageError> {
    let vfs = tree.vfs();
    vfs.create_dir_all(dest).map_err(StorageError::Io)?;
    if !vfs.list_dir(dest).map_err(StorageError::Io)?.is_empty() {
        return Err(StorageError::InvalidInput(
            InvalidInput::DestinationNotEmpty,
        ));
    }
    let mut edit = VersionEdit::new();
    for (level, file) in at.version.all_files() {
        copy_table(vfs, tree.dir(), dest, file)?;
        edit.add_file(level, FileMeta::clone(file));
    }
    for memtable in at.memtables.iter().rev() {
        if let Some(file) = write_memtable(tree, limits, memtable, at.sequence, dest)? {
            edit.add_file(Level::ZERO, file);
        }
    }
    let manifest_number = tree.take_file_number()?;
    let manifest_path = dest.join(manifest_name(manifest_number));
    // The tree took it, so the tree's next number is already past it.
    let next = manifest_number.saturating_add(1);
    // No WAL segment: the next open finds none at or past `next`, so it
    // replays nothing, and starts its own segment.
    edit.set_log_number(next);
    edit.set_next_file_number(next);
    edit.set_last_sequence(at.sequence);
    let mut versions = VersionSet::new();
    // Only a bug makes this fail: the files are a live version's, which
    // the version set checked, and memtable files hold no version past
    // `at.sequence`.
    versions
        .apply(&edit)
        .map_err(|err| edit_error(&manifest_path, 0, err))?;
    let database = tree.database();
    write_identity(vfs, dest, database)?;
    ManifestWriter::create(vfs, dest, manifest_number, database, &versions)?;
    write_current(vfs, dest, manifest_number)
}

/// Copies SST file `file` from `dir` into `dest`, and syncs the copy.
fn copy_table(vfs: &dyn Vfs, dir: &Path, dest: &Path, file: &FileMeta) -> Result<(), StorageError> {
    let name = table_name(file.number);
    let from = dir.join(&name);
    let source = vfs.open_read(&from).map_err(StorageError::Io)?;
    let len = source.len();
    if len != file.size {
        return Err(corruption(&from, 0, CorruptionDetail::DiffersFromManifest));
    }
    let mut target = vfs
        .create_new(&dest.join(&name))
        .map_err(StorageError::Io)?;
    let mut chunk = vec![0; COPY_CHUNK_BYTES];
    let mut offset = 0_u64;
    while offset < len {
        let left = len.saturating_sub(offset);
        // Shrinks only for the last chunk.
        chunk.truncate(usize::try_from(left).unwrap_or(usize::MAX));
        source
            .read_exact_at(offset, &mut chunk)
            .map_err(StorageError::Io)?;
        target.append(&chunk).map_err(StorageError::Io)?;
        // The chunk is at most `left`, so this stays at or below `len`.
        offset = offset.saturating_add(u64::try_from(chunk.len()).unwrap_or(u64::MAX));
    }
    target.sync_data().map_err(StorageError::Io)
}

/// Writes the versions of `memtable` at or before `upto` to a new level-0
/// SST file in `dest`, numbered from the tree, and returns what the
/// manifest records about it; `None` when `memtable` holds none.
fn write_memtable(
    tree: &Tree,
    limits: &Limits,
    memtable: &MemTable,
    upto: Sequence,
    dest: &Path,
) -> Result<Option<FileMeta>, StorageError> {
    let mut entries = memtable
        .iter()
        .filter(|entry| entry.sequence() <= upto)
        .peekable();
    if entries.peek().is_none() {
        return Ok(None);
    }
    let number = tree.take_file_number()?;
    let mut writer =
        TableWriter::create(tree.vfs(), dest, number, TableOptions::default(), limits)?;
    for entry in entries {
        writer.add(entry.user_key(), entry.sequence(), entry.value())?;
    }
    let info = writer.finish()?;
    Ok(Some(FileMeta::from_table(number, &info)))
}
