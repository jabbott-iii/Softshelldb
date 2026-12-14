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

//! Recovery: what opening a database reads, replays, and writes before the
//! first commit.
//!
//! 1. Empty `tmp/`, which holds only files a crash or a failure cut short.
//! 2. Read `IDENTITY` and `CURRENT`, and replay the manifest `CURRENT`
//!    names. A directory with no `CURRENT` is a new database, unless it
//!    holds a WAL segment or an SST file. A new database keeps an
//!    `IDENTITY` an interrupted first open wrote, or writes one.
//! 3. Check that every SST file the manifest lists exists, and so does the
//!    WAL segment its `log_number` names, unless no later segment does.
//!    Then replay every WAL segment at or past `log_number` into a fresh
//!    memtable, and flush it to a level-0 SST file.
//! 4. Write a new manifest holding the new version, with `log_number`
//!    past every replayed segment, and point `CURRENT` at it. Only then
//!    create the new WAL segment, so a torn tail is always in the last
//!    segment that replay reads.
//! 5. Delete every WAL segment, manifest, and SST file the new version
//!    doesn't need, logging each name.

#![deny(clippy::indexing_slicing, clippy::arithmetic_side_effects)]

use std::collections::BTreeSet;
use std::hash::{BuildHasher, RandomState};
use std::io;
use std::path::Path;

use softshell_core::clock::SystemClock;
use softshell_core::id::{Id, IdGenerator};
use softshell_core::limits::Limits;
use softshell_core::log;
use softshell_core::rng::Pcg32;
use softshell_platform::error::VfsErrorKind;
use softshell_platform::vfs::Vfs;

use crate::error::{CorruptionDetail, StorageError};
use crate::key::Sequence;
use crate::manifest::{
    CURRENT_FILE, IDENTITY_FILE, ManifestWriter, VersionEdit, corruption, edit_error,
    manifest_name, parse_manifest_name, parse_number, read_current, read_identity, read_manifest,
    write_current, write_identity,
};
use crate::memtable::MemTable;
use crate::sst::{TMP_DIR, table_name};
use crate::tree::write_table;
use crate::version::{Level, VersionSet};
use crate::wal::{Replayer, SegmentHeader, SegmentWriter, segment_name};

/// What recovery leaves for the open database.
pub(crate) struct Recovered {
    /// The database's ID, from `IDENTITY`.
    pub(crate) database: Id,
    /// The version the new manifest records.
    pub(crate) versions: VersionSet,
    /// The new manifest.
    pub(crate) manifest: ManifestWriter,
    /// The new WAL segment, empty but for its header.
    pub(crate) wal: SegmentWriter,
    /// The last sequence number recovered: the next commit's first is one
    /// more.
    pub(crate) last: Sequence,
}

/// The engine's files that a directory listing found, by kind.
#[derive(Debug, Default)]
struct Listing {
    segments: BTreeSet<u64>,
    tables: BTreeSet<u64>,
    manifests: BTreeSet<u64>,
    current: bool,
    identity: bool,
}

