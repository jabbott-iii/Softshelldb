# Subsystem: `softshell-core`

`softshell-core` is the foundation crate that every other crate builds on: checked byte readers
and writers, variable-length integers (varints), the `Limits` that every decoder obeys,
checksums and hashes, a seedable random number generator, 128-bit IDs, time, logging, metrics, a
command-line parser, and the property-test harness. It depends on nothing outside the standard
library, contains no `unsafe` code, and has no OS-specific code, so it behaves the same on every
target. It guarantees that no read from a byte slice panics or allocates more than its input or a
limit allows, and that every output meant to be stored or compared across machines is identical
on every target. ADR-0002 (first-party dependencies only; port the pre-reset foundation) puts it
in this workspace, ported from commit `0460966` by roadmap tasks M0.2–M0.4. ADR-0003 (no `unsafe`
code) forbids `unsafe` in it, ADR-0016 (CRC-32C on every record and block) picks its checksum,
ADR-0017 (limits on every input) gives it `Limits`, and ADR-0018 (our own fuzzer) gives it the
test harness.

## Why a foundation crate of our own

Every crate above needs to read untrusted bytes safely, check sizes before allocating, checksum
data, and generate IDs and test inputs. The standard library has none of varints, CRC-32C, a
seedable generator, or a property-test harness, and ADR-0002 rules out third-party crates for
them. The one first-party alternative, `nadir-core` 0.4.0, has logging, a CLI parser, and a
generator, but no CRC-32C, varints, byte readers, or limits.

The pre-reset workspace at commit `0460966` already had this code, and its 279 tests passed on
December 2, 2026. Porting it costs a review against the current rules instead of a rewrite. The
trade-off is that the project maintains this code itself. One module is left behind: SHA-256 was
there only for the network server's API tokens, which ADR-0001 (key-value, document, and graph;
library and CLI first) leaves out. It can come back with the server from the backlog.

## Modules

| Module | Provides | Task |
| :- | :- | :- |
| `error` | `CoreError`; `Context<E>` and the `ErrorContext` trait, which add "while doing X" to any crate's error; `Chain`, which prints an error with its causes | M0.2 |
| `bytes` | `ByteReader` and `ByteWriter` | M0.2 |
| `varint` | LEB128 integers and zigzag signed integers | M0.2 |
| `limits` | `Limits` | M0.2 |
| `crc32c` | CRC-32C with `extend`, `mask`, and `unmask` | M0.3 |
| `hash` | `fnv1a64`, `FastHasher`, `FastHashMap`, and `FastHashSet` | M0.3 |
| `rng` | `Pcg32` | M0.3 |
| `id` | `Id`, `IdGenerator`, and the `Entropy` trait | M0.4 |
| `clock` | The `Clock` trait, `SystemClock`, `ManualClock`, and `Timestamp` | M0.4 |
| `civil` | Conversion between `Timestamp` and calendar dates, and RFC 3339 text | M0.4 |
| `log` | Log macros, a process-wide `Logger`, filters, and sinks | M0.4 |
| `metrics` | `Counter`, `Gauge`, `Histogram`, and a `Registry` | M0.4 |
| `cli` | `Args`, the argument parser for `softshell`, `xtask`, `bench`, and `fuzz` | M0.4 |
| `testing` | `check`, `check_sized`, and `assert_approx!` | M0.4 |

## Errors

Built in M0.2, ported from commit `0460966`. Each error's `Display` describes its own layer,
and `source()` returns the cause, so `Chain` can print the whole story on one line.

```rust
#[non_exhaustive]
pub enum CoreError {
    UnexpectedEnd { offset: u64, needed: u64, available: u64 },
    TrailingBytes { offset: u64, count: u64 },
    VarintOverlong { offset: u64, bits: u32 },
    VarintNonMinimal { offset: u64 },
    VarintOverflow { offset: u64, bits: u32 },
    LimitExceeded { offset: u64, max: u64, found: u64 },
}

pub trait ErrorContext<T, E> {
    fn context(self, doing: &'static str) -> Result<T, Context<E>>;
}
```

