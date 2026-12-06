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

//! `sst`: whole SST files through the public API. The writer and the reader
//! are checked against a model, a `BTreeMap` of every version; files built
//! by hand, block by block, check that the reader rejects each kind of
//! damage with the error the docs give, and rejects a handle outside the
//! file or over the limit before it reads the block; and every changed or
//! cut-off byte of a file written by the writer is caught.

#![expect(
    clippy::indexing_slicing,
    reason = "test code indexes with known-good values"
)]

use std::cmp::Reverse;
use std::collections::BTreeMap;
use std::ffi::OsString;
use std::io;
use std::ops::{Bound, RangeBounds};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};

use softshell_codec::slz;
use softshell_core::crc32c;
use softshell_core::error::CoreError;
use softshell_core::limits::Limits;
use softshell_core::rng::Pcg32;
use softshell_core::testing::check_sized;
use softshell_platform::error::{VfsError, VfsErrorKind};
use softshell_platform::mem::MemVfs;
use softshell_platform::vfs::{FileLock, RandomAccessFile, Vfs, WritableFile};
use softshell_storage::bloom::FilterBuilder;
use softshell_storage::error::{CorruptionDetail, InvalidInput, Location, Measure, StorageError};
use softshell_storage::key::{InternalKey, Sequence, ValueKind};
use softshell_storage::sst::{
    BlockBuilder, BlockHandle, Compression, FOOTER_BYTES, Footer, Part, SstError, Table,
    TableEntry, TableOptions, TableProperties, TableWriter,
};

/// A version as the tests compare it: its user key, its sequence number,
/// and a put's value, or `None` for a tombstone.
type Version = (Vec<u8>, u64, Option<Vec<u8>>);

/// Each version's value, or `None` for a tombstone, under its user key
/// and its sequence number, newest first.
type Versions = BTreeMap<(Vec<u8>, Reverse<u64>), Option<Vec<u8>>>;

fn seq(n: u64) -> Sequence {
    Sequence::new(n).expect("the tests use sequence numbers below `Sequence::MAX`")
}

fn to_u64(n: usize) -> u64 {
    u64::try_from(n).expect("a `usize` fits a `u64` on the 64-bit targets")
}

fn to_usize(n: u64) -> usize {
    usize::try_from(n).expect("the tests' sizes fit a `usize`")
}

fn dir() -> &'static Path {
    Path::new("db")
}

/// A `MemVfs` with the database's directory.
fn mem() -> MemVfs {
    let vfs = MemVfs::new();
    vfs.create_dir_all(dir())
        .expect("a `MemVfs` creates any directory");
    vfs
}

fn options(block_bytes: usize, compression: Compression) -> TableOptions {
    let mut options = TableOptions::default();
    options.block_bytes = block_bytes;
    options.compression = compression;
    options
}

fn version(entry: &TableEntry) -> Version {
    (
        entry.user_key().to_vec(),
        entry.sequence().get(),
        entry.value().map(<[u8]>::to_vec),
    )
}

/// Writes `versions` to SST file `number` in `vfs`.
fn write(
    vfs: &dyn Vfs,
    number: u64,
    versions: &Versions,
    options: TableOptions,
    limits: &Limits,
) -> Result<PathBuf, StorageError> {
    let mut writer = TableWriter::create(vfs, dir(), number, options, limits)?;
    for ((user_key, Reverse(sequence)), value) in versions {
        writer.add(user_key, seq(*sequence), value.as_deref())?;
    }
    Ok(writer.finish()?.path)
}

/// Opens the file at `path` and reads every version, forward.
fn read_all(vfs: &dyn Vfs, path: &Path, limits: &Limits) -> Result<Vec<Version>, StorageError> {
    let table = Table::open(vfs, path, limits)?;
    table
        .iter()
        .map(|entry| entry.map(|e| version(&e)))
        .collect()
}

/// Puts a file of `bytes` at `path`.
fn put_file(vfs: &dyn Vfs, path: &Path, bytes: &[u8]) {
    let mut file = vfs.create_new(path).expect("the test puts each file once");
    file.append(bytes).expect("a `MemVfs` file takes any bytes");
}

// The model.

/// Every version in `versions` whose user key is in `user_keys`, in order.
fn model_range(versions: &Versions, user_keys: (Bound<&[u8]>, Bound<&[u8]>)) -> Vec<Version> {
    versions
        .iter()
        .filter(|((key, _), _)| user_keys.contains(key.as_slice()))
        .map(|((key, Reverse(sequence)), value)| (key.clone(), *sequence, value.clone()))
        .collect()
}

/// The newest version of `user_key` at or below `at`.
fn model_get(versions: &Versions, user_key: &[u8], at: u64) -> Option<Version> {
    versions
        .range((user_key.to_vec(), Reverse(at))..)
        .next()
        .filter(|((key, _), _)| key == user_key)
        .map(|((key, Reverse(sequence)), value)| (key.clone(), *sequence, value.clone()))
}

/// A user key of up to 3 bytes from 4, so that versions of one key and
/// keys that are prefixes of each other are common, or now and then a
/// longer key of any bytes.
fn random_key(rng: &mut Pcg32) -> Vec<u8> {
    const BYTES: [u8; 4] = [0x00, b'a', b'b', 0xFF];
    if rng.range(0..16) == 0 {
        let len = rng.range(4..13);
        return (0..len).map(|_| rng.next_u32().to_le_bytes()[0]).collect();
    }
    let len = rng.range(0..4);
    (0..len).map(|_| BYTES[to_usize(rng.range(0..4))]).collect()
}

/// A value: random bytes, or a run of one byte that SLZ compresses.
fn random_value(rng: &mut Pcg32) -> Vec<u8> {
    let len = match rng.range(0..8) {
        0 => rng.range(100..600),
        _ => rng.range(0..24),
    };
    if rng.range(0..2) == 0 {
        vec![b'z'; to_usize(len)]
    } else {
        (0..len).map(|_| rng.next_u32().to_le_bytes()[0]).collect()
    }
}

/// A random bound for one end of a range.
fn random_bound(rng: &mut Pcg32) -> Bound<Vec<u8>> {
    match rng.range(0..5) {
        0 => Bound::Unbounded,
        1 | 2 => Bound::Included(random_key(rng)),
        _ => Bound::Excluded(random_key(rng)),
    }
}