/// Recovers the database in `dir`, or creates one if `dir` holds none, as
/// the [module docs](self) describe. The caller holds `LOCK`.
pub(crate) fn recover(
    vfs: &dyn Vfs,
    dir: &Path,
    limits: &Limits,
) -> Result<Recovered, StorageError> {
    empty_tmp(vfs, dir)?;
    let listing = list(vfs, dir)?;
    let (database, mut versions) = if listing.current {
        let database = read_identity(vfs, dir)?;
        let number = read_current(vfs, dir)?;
        let manifest = read_manifest(vfs, &dir.join(manifest_name(number)), database, limits)?;
        (database, manifest.versions)
    } else {
        if !listing.segments.is_empty() || !listing.tables.is_empty() {
            return Err(corruption(
                &dir.join(CURRENT_FILE),
                0,
                CorruptionDetail::MissingFile,
            ));
        }
        let database = if listing.identity {
            read_identity(vfs, dir)?
        } else {
            let database = random_id();
            write_identity(vfs, dir, database)?;
            database
        };
        (database, VersionSet::new())
    };
    for &number in listing
        .segments
        .iter()
        .chain(&listing.tables)
        .chain(&listing.manifests)
    {
        versions.mark_file_number_used(number);
    }
    if let Some((_, missing)) = versions
        .current()
        .all_files()
        .find(|(_, file)| !listing.tables.contains(&file.number))
    {
        return Err(corruption(
            &dir.join(table_name(missing.number)),
            0,
            CorruptionDetail::MissingFile,
        ));
    }

    // Every WAL segment is created before an edit names it, except the one
    // recovery creates after `CURRENT` names its manifest, and a flush
    // syncs its edit before it removes the segments the edit makes
    // obsolete. So the segment `log_number` names is missing only after a
    // crash cut recovery short, when no later segment exists either. A later
    // one means that the edit that removed it is gone from a damaged
    // manifest, and replaying without it would lose the commits it flushed.
    let log_number = versions.log_number();
    if !listing.segments.contains(&log_number)
        && listing.segments.range(log_number..).next().is_some()
    {
        return Err(corruption(
            &dir.join(segment_name(log_number)),
            0,
            CorruptionDetail::MissingFile,
        ));
    }

    let replayed: BTreeSet<u64> = listing.segments.range(log_number..).copied().collect();
    let mut memtable = MemTable::new();
    let mut replayer = Replayer::new(database, versions.last_sequence(), *limits);
    replayer.replay(vfs, dir, &replayed, |first, batch| {
        memtable.apply(first, &batch).map(|_| ())
    })?;
    let last = replayer.last_sequence();

    let mut edit = VersionEdit::new();
    if !memtable.is_empty() {
        let number = versions.take_file_number();
        edit.add_file(
            Level::ZERO,
            write_table(vfs, dir, number, &memtable, limits)?,
        );
    }
    let segment = versions.take_file_number();
    let manifest_number = versions.take_file_number();
    edit.set_log_number(segment);
    edit.set_last_sequence(last);
    edit.set_next_file_number(versions.next_file_number());
    // Only a bug makes this fail: the file is new, and `last` covers it.
    versions
        .apply(&edit)
        .map_err(|err| edit_error(&dir.join(manifest_name(manifest_number)), 0, err))?;
    let manifest = ManifestWriter::create(vfs, dir, manifest_number, database, &versions)?;
    write_current(vfs, dir, manifest_number)?;
    let wal = SegmentWriter::create(
        vfs,
        dir,
        SegmentHeader {
            database,
            number: segment,
        },
    )?;

    for &number in &listing.segments {
        remove(
            vfs,
            &dir.join(segment_name(number)),
            "its commits are in SST files",
        )?;
    }
    for &number in listing.manifests.iter().filter(|&&n| n != manifest_number) {
        remove(
            vfs,
            &dir.join(manifest_name(number)),
            "`CURRENT` doesn't name it",
        )?;
    }
    for &number in &listing.tables {
        if versions.current().level_of(number).is_none() {
            remove(
                vfs,
                &dir.join(table_name(number)),
                "the manifest doesn't list it",
            )?;
        }
    }
    Ok(Recovered {
        database,
        versions,
        manifest,
        wal,
        last,
    })
}

/// Deletes every file in `dir/tmp/`: SST files whose flush failed or was
/// cut short, and `CURRENT` or `IDENTITY` files never renamed into place.
fn empty_tmp(vfs: &dyn Vfs, dir: &Path) -> Result<(), StorageError> {
    let tmp = dir.join(TMP_DIR);
    let names = match vfs.list_dir(&tmp) {
        Ok(names) => names,
        Err(err) if err.kind() == VfsErrorKind::Io(io::ErrorKind::NotFound) => return Ok(()),
        Err(err) => return Err(StorageError::Io(err)),
    };
    for name in names {
        remove(vfs, &tmp.join(name), "a write never finished it")?;
    }
    Ok(())
}

/// The engine's files in `dir`. It ignores every other name, so files a
/// user put there stay.
fn list(vfs: &dyn Vfs, dir: &Path) -> Result<Listing, StorageError> {
    let mut listing = Listing::default();
    for name in vfs.list_dir(dir).map_err(StorageError::Io)? {
        let Some(name) = name.to_str() else {
            continue;
        };
        if name == CURRENT_FILE {
            listing.current = true;
        } else if name == IDENTITY_FILE {
            listing.identity = true;
        } else if let Some(number) = parse_manifest_name(name) {
            listing.manifests.insert(number);
        } else if let Some(number) = name.strip_suffix(".wal").and_then(parse_number) {
            listing.segments.insert(number);
        } else if let Some(number) = name.strip_suffix(".sst").and_then(parse_number) {
            listing.tables.insert(number);
        }
    }
    Ok(listing)
}

/// Deletes `path`, a file the database no longer needs, and logs it at
/// `info` with `why`.
fn remove(vfs: &dyn Vfs, path: &Path, why: &str) -> Result<(), StorageError> {
    vfs.remove(path).map_err(StorageError::Io)?;
    log::info!("deleted {}: {why}", path.display());
    Ok(())
}

/// A random database ID. Its random bits come from a [`Pcg32`] seeded by
/// the standard library's [`RandomState`], whose keys the standard library
/// seeds from the OS on every target. `OsEntropy` would be the usual
/// source, but it is built on Linux only until roadmap tasks M1.3 and M1.4.
/// The ID needs to be unlikely to collide, not secret.
fn random_id() -> Id {
    let seed = |n: u64| RandomState::new().hash_one(n);
    let entropy = Pcg32::new(seed(0), seed(1));
    IdGenerator::new(SystemClock, entropy)
        .next_id()
        .expect("a `Pcg32` never fails as an `Entropy` source")
}