Every offset is an absolute `u64` from the start of the outermost input, so an error deep inside
a nested reader still points at the right byte of the file. `bits` is the width being decoded,
32 or 64, so the message can say how many bytes that width allows.

## Byte readers and varints

Built in M0.2, ported from commit `0460966`.

```rust
pub struct ByteReader<'a> { /* a slice, a position, and a base offset */ }

impl<'a> ByteReader<'a> {
    pub fn new(bytes: &'a [u8]) -> Self;
    pub fn with_base(bytes: &'a [u8], base: u64) -> Self;
    pub fn read_u8(&mut self) -> Result<u8, CoreError>;
    pub fn read_u32_le(&mut self) -> Result<u32, CoreError>; // and u16, u64, and big-endian forms
    pub fn read_array<const N: usize>(&mut self) -> Result<[u8; N], CoreError>;
    pub fn read_bytes(&mut self, len: usize) -> Result<&'a [u8], CoreError>;
    pub fn sub_reader(&mut self, len: usize) -> Result<ByteReader<'a>, CoreError>;
    pub fn split_tail(&mut self, len: usize) -> Result<ByteReader<'a>, CoreError>;
    pub fn check_count(&self, count: u64, min_item_bytes: NonZeroUsize)
        -> Result<usize, CoreError>;
    pub fn finish(&self) -> Result<(), CoreError>;
}
```

- Every read is checked. A read past the end returns `UnexpectedEnd` and leaves the reader where
  it was; none panics and none allocates.
- `sub_reader` and `split_tail` hand out readers bounded to part of the input that keep absolute
  offsets.
- `check_count` bounds a declared item count by what the remaining input can hold, so a decoder
  never preallocates for a count a few bytes can claim. `min_item_bytes` is a `NonZeroUsize`,
  because items of zero bytes would let any count pass.
- `ByteWriter` appends the same fixed-width forms to a `Vec<u8>`.

A varint stores an integer in as few bytes as it needs. LEB128, the form used here, puts seven
bits in each byte and sets the top bit when another byte follows. Zigzag maps signed integers to
unsigned ones (0, −1, 1, −2, … become 0, 1, 2, 3, …), so small negative numbers stay short.

- `read_u32`, `read_u64`, and `read_i64` reject an overlong, non-minimal, or overflowing
  encoding, so each value has exactly one encoding. Decoding and re-encoding gives the same
  bytes, which the storage engine's checksums and the fuzz targets rely on.
- `read_at_most(r, max)` checks a declared size against a limit. `read_len(r, max)` and
  `read_count(r, max, min_item_bytes)` also check it against the input that remains.

## Limits

Built in M0.2, ported from commit `0460966`, without the pre-reset `max_vector_dims`, and with
the last three fields, which ADR-0017 names. Every decoder and every query takes a `Limits` and
checks each declared size against it, and against the remaining input, before it allocates.
`Limits` is `#[non_exhaustive]`, so callers start from `Limits::default()` and change the fields
they need.

| Field | Default | Used by |
| :- | :- | :- |
| `max_depth` | 64 | JSON, SDOC, keycode, and query documents |
| `max_document_bytes` | 16 MiB | JSON text, SDOC, and import lines |
| `max_string_bytes` | 16 MiB | Strings and byte strings in JSON and SDOC |
| `max_entries` | 1,000,000 | Entries in one array or object |
| `max_key_bytes` | 8 KiB | Keycode and storage keys |
| `max_decompressed_bytes` | 32 MiB | SLZ blocks |
| `max_traversal_depth` | 32 | Graph traversals and shortest paths |
| `max_visited_nodes` | 1,000,000 | Graph traversals and shortest paths |
| `max_results` | 100,000 | Results a query gathers in memory, such as a sort without an index |