#[derive(Debug)]
struct Case {
    versions: Versions,
    block_bytes: usize,
    compression: Compression,
    /// The seed of the reads.
    reads: u64,
}

fn case(rng: &mut Pcg32, size: u32) -> Case {
    let mut versions = Versions::new();
    // At least one version: an SST is never empty.
    for _ in 0..=size * 4 {
        let value = (rng.range(0..4) != 0).then(|| random_value(rng));
        versions.insert((random_key(rng), Reverse(rng.range(0..2_000))), value);
    }
    Case {
        versions,
        block_bytes: to_usize(rng.range(1..1_500)),
        compression: if rng.range(0..2) == 0 {
            Compression::None
        } else {
            Compression::Slz
        },
        reads: rng.next_u64(),
    }
}

/// Checks that the file the writer made of `case` reads as the model does.
fn compare(case: &Case) -> Result<(), String> {
    let vfs = mem();
    let limits = Limits::default();
    let opts = options(case.block_bytes, case.compression);
    let path = write(&vfs, 1, &case.versions, opts, &limits).map_err(|e| e.to_string())?;
    let table = Table::open(&vfs, &path, &limits).map_err(|e| e.to_string())?;
    let versions = &case.versions;

    let properties = table.properties();
    let (Some((first, _)), Some((last, _))) =
        (versions.first_key_value(), versions.last_key_value())
    else {
        return Err("a case always has a version".into());
    };
    let sequences = versions.keys().map(|(_, Reverse(s))| *s);
    if properties.entries != to_u64(versions.len())
        || properties.smallest.user_key() != first.0
        || properties.smallest.sequence().get() != first.1.0
        || properties.largest.user_key() != last.0
        || properties.largest.sequence().get() != last.1.0
        || Some(properties.smallest_sequence.get()) != sequences.clone().min()
        || Some(properties.largest_sequence.get()) != sequences.max()
        || vfs.file_size(&path).ok() != Some(table.file_bytes())
    {
        return Err(format!("{table:?} disagrees with the model"));
    }

    let everything = model_range(versions, (Bound::Unbounded, Bound::Unbounded));
    let forward = table
        .iter()
        .map(|e| e.map(|e| version(&e)))
        .collect::<Result<Vec<_>, _>>()
        .map_err(|e| e.to_string())?;
    if forward != everything {
        return Err("iterating forward differs from the model".into());
    }
    let backward = table
        .iter()
        .rev()
        .map(|e| e.map(|e| version(&e)))
        .collect::<Result<Vec<_>, _>>()
        .map_err(|e| e.to_string())?;
    if !backward.iter().eq(everything.iter().rev()) {
        return Err("iterating backward differs from the model".into());
    }
    for (user_key, _) in versions.keys() {
        if !table.may_contain(user_key) {
            return Err(format!("the filter misses `{}`", user_key.escape_ascii()));
        }
    }

    let mut rng = Pcg32::new(case.reads, 0);
    for _ in 0..100 {
        let key = random_key(&mut rng);
        let at = match rng.range(0..4) {
            0 => 0,
            1 => Sequence::MAX.get(),
            _ => rng.range(0..2_001),
        };
        let found = table
            .get(&key, seq(at))
            .map_err(|e| e.to_string())?
            .map(|e| version(&e));
        let expected = model_get(versions, &key, at);
        if found != expected {
            return Err(format!(
                "get `{}` at {at}: {found:?}, expected {expected:?}",
                key.escape_ascii()
            ));
        }
    }

    for _ in 0..12 {
        let start = random_bound(&mut rng);
        let end = random_bound(&mut rng);
        let bounds = (
            start.as_ref().map(Vec::as_slice),
            end.as_ref().map(Vec::as_slice),
        );
        let expected = model_range(versions, bounds);
        // From both ends at once, in a random order: each version comes
        // out once, and the iterator stays ended.
        let mut iter = table.range(bounds);
        let mut front = Vec::new();
        let mut back = Vec::new();
        loop {
            let next = if rng.range(0..2) == 0 {
                iter.next().map(|e| e.map(|e| front.push(version(&e))))
            } else {
                iter.next_back().map(|e| e.map(|e| back.push(version(&e))))
            };
            match next {
                None => break,
                Some(result) => result.map_err(|e| e.to_string())?,
            }
        }
        if iter.next().is_some() || iter.next_back().is_some() {
            return Err(format!("range {bounds:?} went on after it ended"));
        }
        front.extend(back.into_iter().rev());
        if front != expected {
            return Err(format!(
                "range {bounds:?} from both ends: {front:?}, expected {expected:?}"
            ));
        }
    }
    Ok(())
}

#[test]
fn sst_model() {
    check_sized(
        "an SST file reads back every version the writer took, as the model does",
        60,
        case,
        compare,
    );
}

// The writer.

/// Versions of `a` at 9, 5 (a tombstone), and 2, and of `b` at 7.
fn small() -> Versions {
    let mut versions = Versions::new();
    versions.insert((b"a".to_vec(), Reverse(9)), Some(b"nine".to_vec()));
    versions.insert((b"a".to_vec(), Reverse(5)), None);
    versions.insert((b"a".to_vec(), Reverse(2)), Some(b"two".to_vec()));
    versions.insert((b"b".to_vec(), Reverse(7)), Some(Vec::new()));
    versions
}

#[test]
fn get_returns_the_newest_version_at_or_before_a_sequence_number() {
    let vfs = mem();
    let limits = Limits::default();
    let path = write(&vfs, 1, &small(), TableOptions::default(), &limits).unwrap();
    let table = Table::open(&vfs, &path, &limits).unwrap();
    let get = |key: &[u8], at| table.get(key, seq(at)).unwrap().map(|e| version(&e));
    let a =
        |sequence, value: Option<&[u8]>| Some((b"a".to_vec(), sequence, value.map(<[u8]>::to_vec)));
    assert_eq!(get(b"a", Sequence::MAX.get()), a(9, Some(b"nine")));
    assert_eq!(get(b"a", 9), a(9, Some(b"nine")));
    assert_eq!(get(b"a", 8), a(5, None));
    assert_eq!(get(b"a", 5), a(5, None));
    assert_eq!(get(b"a", 4), a(2, Some(b"two")));
    assert_eq!(get(b"a", 1), None);
    assert_eq!(get(b"b", 7), Some((b"b".to_vec(), 7, Some(Vec::new()))));
    assert_eq!(get(b"", 100), None);
    assert_eq!(get(b"c", 100), None);
    let tombstone = table.get(b"a", seq(6)).unwrap().unwrap();
    assert_eq!(tombstone.kind(), ValueKind::Delete);
    assert_eq!(tombstone.value(), None);
    assert_eq!(
        tombstone.key(),
        &InternalKey::new(b"a", seq(5), ValueKind::Delete)
    );
}