The pre-reset default for `max_decompressed_bytes` was 4 MiB. It rises to 32 MiB so that an SST
block holding one document of `max_document_bytes`, with its key and block framing, still
decompresses. With the defaults, that block is at most 16,785,463 bytes: the 4-byte keyspace
prefix, an 8 KiB user key, the 8-byte internal key trailer, three entry varints of at most
10 bytes each, one restart offset and the restart count (4 bytes each), the 5-byte block
trailer, and the 16 MiB document. `limits::tests::default_limits_let_a_maximum_document_decompress`
checks that sum against the limit. If M3.4 builds the SST block with more framing than "SST
files" in [`storage-engine.md`](storage-engine.md) describes, that test changes with it.

## Checksums, hashes, and random numbers

Built in M0.3, ported from commit `0460966`.

```rust
// crc32c
pub fn crc32c(data: &[u8]) -> u32;
pub fn extend(crc: u32, data: &[u8]) -> u32;
pub const fn mask(crc: u32) -> u32;
pub const fn unmask(masked: u32) -> u32;

// hash
pub const fn fnv1a64(data: &[u8]) -> u64;
pub struct FastHasher { /* one u64 of state */ }
pub type FastBuildHasher = BuildHasherDefault<FastHasher>;
pub type FastHashMap<K, V> = HashMap<K, V, FastBuildHasher>;
pub type FastHashSet<T> = HashSet<T, FastBuildHasher>;

// rng
pub struct Pcg32 { /* state and stream */ }
impl Pcg32 {
    pub const fn new(seed: u64, stream: u64) -> Self;
    pub const fn next_u32(&mut self) -> u32;
    pub const fn next_u64(&mut self) -> u64;
    pub fn next_f64(&mut self) -> f64;
    pub fn range(&mut self, range: std::ops::Range<u64>) -> u64;
    pub fn shuffle<T>(&mut self, items: &mut [T]);
}
```

- CRC-32C (the Castagnoli cyclic redundancy check) runs in safe Rust, eight bytes at a time from
  tables built at compile time ("slicing-by-8"). It ran at 1.56–1.59 GB/s on one thread of the
  reference machine on December 2, 2026, and M4.5 turns that into a budget. Every checksum that
  reaches disk is stored masked, because the CRC of bytes that contain their own CRC is weak.
- `fnv1a64` is stable: its output is part of the SST bloom filter format and never changes.
- `FastHasher` is fast and deterministic, for in-memory maps whose keys the engine chooses. Its
  output is never stored and may change between releases. A map keyed by values a caller
  controls in bulk uses the standard library's `HashMap` with its randomly seeded `RandomState`,
  or a `BTreeMap`, because predictable hashes let an attacker force collisions.
- `Pcg32` (a permuted congruential generator, PCG-XSH-RR) gives the same output on every target
  for the same seed. It is for tests, sampling, and the random part of IDs in tests. It is not
  cryptographically secure and never protects a secret.
- The port settled what the sketch above left open. `range` draws without bias (Lemire's
  multiply-and-reject method), returns `range.start` for an empty range, and consumes at least
  one draw even then. `next_f64` returns one of the 2^53 evenly spaced values in `[0, 1)`.
  `shuffle` is a Fisher–Yates shuffle. Two streams with the same seed give correlated output, so
  generators that must be independent take different seeds, not only different streams.

## IDs and time

Built in M0.4, ported from commit `0460966`.

```rust
pub struct Id(u128);        // 48 bits of Unix milliseconds, then 80 random bits
pub trait Entropy: Send {
    fn fill(&mut self, buf: &mut [u8]) -> Result<(), EntropyError>;
}
pub struct IdGenerator<C, E> { /* the clock, the entropy source, and the last ID issued */ }
impl<C: Clock, E: Entropy> IdGenerator<C, E> {
    pub const fn new(clock: C, entropy: E) -> Self;
    pub fn next_id(&mut self) -> Result<Id, EntropyError>;
}

pub struct Timestamp(i64); // nanoseconds since 1970-01-01T00:00:00Z
pub trait Clock: Send + Sync { fn now(&self) -> Timestamp; }
```

- An `Id` has the layout of a ULID (universally unique lexicographically sortable identifier):
  its big-endian bytes, its numeric value, and its 26-character Crockford base32 text all sort
  in the same order. `IdGenerator::next_id` issues strictly increasing IDs, even when the clock
  steps back: it keeps the larger millisecond and adds one to the last ID.
- The facade's generator draws its randomness from `softshell_platform::entropy::OsEntropy`
  (built on Linux in M1.2).
  Tests use a `Pcg32`, which also implements `Entropy`.
- `Timestamp` covers 1677-09-21 to 2262-04-11, the span of an `i64` of nanoseconds. `civil`
  formats it as RFC 3339 text in UTC with exactly nine fraction digits, so each timestamp has one
  30-character form and text order is time order. Parsing accepts any UTC offset and zero to nine
  fraction digits, and rejects a leap second or a time outside the range rather than rounding.
- `ManualClock` lets a test set the time; the engine takes its clock through `Options`.
- The port settled what the sketch above left open:
  - `next_id` asks the entropy source for bits only for a new millisecond, and leaves the
    generator unchanged when the source fails. When all 80 random bits are ones, adding one
    carries into the millisecond. A clock before 1970 counts as millisecond 0.
  - Parsing an `Id`'s text accepts letters in either case, and rejects I, L, O, and U, which
    aren't Crockford digits, and a first character above 7, which would need more than 128 bits.
    `ParseIdError` doesn't repeat the text.
  - `SystemClock` gives `Timestamp::MIN` or `Timestamp::MAX` when the system clock is outside
    the range, and `Timestamp::from_millis` returns `None` for a millisecond outside it.
  - `civil::format_rfc3339_millis` writes the shorter form that log lines use, cut to the
    millisecond; it is never stored.

## Logging, metrics, and the CLI parser

Built in M0.4, ported from commit `0460966`.

- `log::error!`, `warn!`, `info!`, `debug!`, and `trace!` write to one process-wide `Logger`,
  which the application installs; a library never does. With no logger installed, nothing is
  written. Each message is capped at 16 KiB and escaped onto one line, so input that reaches a
  log can't forge extra lines. Sinks: stderr, a rotating file, and an in-memory ring buffer;
  `capture` collects what a test's own thread logs.
- `Counter`, `Gauge`, and `Histogram` use atomics. A histogram keeps 16 buckets per power of
  two, so a quantile such as p99 is at most 1/16 above the true value. A `Registry` names them
  and snapshots them in name order.
- `cli::Args` reads subcommands, `--flag`, `--key value`, `--key=value`, positionals, and `--`.
  An argument the program never read is an error, and every `CliError` means exit status 2.
- The port settled what this section left open:
  - A `Filter` has a default level and a level for each module-path prefix. The longest matching
    prefix decides, and a prefix matches only whole path segments: `softshell_storage` matches
    `softshell_storage::flush`, not `softshell_storage2`.
  - `FileSink::open(path, max_bytes, keep)` shifts the file to `path.1`, keeping up to `keep`
    old files, before a write would take it past `max_bytes`. It never fails its caller: it
    counts failed writes and failed rotations, and tries again later. It writes with `std::fs`
    and never syncs, because log files aren't database files, so the crash tests of ADR-0018
    (a fault-injecting filesystem and process kills) don't cover them.
  - `capture` keeps the last 10,000 entries of the thread's records.
  - Asking a `Registry` for a name already registered as another kind of metric returns
    `MetricsError::KindMismatch`.

## The test harness

Built in M0.4: `check`, `check_sized`, and `assert_approx!`, ported from commit `0460966`. The
fuzz driver, built in M0.7, lives in `softshell-fuzz`, not here, and uses `Pcg32` from this crate
(`docs/subsystems/cli-and-tools.md`).

```rust
pub fn check<T: Debug>(
    name: &str,
    cases: u32,
    generate: impl Fn(&mut Pcg32) -> T,
    property: impl Fn(&T) -> Result<(), String>,
);
```