#[test]
fn the_writer_refuses_keys_that_do_not_come_after_the_last() {
    let vfs = mem();
    let limits = Limits::default();
    let mut writer = TableWriter::create(&vfs, dir(), 1, TableOptions::default(), &limits).unwrap();
    writer.add(b"b", seq(5), Some(b"v")).unwrap();
    // The same version again, a newer one, and smaller user keys.
    for (key, sequence) in [(&b"b"[..], 5), (b"b", 6), (b"a", 1), (b"", 9)] {
        let err = writer.add(key, seq(sequence), Some(b"v")).unwrap_err();
        assert!(
            matches!(err, StorageError::InvalidInput(InvalidInput::KeyNotAfter)),
            "{err:?}"
        );
    }
    writer.add(b"b", seq(4), None).unwrap();
    writer.add(b"ba", seq(9), None).unwrap();
    assert_eq!(writer.entries(), 3);
    let info = writer.finish().unwrap();
    assert_eq!(info.properties.entries, 3);
    assert_eq!(
        read_all(&vfs, &info.path, &limits).unwrap(),
        [
            (b"b".to_vec(), 5, Some(b"v".to_vec())),
            (b"b".to_vec(), 4, None),
            (b"ba".to_vec(), 9, None),
        ]
    );
}

#[test]
fn the_writer_writes_in_tmp_then_renames_the_finished_file() {
    let vfs = mem();
    let limits = Limits::default();
    let names = |path: &str| vfs.list_dir(Path::new(path)).unwrap();
    let mut writer = TableWriter::create(&vfs, dir(), 9, TableOptions::default(), &limits).unwrap();
    assert_eq!(names("db"), [OsString::from("tmp")]);
    assert_eq!(names("db/tmp"), [OsString::from("000009.sst")]);
    writer.add(b"k", seq(1), Some(b"v")).unwrap();

    // A second writer of the same number finds the file there.
    let err = TableWriter::create(&vfs, dir(), 9, TableOptions::default(), &limits).unwrap_err();
    assert!(
        matches!(&err, StorageError::Io(e) if e.kind() == VfsErrorKind::Io(io::ErrorKind::AlreadyExists)),
        "{err:?}"
    );

    let info = writer.finish().unwrap();
    assert_eq!(info.path, Path::new("db/000009.sst"));
    assert_eq!(
        names("db"),
        [OsString::from("000009.sst"), OsString::from("tmp")]
    );
    assert!(names("db/tmp").is_empty());
    assert_eq!(info.file_bytes, vfs.file_size(&info.path).unwrap());
}

#[test]
fn the_writer_refuses_to_finish_an_empty_table() {
    let vfs = mem();
    let writer =
        TableWriter::create(&vfs, dir(), 3, TableOptions::default(), &Limits::default()).unwrap();
    let err = writer.finish().unwrap_err();
    assert!(
        matches!(err, StorageError::InvalidInput(InvalidInput::EmptyTable)),
        "{err:?}"
    );
    assert!(vfs.file_size(Path::new("db/000003.sst")).is_err());
    assert_eq!(vfs.file_size(Path::new("db/tmp/000003.sst")).unwrap(), 0);
}

#[test]
fn the_writer_checks_keys_values_and_blocks_against_the_limits() {
    let vfs = mem();
    let mut limits = Limits::default();
    limits.max_key_bytes = 4;
    limits.max_document_bytes = 5;
    limits.max_decompressed_bytes = 27;
    let mut writer = TableWriter::create(&vfs, dir(), 1, TableOptions::default(), &limits).unwrap();
    let limit = |err: StorageError| match err {
        StorageError::Limit {
            what,
            max,
            found,
            location: None,
        } => (what, max, found),
        other => panic!("{other:?}"),
    };
    assert_eq!(
        limit(writer.add(b"12345", seq(1), None).unwrap_err()),
        (Measure::Key, 4, 5)
    );
    assert_eq!(
        limit(writer.add(b"k", seq(1), Some(b"123456")).unwrap_err()),
        (Measure::Value, 5, 6)
    );
    // A block of this one entry: three lengths, a 12-byte key, a 5-byte
    // value, one restart offset, and the count.
    assert_eq!(
        limit(writer.add(b"1234", seq(1), Some(b"12345")).unwrap_err()),
        (Measure::Block, 27, 3 + 12 + 5 + 4 + 4)
    );
    writer.add(b"1234", seq(1), Some(b"1")).unwrap();
    assert_eq!(writer.entries(), 1);
    // The properties hold the key twice: 5 + 2 × 13 bytes.
    assert_eq!(
        limit(writer.finish().unwrap_err()),
        (Measure::Block, 27, 31)
    );
}

/// A reading `Vfs` that records the offset and length of every read.
#[derive(Default)]
struct Recording {
    inner: MemVfs,
    reads: Arc<Mutex<Vec<(u64, usize)>>>,
}

impl Recording {
    fn new() -> Self {
        let recording = Self::default();
        recording
            .inner
            .create_dir_all(dir())
            .expect("a `MemVfs` creates any directory");
        recording
    }

    fn take_reads(&self) -> Vec<(u64, usize)> {
        std::mem::take(&mut *self.reads.lock().expect("no reader panics"))
    }
}

struct RecordingFile {
    inner: Arc<dyn RandomAccessFile>,
    reads: Arc<Mutex<Vec<(u64, usize)>>>,
}

impl RandomAccessFile for RecordingFile {
    fn read_exact_at(&self, offset: u64, buf: &mut [u8]) -> Result<(), VfsError> {
        self.reads
            .lock()
            .expect("no reader panics")
            .push((offset, buf.len()));
        self.inner.read_exact_at(offset, buf)
    }