A property test checks one property against many generated inputs. Every case gets its own
generator, seeded from the run's seed, the property's name, and the case number. The run's seed
comes from the `SOFTSHELL_SEED` environment variable, or `DEFAULT_SEED` (`0x5EED`) when it is
unset, so a run in continuous integration (CI) replays exactly. A failure panics with the case,
the input, the property's message, and the line that replays it. `check_sized` grows the input
size from 0 to 100 and reports the smallest size that still fails.

The port settled the details:

- `SOFTSHELL_SEED` is a `u64` in decimal, or in hex after `0x`. Any other value makes `check` and
  `check_sized` panic with the reason.
- A failing case of `check_sized` runs again with the same generator seed at every smaller size.
- A report shows at most 4,096 bytes of the input's `Debug` text and of the message.
- A generator or property that panics fails its case, as an `Err` does.
- `assert_approx!(a, b)` passes when `|a - b| <= tolerance * max(1, |a|, |b|)`: relative to the
  values' size, but never tighter than the tolerance itself near zero. The tolerance is `1e-9`
  unless the call gives a third argument. NaN is never near any value.

## Invariants

1. No `ByteReader` method panics on any input, and a failed read leaves the reader unchanged.
2. Every varint value has exactly one accepted encoding, and decoding then encoding returns the
   input bytes.
3. A declared size or count larger than its limit, or than the remaining input, is an error
   before any allocation.
4. `crc32c(b"123456789") == 0xE306_9283`, `extend(crc32c(a), b) == crc32c(a ++ b)`, and
   `unmask(mask(x)) == x` for every `x`.
5. `fnv1a64` and `Pcg32` give the pinned outputs on every target.
6. `IdGenerator` issues strictly increasing IDs, whatever the clock does.
7. Formatting a `Timestamp` as RFC 3339 and parsing it back returns the same timestamp, for every
   timestamp in the range.
8. An `Id`'s text and bytes sort in the same order as its value.
9. The default `Limits` let one SST block holding a document of `max_document_bytes` decompress.
10. The crate contains no `unsafe` code and no `target_os` `cfg`.

## Tests

The ported unit tests keep their pre-reset names, in `#[cfg(test)] mod tests` beside each module.

| Invariant | Test | Task |
| :- | :- | :- |
| 1 | `bytes::tests::every_read_past_the_end_is_an_error`, `sub_reader_is_bounded_and_keeps_offsets` | M0.2 |
| 2 | `varint::tests::non_canonical_encodings_are_rejected`, `every_value_below_2_pow_21_has_exactly_one_encoding` | M0.2 |
| 3 | `varint::tests::read_len_checks_the_limit_then_the_input`, `bytes::tests::check_count_bounds_allocations_by_the_input` | M0.2 |
| 4 | `crc32c::tests::check_value`, `rfc_3720_vectors`, `slicing_by_8_equals_the_bytewise_reference_on_random_inputs`, `mask_round_trips` | M0.3 |
| 5 | `hash::tests::fnv1a64_known_values`, `rng::tests::matches_the_reference_output`, run on every CI runner | M0.3, M0.8 |
| 6 | `id::tests::monotonic_when_the_clock_steps_back`, `strictly_increasing_under_a_wandering_clock` | M0.4 |
| 7 | `civil::tests::every_day_in_the_range_matches_the_reference`, `both_ends_of_the_range_parse_and_one_nanosecond_beyond_does_not` | M0.4 |
| 8 | `id::tests::text_round_trips_and_sorts_like_the_value` | M0.4 |
| 9 | `limits::tests::defaults_match_the_spec`, and `limits::tests::default_limits_let_a_maximum_document_decompress`, new | M0.2 |
| 10 | `cargo xtask unsafe`, and the `forbid` lint at compile time | M0.6 |

- The harness tests its own replay: `crates/core/tests/check_replay.rs` checks that one seed gives
  the same cases (M0.4).
- The integration tests in `crates/core/tests/` port with the crate, except
  `sha256_cavp.rs` and its `vectors/` folder, which leave with SHA-256.
- `core`'s decoders (varints, RFC 3339 text, `Id` text) read outside data only inside the codec's
  formats, so the codec's fuzz targets exercise them (`docs/subsystems/codec.md`).