    fn len(&self) -> u64 {
        self.inner.len()
    }
}

impl Vfs for Recording {
    fn create_new(&self, path: &Path) -> Result<Box<dyn WritableFile>, VfsError> {
        self.inner.create_new(path)
    }

    fn open_append(&self, path: &Path) -> Result<Box<dyn WritableFile>, VfsError> {
        self.inner.open_append(path)
    }

    fn open_read(&self, path: &Path) -> Result<Arc<dyn RandomAccessFile>, VfsError> {
        Ok(Arc::new(RecordingFile {
            inner: self.inner.open_read(path)?,
            reads: Arc::clone(&self.reads),
        }))
    }

    fn remove(&self, path: &Path) -> Result<(), VfsError> {
        self.inner.remove(path)
    }

    fn rename_durable(&self, from: &Path, to: &Path) -> Result<(), VfsError> {
        self.inner.rename_durable(from, to)
    }

    fn sync_dir(&self, dir: &Path) -> Result<(), VfsError> {
        self.inner.sync_dir(dir)
    }

    fn create_dir_all(&self, dir: &Path) -> Result<(), VfsError> {
        self.inner.create_dir_all(dir)
    }

    fn list_dir(&self, dir: &Path) -> Result<Vec<OsString>, VfsError> {
        self.inner.list_dir(dir)
    }

    fn file_size(&self, path: &Path) -> Result<u64, VfsError> {
        self.inner.file_size(path)
    }

    fn lock_exclusive(&self, path: &Path) -> Result<FileLock, VfsError> {
        self.inner.lock_exclusive(path)
    }
}

#[test]
fn the_writer_ends_blocks_early_to_keep_them_within_the_limit() {
    let vfs = Recording::new();
    let mut limits = Limits::default();
    limits.max_decompressed_bytes = 256;
    let mut versions = Versions::new();
    for n in 0..60_u8 {
        versions.insert((vec![b'k', n], Reverse(1)), Some(vec![n; 20]));
    }
    let opts = options(4096, Compression::None);
    let path = write(&vfs, 1, &versions, opts, &limits).unwrap();
    let table = Table::open(&vfs, &path, &limits).unwrap();
    assert_eq!(table.iter().count(), 60);
    // Each entry takes 33 bytes and each restart 4: seven entries fit.
    assert_eq!(table.data_blocks(), 9);
    let reads = vfs.take_reads();
    assert!(reads.iter().all(|&(_, len)| len <= 256 + 5), "{reads:?}");
}

#[test]
fn blocks_are_stored_compressed_only_where_that_saves_an_eighth() {
    let vfs = mem();
    let limits = Limits::default();
    let mut runs = Versions::new();
    let mut noise = Versions::new();
    let mut rng = Pcg32::new(7, 0);
    for n in 0..40_u8 {
        runs.insert((vec![n], Reverse(1)), Some(vec![b'z'; 100]));
        let random: Vec<u8> = (0..100).map(|_| rng.next_u32().to_le_bytes()[0]).collect();
        noise.insert((vec![n], Reverse(1)), Some(random));
    }
    let open = |number, versions: &Versions, compression| {
        let opts = options(1024, compression);
        let path = write(&vfs, number, versions, opts, &limits).unwrap();
        Table::open(&vfs, &path, &limits).unwrap()
    };
    let trailers = |table: &Table| 5 * u64::try_from(table.data_blocks()).unwrap();

    let compressed = open(1, &runs, Compression::Slz);
    let p = compressed.properties();
    assert!(p.stored_data_bytes * 8 <= p.raw_data_bytes * 7, "{p:?}");

    let raw = open(2, &runs, Compression::None);
    let p = raw.properties();
    assert_eq!(p.stored_data_bytes, p.raw_data_bytes + trailers(&raw));

    let random = open(3, &noise, Compression::Slz);
    let p = random.properties();
    assert_eq!(p.stored_data_bytes, p.raw_data_bytes + trailers(&random));
    assert_eq!(random.iter().count(), 40);
}

// Files built by hand.

/// An entry of a hand-built data block: an encoded internal key and a
/// value.
type Entry = (Vec<u8>, Vec<u8>);

fn put(user_key: &[u8], sequence: u64) -> Vec<u8> {
    InternalKey::new(user_key, seq(sequence), ValueKind::Put)
        .as_bytes()
        .to_vec()
}

fn tomb(user_key: &[u8], sequence: u64) -> Vec<u8> {
    InternalKey::new(user_key, seq(sequence), ValueKind::Delete)
        .as_bytes()
        .to_vec()
}

/// Two data blocks: `a` at 3 and a tombstone of `a` at 2, then `b` at 5
/// and `c` at 1.
fn standard() -> Vec<Vec<Entry>> {
    vec![
        vec![(put(b"a", 3), b"1".to_vec()), (tomb(b"a", 2), Vec::new())],
        vec![
            (put(b"b", 5), b"22".to_vec()),
            (put(b"c", 1), b"333".to_vec()),
        ],
    ]
}

/// A data block's handle and last key.
type Placed = (BlockHandle, Vec<u8>);

/// A block's stored bytes and type byte, from its part and contents.
type Store = Box<dyn Fn(Part, &[u8]) -> (Vec<u8>, u8)>;

/// The index's contents, from each data block's handle and last key.
type MakeIndex = Box<dyn Fn(&[Placed]) -> Vec<u8>>;

/// A hand-built SST file: its data blocks' entries, and a hook for each
/// part, which by default builds the part as the format describes.
struct Spec {
    blocks: Vec<Vec<Entry>>,
    /// A block's stored bytes and type byte, from its part and contents.
    store: Store,
    /// The index's contents, from each data block's handle and last key.
    index: MakeIndex,
    /// The metaindex's contents, from the filter's and the properties'
    /// handles.
    metaindex: Box<dyn Fn(BlockHandle, BlockHandle) -> Vec<u8>>,
    /// The filter's contents, instead of the bloom filter of the keys.
    filter: Option<Vec<u8>>,
    /// Changes the properties.
    properties: Box<dyn Fn(&mut TableProperties)>,
    /// Changes the footer.
    footer: Box<dyn Fn(&mut Footer)>,
}

fn block_of(entries: &[(&[u8], &[u8])]) -> Vec<u8> {
    let mut builder = BlockBuilder::new();
    for (key, value) in entries {
        builder.add(key, value);
    }
    builder.finish()
}

fn index_of(blocks: &[Placed]) -> Vec<u8> {
    let entries: Vec<(&[u8], Vec<u8>)> = blocks
        .iter()
        .map(|(handle, key)| (key.as_slice(), handle.encode()))
        .collect();
    let entries: Vec<(&[u8], &[u8])> = entries.iter().map(|(k, v)| (*k, v.as_slice())).collect();
    block_of(&entries)
}

fn metaindex_of(filter: BlockHandle, properties: BlockHandle) -> Vec<u8> {
    block_of(&[
        (b"filter", &filter.encode()),
        (b"properties", &properties.encode()),
    ])
}

impl Spec {
    fn new(blocks: Vec<Vec<Entry>>) -> Self {
        Self {
            blocks,
            store: Box::new(|_, contents| (contents.to_vec(), 0)),
            index: Box::new(index_of),
            metaindex: Box::new(metaindex_of),
            filter: None,
            properties: Box::new(|_| {}),
            footer: Box::new(|_| {}),
        }
    }
}

/// A hand-built file, and where its parts are.
struct Built {
    bytes: Vec<u8>,
    data: Vec<BlockHandle>,
    filter: BlockHandle,
    properties: BlockHandle,
    metaindex: BlockHandle,
    index: BlockHandle,
    footer_start: u64,
}

/// Appends a block's stored bytes and a trailer whose checksum matches.
fn append_block(out: &mut Vec<u8>, stored: &[u8], type_byte: u8) -> BlockHandle {
    let handle = BlockHandle {
        offset: to_u64(out.len()),
        size: to_u64(stored.len()),
    };
    out.extend_from_slice(stored);
    out.push(type_byte);
    let checksum = crc32c::mask(crc32c::extend(crc32c::crc32c(stored), &[type_byte]));
    out.extend_from_slice(&checksum.to_le_bytes());
    handle
}

/// The internal key of a hand-built entry.
fn internal(key: &[u8]) -> InternalKey {
    InternalKey::decode(key).expect("hand-built entries hold internal keys")
}

fn build(spec: &Spec) -> Built {
    let mut out = Vec::new();
    let write = |out: &mut Vec<u8>, part, contents: &[u8]| {
        let (stored, type_byte) = (spec.store)(part, contents);
        append_block(out, &stored, type_byte)
    };
    let mut data = Vec::new();
    let mut filter = FilterBuilder::new();
    let mut raw_data_bytes = 0;
    let mut last_user_key: Option<Vec<u8>> = None;
    for block in &spec.blocks {
        let entries: Vec<(&[u8], &[u8])> = block
            .iter()
            .map(|(k, v)| (k.as_slice(), v.as_slice()))
            .collect();
        let contents = block_of(&entries);
        raw_data_bytes += to_u64(contents.len());
        let handle = write(&mut out, Part::Data, &contents);
        let (last, _) = block.last().expect("every hand-built block has an entry");
        data.push((handle, last.clone()));
        for (key, _) in block {
            let user_key = internal(key).user_key().to_vec();
            if last_user_key.as_ref() != Some(&user_key) {
                filter.add(&user_key);
                last_user_key = Some(user_key);
            }
        }
    }
    let stored_data_bytes = to_u64(out.len());
    let bits = spec.filter.clone().unwrap_or_else(|| filter.finish());
    let filter = write(&mut out, Part::Filter, &bits);
    let keys: Vec<InternalKey> = spec
        .blocks
        .iter()
        .flatten()
        .map(|(key, _)| internal(key))
        .collect();
    let sequences = keys.iter().map(InternalKey::sequence);
    let (Some(smallest), Some(largest), Some(smallest_sequence), Some(largest_sequence)) = (
        keys.first(),
        keys.last(),
        sequences.clone().min(),
        sequences.max(),
    ) else {
        panic!("a hand-built file has an entry");
    };
    let mut properties = TableProperties {
        entries: to_u64(keys.len()),
        smallest: smallest.clone(),
        largest: largest.clone(),
        smallest_sequence,
        largest_sequence,
        raw_data_bytes,
        stored_data_bytes,
    };
    (spec.properties)(&mut properties);
    let properties = write(&mut out, Part::Properties, &properties.encode());
    let metaindex = write(
        &mut out,
        Part::Metaindex,
        &(spec.metaindex)(filter, properties),
    );
    let index = write(&mut out, Part::Index, &(spec.index)(&data));
    let footer_start = to_u64(out.len());
    let mut footer = Footer { metaindex, index };
    (spec.footer)(&mut footer);
    out.extend_from_slice(&footer.encode());
    Built {
        bytes: out,
        data: data.into_iter().map(|(handle, _)| handle).collect(),
        filter,
        properties,
        metaindex,
        index,
        footer_start,
    }
}

fn path() -> PathBuf {
    dir().join("000001.sst")
}

/// Opens the file of `built` with `limits`, from a recording `Vfs`.
fn open_built(built: &Built, limits: &Limits) -> (Recording, Result<Table, StorageError>) {
    let vfs = Recording::new();
    put_file(&vfs, &path(), &built.bytes);
    let table = Table::open(&vfs, &path(), limits);
    (vfs, table)
}

/// The detail and offset of a corruption error.
fn corruption(result: Result<impl Sized, StorageError>) -> (CorruptionDetail, u64) {
    match result.map(|_| ()) {
        Err(StorageError::Corruption {
            file,
            offset,
            detail,
        }) => {
            assert_eq!(file, path());
            (detail, offset)
        }
        other => panic!("expected corruption, got {other:?}"),
    }
}

/// The SST error and offset of a corruption error.
fn sst_error(result: Result<impl Sized, StorageError>) -> (SstError, u64) {
    match corruption(result) {
        (CorruptionDetail::Sst(error), offset) => (error, offset),
        (other, _) => panic!("{other:?}"),
    }
}

#[test]
fn a_hand_built_file_matches_the_writer_byte_for_byte() {
    let built = build(&Spec::new(standard()));
    let vfs = mem();
    let limits = Limits::default();
    let mut versions = Versions::new();
    versions.insert((b"a".to_vec(), Reverse(3)), Some(b"1".to_vec()));
    versions.insert((b"a".to_vec(), Reverse(2)), None);
    versions.insert((b"b".to_vec(), Reverse(5)), Some(b"22".to_vec()));
    versions.insert((b"c".to_vec(), Reverse(1)), Some(b"333".to_vec()));
    // The first block's contents take 26 bytes, so it ends there.
    let path = write(&vfs, 1, &versions, options(26, Compression::None), &limits).unwrap();
    let mut written = vec![0; usize::try_from(vfs.file_size(&path).unwrap()).unwrap()];
    vfs.open_read(&path)
        .unwrap()
        .read_exact_at(0, &mut written)
        .unwrap();
    assert_eq!(written, built.bytes);
    assert_eq!(built.data.len(), 2);
    assert_eq!(built.data[0].offset, 0);
}

#[test]
fn open_rejects_a_file_shorter_than_a_footer() {
    for len in [0, 1, 51] {
        let vfs = mem();
        put_file(&vfs, &path(), &vec![0; len]);
        let (detail, offset) = corruption(Table::open(&vfs, &path(), &Limits::default()));
        assert_eq!(offset, 0);
        assert_eq!(
            detail,
            CorruptionDetail::Sst(SstError::MalformedFooter(CoreError::UnexpectedEnd {
                offset: 0,
                needed: 52,
                available: u64::try_from(len).unwrap(),
            }))
        );
    }
}

#[test]
fn open_rejects_a_handle_outside_the_file_before_reading_it() {
    let good = build(&Spec::new(standard()));
    let mut spec = Spec::new(standard());
    spec.footer = Box::new(|footer| footer.index.size = 1 << 40);
    let built = build(&spec);
    let (vfs, table) = open_built(&built, &Limits::default());
    let handle = BlockHandle {
        offset: good.index.offset,
        size: 1 << 40,
    };
    assert_eq!(
        sst_error(table),
        (
            SstError::OutOfBounds {
                part: Part::Index,
                handle,
                end: built.footer_start,
            },
            built.footer_start
        )
    );
    assert_eq!(vfs.take_reads(), [(built.footer_start, FOOTER_BYTES)]);

    // A data block's handle that reaches into the filter block.
    let mut spec = Spec::new(standard());
    spec.index = Box::new(|blocks| {
        let mut blocks = blocks.to_vec();
        blocks[1].0.size += 1;
        index_of(&blocks)
    });
    let built = build(&spec);
    let (vfs, table) = open_built(&built, &Limits::default());
    let handle = BlockHandle {
        offset: built.data[1].offset,
        size: built.data[1].size + 1,
    };
    assert_eq!(
        sst_error(table),
        (
            SstError::OutOfBounds {
                part: Part::Data,
                handle,
                end: built.filter.offset,
            },
            built.index.offset
        )
    );
    let read_offsets: Vec<u64> = vfs.take_reads().iter().map(|&(offset, _)| offset).collect();
    assert_eq!(
        read_offsets,
        [
            built.footer_start,
            built.metaindex.offset,
            built.index.offset
        ]
    );
}

#[test]
fn open_rejects_a_handle_over_the_limit_before_reading_it() {
    let built = build(&Spec::new(standard()));
    let mut limits = Limits::default();
    limits.max_decompressed_bytes = usize::try_from(built.index.size - 1).unwrap();
    let (vfs, table) = open_built(&built, &limits);
    let err = table.unwrap_err();
    assert!(
        matches!(
            &err,
            StorageError::Limit {
                what: Measure::Block,
                max,
                found,
                location: Some(Location { file, offset }),
            } if *max == built.index.size - 1
                && *found == built.index.size
                && *file == path()
                && *offset == built.footer_start
        ),
        "{err:?}"
    );
    assert_eq!(vfs.take_reads(), [(built.footer_start, FOOTER_BYTES)]);

    // A data block over the limit, while every other block is within it.
    let mut blocks = standard();
    blocks[1][1].1 = vec![b'v'; 300];
    let built = build(&Spec::new(blocks));
    let mut limits = Limits::default();
    limits.max_decompressed_bytes = 200;
    let (vfs, table) = open_built(&built, &limits);
    let err = table.unwrap_err();
    assert!(
        matches!(
            &err,
            StorageError::Limit {
                what: Measure::Block,
                max: 200,
                found,
                location: Some(Location { offset, .. }),
            } if *found == built.data[1].size && *offset == built.index.offset
        ),
        "{err:?}"
    );
    let read_offsets: Vec<u64> = vfs.take_reads().iter().map(|&(offset, _)| offset).collect();
    assert_eq!(
        read_offsets,
        [
            built.footer_start,
            built.metaindex.offset,
            built.index.offset
        ]
    );
}

#[test]
fn open_rejects_blocks_out_of_their_place_in_the_layout() {
    let good = build(&Spec::new(standard()));

    // The index ends a byte before the footer.
    let mut spec = Spec::new(standard());
    spec.footer = Box::new(|footer| footer.index.offset -= 1);
    let built = build(&spec);
    let handle = BlockHandle {
        offset: good.index.offset - 1,
        size: good.index.size,
    };
    assert_eq!(
        sst_error(open_built(&built, &Limits::default()).1),
        (
            SstError::Misplaced {
                part: Part::Index,
                handle,
                expected: good.index.offset,
            },
            built.footer_start
        )
    );

    // The metaindex doesn't end where the index starts.
    let mut spec = Spec::new(standard());
    spec.footer = Box::new(|footer| footer.metaindex.size -= 1);
    let built = build(&spec);
    let handle = BlockHandle {
        offset: good.metaindex.offset,
        size: good.metaindex.size - 1,
    };
    assert_eq!(
        sst_error(open_built(&built, &Limits::default()).1),
        (
            SstError::Misplaced {
                part: Part::Metaindex,
                handle,
                expected: good.metaindex.offset + 1,
            },
            built.footer_start
        )
    );

    // The filter doesn't end where the properties start.
    let mut spec = Spec::new(standard());
    spec.metaindex = Box::new(|mut filter, properties| {
        filter.size -= 1;
        metaindex_of(filter, properties)
    });
    let built = build(&spec);
    let handle = BlockHandle {
        offset: good.filter.offset,
        size: good.filter.size - 1,
    };
    assert_eq!(
        sst_error(open_built(&built, &Limits::default()).1),
        (
            SstError::Misplaced {
                part: Part::Filter,
                handle,
                expected: good.filter.offset + 1,
            },
            built.metaindex.offset
        )
    );

    // The properties reach past the metaindex's start.
    let mut spec = Spec::new(standard());
    spec.metaindex = Box::new(|filter, mut properties| {
        properties.size += 1;
        metaindex_of(filter, properties)
    });
    let built = build(&spec);
    assert_eq!(
        sst_error(open_built(&built, &Limits::default()).1).0,
        SstError::OutOfBounds {
            part: Part::Properties,
            handle: BlockHandle {
                offset: built.properties.offset,
                size: built.properties.size + 1,
            },
            end: built.metaindex.offset,
        }
    );

    // A data block that doesn't start where the one before ends.
    let mut spec = Spec::new(standard());
    spec.index = Box::new(|blocks| {
        let mut blocks = blocks.to_vec();
        blocks[1].0.offset += 1;
        blocks[1].0.size -= 1;
        index_of(&blocks)
    });
    let built = build(&spec);
    assert_eq!(
        sst_error(open_built(&built, &Limits::default()).1),
        (
            SstError::Misplaced {
                part: Part::Data,
                handle: BlockHandle {
                    offset: built.data[1].offset + 1,
                    size: built.data[1].size - 1,
                },
                expected: built.data[1].offset,
            },
            built.index.offset
        )
    );

    // Data blocks that end before the filter block starts.
    let mut spec = Spec::new(standard());
    spec.index = Box::new(|blocks| index_of(&blocks[..1]));
    let built = build(&spec);
    assert_eq!(
        sst_error(open_built(&built, &Limits::default()).1),
        (
            SstError::Misplaced {
                part: Part::Filter,
                handle: built.filter,
                expected: built.data[1].offset,
            },
            built.index.offset
        )
    );
}

#[test]
fn open_rejects_a_metaindex_without_exactly_filter_and_properties() {
    let makers: [fn(BlockHandle, BlockHandle) -> Vec<u8>; 3] = [
        |filter, _| block_of(&[(b"filter", &filter.encode())]),
        |filter, properties| {
            block_of(&[
                (b"filter", &filter.encode()),
                (b"props", &properties.encode()),
            ])
        },
        |filter, properties| {
            block_of(&[
                (b"filter", &filter.encode()),
                (b"properties", &properties.encode()),
                (b"z", b""),
            ])
        },
    ];
    for maker in makers {
        let mut spec = Spec::new(standard());
        spec.metaindex = Box::new(maker);
        let built = build(&spec);
        assert_eq!(
            sst_error(open_built(&built, &Limits::default()).1),
            (SstError::BadMetaindex, built.metaindex.offset)
        );
    }
    // A handle that doesn't decode.
    let mut spec = Spec::new(standard());
    spec.metaindex =
        Box::new(|filter, _| block_of(&[(b"filter", &filter.encode()), (b"properties", b"\x80")]));
    let built = build(&spec);
    let (error, offset) = sst_error(open_built(&built, &Limits::default()).1);
    assert_eq!(offset, built.metaindex.offset);
    assert!(
        matches!(
            error,
            SstError::Malformed {
                part: Part::Metaindex,
                error: CoreError::UnexpectedEnd { .. }
            }
        ),
        "{error:?}"
    );
}

#[test]
fn open_rejects_a_block_whose_checksum_type_or_stream_is_bad() {
    let good = build(&Spec::new(standard()));

    // A byte of the index changed.
    let mut bytes = good.bytes.clone();
    bytes[usize::try_from(good.index.offset).unwrap()] ^= 1;
    let built = Built {
        bytes,
        ..build(&Spec::new(standard()))
    };
    assert_eq!(
        sst_error(open_built(&built, &Limits::default()).1),
        (
            SstError::BlockChecksum {
                part: Part::Index,
                handle: good.index,
            },
            good.index.offset
        )
    );

    // A filter of compression type 2.
    let mut spec = Spec::new(standard());
    spec.store =
        Box::new(|part, contents| (contents.to_vec(), if part == Part::Filter { 2 } else { 0 }));
    let built = build(&spec);
    assert_eq!(
        sst_error(open_built(&built, &Limits::default()).1),
        (
            SstError::UnknownCompression {
                part: Part::Filter,
                found: 2,
            },
            built.filter.offset
        )
    );

    // A metaindex whose SLZ stream doesn't decompress.
    let garbage = vec![0x40, 0xFF];
    let mut spec = Spec::new(standard());
    let stream = garbage.clone();
    spec.store = Box::new(move |part, contents| {
        if part == Part::Metaindex {
            (stream.clone(), 1)
        } else {
            (contents.to_vec(), 0)
        }
    });
    let built = build(&spec);
    let expected = slz::decompress(&garbage, Limits::default()).unwrap_err();
    assert_eq!(
        sst_error(open_built(&built, &Limits::default()).1),
        (
            SstError::Compression {
                part: Part::Metaindex,
                error: expected,
            },
            built.metaindex.offset
        )
    );

    // A properties block whose SLZ stream claims more than the limit.
    let mut spec = Spec::new(standard());
    spec.store = Box::new(|part, contents| {
        if part == Part::Properties {
            let mut padded = contents.to_vec();
            padded.resize(10_000, 0);
            (slz::compress(&padded), 1)
        } else {
            (contents.to_vec(), 0)
        }
    });
    let built = build(&spec);
    let mut limits = Limits::default();
    limits.max_decompressed_bytes = 5_000;
    let err = open_built(&built, &limits).1.unwrap_err();
    assert!(
        matches!(
            &err,
            StorageError::Limit {
                what: Measure::Block,
                max: 5_000,
                found: 10_000,
                location: Some(Location { offset, .. }),
            } if *offset == built.properties.offset
        ),
        "{err:?}"
    );

    // An empty filter.
    let mut spec = Spec::new(standard());
    spec.filter = Some(Vec::new());
    let built = build(&spec);
    assert_eq!(
        sst_error(open_built(&built, &Limits::default()).1),
        (
            SstError::Malformed {
                part: Part::Filter,
                error: CoreError::UnexpectedEnd {
                    offset: 0,
                    needed: 1,
                    available: 0,
                },
            },
            built.filter.offset
        )
    );
}

#[test]
fn open_rejects_properties_that_disagree_with_the_index() {
    let edits: [fn(&mut TableProperties); 3] = [
        |p| p.largest = InternalKey::new(b"d", Sequence::MAX, ValueKind::Put),
        |p| p.stored_data_bytes -= 1,
        |p| p.entries = 1,
    ];
    for edit in edits {
        let mut spec = Spec::new(standard());
        spec.properties = Box::new(edit);
        let built = build(&spec);
        assert_eq!(
            sst_error(open_built(&built, &Limits::default()).1),
            (SstError::BadProperties, built.properties.offset)
        );
    }
}

#[test]
fn reads_reject_a_data_block_that_does_not_fit_its_index_entry() {
    // The first block's index key isn't its last key.
    let mut spec = Spec::new(standard());
    spec.index = Box::new(|blocks| {
        let mut blocks = blocks.to_vec();
        blocks[0].1 = put(b"a", 1);
        index_of(&blocks)
    });
    let built = build(&spec);
    let (_, table) = open_built(&built, &Limits::default());
    let table = table.unwrap();
    assert_eq!(
        sst_error(table.get(b"a", Sequence::MAX)),
        (SstError::IndexMismatch, built.data[0].offset)
    );

    // The second block's first key comes before the first block's last.
    let blocks = vec![
        vec![(put(b"a", 3), b"1".to_vec()), (put(b"c", 2), b"x".to_vec())],
        vec![(put(b"b", 1), b"y".to_vec()), (put(b"d", 1), b"z".to_vec())],
    ];
    let built = build(&Spec::new(blocks));
    let (_, table) = open_built(&built, &Limits::default());
    let table = table.unwrap();
    let mut iter = table.iter();
    assert_eq!(version(&iter.next().unwrap().unwrap()).0, b"a");
    assert_eq!(version(&iter.next().unwrap().unwrap()).0, b"c");
    assert_eq!(
        sst_error(iter.next().unwrap()),
        (SstError::IndexMismatch, built.data[1].offset)
    );
    // The iterator ends after an error, at both ends.
    assert!(iter.next().is_none());
    assert!(iter.next_back().is_none());
    assert_eq!(
        sst_error(table.iter().next_back().unwrap()),
        (SstError::IndexMismatch, built.data[1].offset)
    );
}

/// A file of three data blocks or more, from the writer.
fn written_file() -> Vec<u8> {
    let vfs = mem();
    let mut versions = Versions::new();
    for n in 0..12_u8 {
        let value = if n % 2 == 0 {
            vec![b'z'; 40]
        } else {
            vec![n; 3]
        };
        versions.insert((vec![b'k', n], Reverse(u64::from(n) + 1)), Some(value));
        versions.insert((vec![b'k', n], Reverse(100)), None);
    }
    let limits = Limits::default();
    let opts = options(128, Compression::Slz);
    let path = write(&vfs, 1, &versions, opts, &limits).expect("the writer takes sorted versions");
    let table = Table::open(&vfs, &path, &limits).expect("the writer's file opens");
    assert!(table.data_blocks() >= 3, "{table:?}");
    let mut bytes = vec![0; to_usize(table.file_bytes())];
    vfs.open_read(&path)
        .and_then(|file| file.read_exact_at(0, &mut bytes))
        .expect("the writer's file reads");
    bytes
}

/// Opens `bytes` as a file, reads every version, and gets every key.
fn read_bytes(bytes: &[u8]) -> Result<(), StorageError> {
    let vfs = mem();
    put_file(&vfs, &path(), bytes);
    let limits = Limits::default();
    read_all(&vfs, &path(), &limits)?;
    let table = Table::open(&vfs, &path(), &limits)?;
    for n in 0..12_u8 {
        table.get(&[b'k', n], Sequence::MAX)?;
    }
    Ok(())
}

#[test]
fn every_changed_byte_is_reported_as_corruption() {
    let bytes = written_file();
    read_bytes(&bytes).unwrap();
    for at in 0..bytes.len() {
        for flip in [0x01, 0x80, 0xFF] {
            let mut changed = bytes.clone();
            changed[at] ^= flip;
            let err = read_bytes(&changed).unwrap_err();
            assert!(
                matches!(err, StorageError::Corruption { .. }),
                "byte {at} ^ {flip:#04x}: {err:?}"
            );
        }
    }
}

#[test]
fn every_cut_off_file_is_reported_as_corruption() {
    let bytes = written_file();
    for len in 0..bytes.len() {
        let err = read_bytes(&bytes[..len]).unwrap_err();
        assert!(
            matches!(err, StorageError::Corruption { .. }),
            "{len} bytes: {err:?}"
        );
    }
}

#[test]
fn debug_output_shows_no_key_or_value_bytes() {
    let vfs = mem();
    let limits = Limits::default();
    let mut versions = Versions::new();
    versions.insert((b"secret".to_vec(), Reverse(1)), Some(b"secret".to_vec()));
    let mut writer = TableWriter::create(&vfs, dir(), 1, TableOptions::default(), &limits).unwrap();
    writer.add(b"secret", seq(2), Some(b"secret")).unwrap();
    let writer_text = format!("{writer:?}");
    let info = writer.finish().unwrap();
    let table = Table::open(&vfs, &info.path, &limits).unwrap();
    let entry = table.get(b"secret", Sequence::MAX).unwrap().unwrap();
    for text in [
        writer_text,
        format!("{info:?}"),
        format!("{table:?}"),
        format!("{entry:?}"),
        format!("{:?}", table.iter()),
    ] {
        assert!(
            !text.contains("secret") && !text.contains("115, 101, 99"),
            "{text}"
        );
    }
    assert_eq!(
        format!("{entry:?}"),
        "TableEntry { user_key_bytes: 6, sequence: Sequence(2), kind: Put, value_bytes: 6 }"
    );
}
