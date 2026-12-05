# Subsystem: `softshell-codec`

`softshell-codec` holds every byte format the engine reads or writes, apart from the storage
engine's own file layouts: the value model (`Value`), JSON and JSONC text, SDOC (the binary
encoding of stored documents), keycode (the order-preserving encoding of keys), SLZ block
compression, record framing for the write-ahead log (WAL) and the manifest, and the typed
conversions between Rust types and `Value`. It does no I/O: every function works on byte slices and
strings. It guarantees that each value has exactly one encoding in each binary format, that every
decoder rejects malformed or oversized input with an error before allocating, and that keycode's
byte order equals value order. ADR-0013 (the value model, SDOC, and keycode, with one canonical
NaN) defines its formats, ADR-0016 (CRC-32C on every record and block; every format versioned)
versions them, and ADR-0017 (limits on every input) bounds every decoder. M0.5 ported `Value` and
JSON from commit `0460966`, M2.1 built SDOC, M2.2 built keycode, M2.3 built SLZ, M2.4 built
record framing, and M2.5 built the typed conversions.

## Why one codec crate, with formats of our own

Every layer above needs the same value model: documents, graph properties, query documents, and
the CLI's import and export all use `Value`. Keeping every format in one crate with no I/O means
each decoder can be fuzzed and tested in isolation, and the storage engine depends on byte-level
promises (one encoding per value, prefix-free keys) that live in one place.

The formats are the project's own because ADR-0002 (first-party dependencies only) rules out
serde, Protocol Buffers, and compression crates, and because a stored format must never change
when someone else's crate changes. `nadir-codec`'s KLZ compression was rejected for that reason
(ADR-0002). The cost is three binary formats to specify, version, keep fixtures for, and fuzz.

## The value model

Built in M0.5 as described here, ported from commit `0460966` without the `F32Vec` variant, which
existed for vector search (ADR-0001 moves vector search to the backlog).

```rust
pub enum Value {
    Null,
    Bool(bool),
    Int(i64),
    Float(f64),
    String(String),
    Bytes(Vec<u8>),
    Timestamp(Timestamp),   // i64 nanoseconds since the Unix epoch, UTC
    Id(Id),                 // 128-bit, from softshell-core
    Array(Vec<Value>),
    Object(Object),         // insertion-ordered; no repeated key
}
```

- **Order:** `Null < Bool < numbers < String < Bytes < Id < Timestamp < Array < Object`.
  - `Int` and `Float` compare by exact mathematical value, so `5` equals `5.0`, and
    `i64::MAX` compares correctly with the nearest `f64`.
  - NaN (not a number) equals NaN and sorts after every other number; `-0.0` equals `0.0`.
  - Strings and bytes compare byte by byte; arrays and objects compare element by element, with
    a shorter prefix first.
  - `PartialEq`, `Eq`, `Ord`, and `Hash` all follow this order. `Value::identical` compares
    variants and bits instead, for round-trip tests.
- **One canonical NaN:** every NaN is one value, whatever its sign and payload bits, and is
  stored as `0x7ff8000000000000` (ADR-0013).
- **Field names** in stored documents are 1–1,024 bytes of UTF-8, contain no `.` (the path
  separator), and don't start with `$`, which marks operators and extended JSON.
- `Object` keeps insertion order and never holds two equal keys: `insert` replaces a value in
  place, and building one from a list rejects a repeated key.
- `value!` builds a `Value` with JSON-like syntax; `From` converts the common Rust types, but not
  `Vec<u8>`, so a vector of integers never becomes `Bytes` by inference.

## JSON and JSONC

Built in M0.5 as described here, ported from commit `0460966`.

```rust
// softshell_codec::json
pub fn parse(text: &str, limits: Limits) -> Result<Value, JsonError>;
pub fn to_string_compact(value: &Value) -> String;
pub fn to_string_pretty(value: &Value) -> String;

// softshell_codec::jsonc
pub fn parse(text: &str, limits: Limits) -> Result<Value, JsonError>;
```

- `json::parse` accepts RFC 8259 JSON. `jsonc::parse` also accepts `//` and `/* */` comments
  and a trailing comma after the last element, for configuration files written by people.
- A number with no fraction or exponent that fits an `i64` becomes `Int`; any other becomes a
  correctly rounded `Float`. Duplicate object keys, lone surrogates, unescaped control
  characters, a leading byte-order mark, and trailing text are errors.
- **Extended JSON** writes the types JSON lacks as one-key objects, in both directions:

  | Value | JSON form |
  | :- | :- |
  | `Id` | `{"$id": "01JBX…"}`, 26 Crockford base32 characters |
  | `Timestamp` | `{"$ts": "2026-12-02T12:00:00.000000001Z"}`, RFC 3339 |
  | `Bytes` | `{"$bytes": "…"}`, padded base64 (RFC 4648) with one accepted text per byte string |
  | Non-finite `Float` | `{"$float": "NaN" \| "Infinity" \| "-Infinity"}` |

  These four keys are reserved: an object whose first key is one of them must have no other, and
  one of them anywhere else is an error. The pre-reset `$f32vec` form isn't ported, so
  `$f32vec` is an ordinary key, like an operator such as `$in`.
- **Limits:** the text against `max_document_bytes`, each unescaped string against
  `max_string_bytes`, each container against `max_entries`, and nesting against `max_depth`.
- **Writers** give one text per value: floats in the shortest form that reads back to the same
  bits, always with a `.` or an exponent, so they read back as `Float`.
- `JsonError` carries the kind, byte offset, line, and column. Its `Display` shows at most one
  escaped character of the input and never a key, so it is safe to log. A number outside the
  `f64` range is `JsonErrorKind::NumberOutOfRange`, which names no type, because the pre-reset
  `"f32"` case was for `$f32vec` elements.

## SDOC: binary documents (format version 1)

Built in M2.1 as described here. A stored document is one version byte, `0x01`, followed by one
value: a tag byte and a payload.

| Tag | Type | Payload |
| :- | :- | :- |
| `0x00` | Null | none |
| `0x01`, `0x02` | false, true | none |
| `0x03` | Int | Zigzag varint |
| `0x04` | Float | 8 bytes, little-endian IEEE 754 bits; NaN only as `0x7ff8000000000000` |
| `0x05` | String | Varint length, then UTF-8 bytes, validated on decode |
| `0x06` | Bytes | Varint length, then the bytes |
| `0x07` | Timestamp | Zigzag varint nanoseconds |
| `0x08` | Id | 16 bytes, big-endian |
| `0x09` | Array | Varint byte length of the rest, varint count, then the values |
| `0x0A` | Object | Varint byte length of the rest, varint count, then per field a varint key length, the key, and the value |

```rust
// softshell_codec::sdoc
pub fn encode(value: &Value) -> Vec<u8>;
pub fn decode(bytes: &[u8], limits: Limits) -> Result<Value, SdocError>;
pub fn field<'a>(bytes: &'a [u8], name: &str, limits: Limits)
    -> Result<Option<&'a [u8]>, SdocError>;
pub fn decode_value(bytes: &[u8], limits: Limits) -> Result<Value, SdocError>;
```

- Containers carry their byte length, so `sdoc::field` can skip to one top-level field without
  decoding the others; projections and index maintenance use it. The byte length counts every
  byte after the length varint: the count and the entries.
- Each value has one encoding: minimal varints, no unused tags (`0x0B` and above are errors, so
  the pre-reset `F32Vec` tag can't be read), and one NaN.
- The decoder checks depth, total size, and every declared length against `Limits` and the
  remaining input before allocating.

The code settles what the design above left open:

- `field` returns the field's value as its tag and payload, with no version byte, and
  `decode_value`, which M2.1 added for the purpose, decodes those bytes. `field` steps over each
  earlier field by its framing and stops at the one it returns, so it checks less than `decode`
  does. A document that `decode` rejects can still give a field, and one that `decode` accepts
  gives each of its fields as `decode` reads them. A document whose value isn't an object has no
  fields. Given a repeated key, which `decode` rejects, `field` returns the first.
- **Limits:** the input against `max_document_bytes`, before anything else; nesting against
  `max_depth`, counted as JSON counts it, so 64 nested arrays decode at the default and 65 don't;
  each string, byte string, and key against `max_string_bytes`; and each count against
  `max_entries`. Each limit is checked before the input, so a string length of 2^64 − 1 in a
  short document is `StringTooLong`, not a truncation. A container's byte length is checked
  against the input only. Because each level of nesting counts against the same bytes, a
  container reserves room for at most 1,024 entries before they decode.
- **Errors:** an `SdocError` has a byte offset and one of these kinds. Its `Display` shows the
  offset and the kind, never a byte, string, or key of the input.

  | Kind | When | Offset |
  | :- | :- | :- |
  | `TooLarge { max, found }` | The input is over `max_document_bytes` | 0 |
  | `UnsupportedVersion { found }` | The first byte isn't `0x01` | 0 |
  | `UnknownTag { tag }` | A tag of `0x0B` or above | The tag |
  | `NonCanonicalNan { bits }` | A NaN other than `0x7ff8000000000000` | The float's tag |
  | `InvalidUtf8(Utf8Error)` | A string or key that isn't UTF-8 | The first byte that isn't |
  | `DuplicateKey { key }` | A key repeats an earlier key of its object; found when the object ends | The repeated key's length |
  | `TooDeep { max }` | A container nested past `max_depth` | Its tag |
  | `StringTooLong { max, found }` | A string, byte string, or key over `max_string_bytes` | Its length |
  | `TooManyEntries { max, found }` | A count over `max_entries` | The count |
  | `Malformed(Context<CoreError>)` | The input ends early, a varint isn't canonical, a length or count needs more bytes than hold it, or bytes are left after a value or inside a container | Where the `CoreError` says |

## Keycode: order-preserving keys

Built in M2.2 as described here (format version 1). `keycode::encode` encodes a tuple of values,
each ascending or descending, so that comparing two encodings byte by byte gives the same answer
as comparing the tuples. Document IDs, index entries, and graph keys all use it.

| Element | Encoding |
| :- | :- |
| Null | `0x10` |
| false, true | `0x20`, `0x21` |
| Number | `0x30`, the 8-byte order key of the nearest `f64` (`-0.0` as `0.0`), then a 2-byte correction holding the exact difference for large `Int`s |
| NaN | `0x31` |
| String | `0x40`, the bytes with `0x00` escaped as `0x00 0xFF`, then `0x00 0x01` |
| Bytes | `0x50`, escaped and terminated like String |
| Id | `0x60`, 16 bytes, big-endian |
| Timestamp | `0x70`, the `i64` with its sign bit flipped, big-endian |
| Array | `0x80`, each element, then `0x00` |
| Object | `0x90`, each key as a String element and then its value, then `0x00` |

```rust
// softshell_codec::keycode
pub enum Order { Asc, Desc }
pub struct KeyPart<'a> { pub value: &'a Value, pub order: Order }

pub fn encode(parts: &[KeyPart<'_>]) -> Vec<u8>;
pub fn decode(bytes: &[u8], limits: Limits) -> Result<Vec<(Value, Order)>, KeycodeError>;
```

- Equal numbers encode to the same bytes whatever their type, so `5` and `5.0` are one key.
- Every element encoding is prefix-free, meaning no encoding is the start of another. A
  descending element inverts every byte of its encoding, which reverses its order.
- Decoding returns `Int` for an integral number that fits an `i64` and `Float` otherwise:
  keycode keeps value order, not the numeric type. A caller that needs the original type reads
  the record.
- An encoding longer than `max_key_bytes` is an error.

The code settles what the design above left open:

- **Numbers:** every number element is 11 bytes. The order key is the `f64`'s bits, big-endian,
  with the sign bit set for a positive number and every bit inverted for a negative one, so the
  keys sort as the floats do. The correction is the `Int` minus its nearest `f64` (rounded to
  the nearest, ties to even), as a signed 16-bit integer with its sign bit flipped, big-endian.
  It is zero for every `Float` and for every `Int` that an `f64` holds exactly, which is every
  `Int` within ±2^53, and at most 512 either way, because `f64`s just below 2^63 are 1,024
  apart. Every number carries a correction, even a zero one: if only some did, a number that
  needs none, followed by the next element's tag, could compare wrongly against one that does.
- **Order of each element:** the 11 tags and their 11 inverses are 22 different bytes, so
  `decode` tells each element's order from its first byte and returns it beside the value.
  Inside an element, every byte is in that element's order.
- **Encoding is unchecked:** `encode` can't fail and checks no limit, like `sdoc::encode`. A
  caller that stores a key compares its length with `max_key_bytes` before writing it, as the
  documents crate will for `DocError::KeyTooLong` in M6.5 (`docs/subsystems/documents.md`). The
  decoder rejects a longer key.
- **Limits:** `decode` checks the input against `max_key_bytes` before reading it, and nesting
  against `max_depth`, counted as JSON and SDOC count it. No other limit applies, because every
  byte of a string and every entry of a container takes at least one byte of the key, so the
  key's length bounds them. Empty input is a key of no elements.
- **One encoding per key:** `decode` accepts exactly the bytes `encode` writes. An order key of
  NaN or `-0.0`, and a correction that `encode` wouldn't write for the number it makes, are
  errors, as are an object key that isn't a String element and a repeated key.
- **Errors:** a `KeycodeError` has a byte offset and one of these kinds. Its `Display` shows the
  offset and the kind, never a byte, string, or key of the input apart from a byte that starts
  no element.

  | Kind | When | Offset |
  | :- | :- | :- |
  | `TooLong { max, found }` | The input is over `max_key_bytes` | 0 |
  | `UnknownTag { tag }` | A byte that starts no element: at the start of a key's element, one that is neither a tag nor an inverted tag; inside an element, one that isn't a tag in the element's order. `tag` is the byte as it is in the input | The byte |
  | `NonCanonicalNumber` | An order key of NaN or `-0.0`, or a correction that doesn't make the number an `i64` whose nearest `f64` is the order key's | The number's tag |
  | `InvalidEscape` | A `0x00` in a String or Bytes element followed by a byte other than `0xFF` or `0x01` (inverted when descending) | The `0x00` |
  | `InvalidUtf8(Utf8Error)` | A String element or object key that isn't UTF-8 once unescaped | The first byte that isn't |
  | `KeyNotString` | An object entry that doesn't start with a String element | Its first byte |
  | `DuplicateKey { key }` | A key repeats an earlier key of its object; found when the object ends | The repeated key's tag |
  | `TooDeep { max }` | A container nested past `max_depth` | Its tag |
  | `Malformed(Context<CoreError>)` | The input ends inside an element | Where the read that ran out began |

## SLZ: block compression (format version 1)

Built in M2.3 as described here. SLZ is an LZ77 format (one that replaces repeated byte runs with
a back reference to an earlier copy) for SST blocks, designed for fast decoding.

- A stream is a varint decompressed length, then sequences until that many bytes are produced.
- A sequence is a token byte (literal length in the high four bits, match length minus four in
  the low four, and 15 meaning more length follows as a varint), the literal bytes, a 2-byte
  little-endian offset from 1 to 65,535, and the match. The last sequence holds literals only.
- The encoder is greedy, with a reused 4,096-entry hash table of 4-byte prefixes, so it is
  deterministic and allocates nothing per call beyond its output.
- The decoder checks the declared length against `max_decompressed_bytes`, every offset against
  the bytes already produced, and every length against the output that remains.
- A caller stores SLZ only when it saves at least 12.5%; the storage engine records which form a
  block uses.

```rust
// softshell_codec::slz
pub fn compress(input: &[u8]) -> Vec<u8>;
pub fn decompress(input: &[u8], limits: Limits) -> Result<Vec<u8>, SlzError>;
```

The code settles what the design above left open:

- **Where the extra lengths go:** a literal length of 15 or more is 15 in the token and a varint
  of the rest right after the token, before the literals. A match length of 19 or more is 15 in
  the token and a varint of the rest right after the offset. So a sequence is laid out as LZ4's
  is, with varints in place of LZ4's runs of `0xFF` bytes:

  ```text
  token | [literal length - 15] | literals | offset (u16 LE) | [match length - 19]
  ```

- **How a stream ends:** after each sequence's literals, the decoder compares the output with
  the declared length. When they are equal, that sequence is the last: its token's low four bits
  must be zero, it has no offset or match, and the input must end after it. So every stream ends
  with a literals-only sequence, which holds no literals when a match completed the output, and
  the empty input is `00 00`. The output length alone decides where a stream ends, so a reader
  never mistakes a cut-off stream for a complete one.
- **Matches may overlap their output:** an offset smaller than the match length copies bytes the
  match itself is producing, so offset 1 repeats the last byte: `aaaaa` is
  `05 10 61 01 00 00`. The decoder copies such a match in rounds, each as long as the bytes from
  its start that already exist, so the copied span doubles each round.
- **No version byte:** a stream carries none. The compression type in each SST block's trailer,
  and the SST format version, say which version a block uses (`docs/05-release.md`).
- **Many streams per input:** unlike SDOC and keycode, SLZ doesn't give each input one encoding,
  and `decompress` accepts every valid stream. The fixtures test the decoder only, so a later
  encoder may choose other matches within version 1.
- **The encoder:** at each position with four bytes left, it hashes those four bytes (read as a
  little-endian `u32`, multiplied by 2,654,435,761, keeping the top 12 bits of the 32-bit
  product) and swaps the current position into that slot of the table. "Reused" means each slot
  holds only the latest position, with no chains. If the slot's earlier position is 1 to 65,535
  bytes back and holds the same four bytes, the encoder extends the match as far as the bytes
  agree, writes a sequence, and continues after the match, without recording the positions
  inside it; otherwise it moves on one byte. The table is a stack array of 4,096 `usize`s (32 KiB
  on 64-bit targets), zeroed on each call, so the output is the only heap allocation.
- **Size:** a stream is at most `n + n / 128 + 12` bytes for `n` bytes of input. A match produces
  at least one byte more than its token, offset, and extra length take, which pays for the first
  byte of its sequence's literal-length varint. Each further byte of a varint counts at least 128
  literals. The declared length, at most 10 bytes, and the last sequence's token and the first
  byte of its varint make up the 12. `slz_round_trips` and `growth_stays_within_the_bound` check
  the bound.
- **Limits:** `decompress` checks the declared length against `max_decompressed_bytes`, inclusive,
  before it reserves anything, then reserves at most 64 KiB, and grows the output as sequences
  produce it. Any length up to the limit takes only a few bytes to declare, so reserving it all
  would let a corrupt stream reserve the whole limit. No other limit applies: the declared length
  bounds the output, and each sequence but the last produces at least four bytes, which bounds
  the work.
- **Errors:** an `SlzError` has a byte offset and one of these kinds. Its `Display` shows the
  offset and the kind, never a byte of the input. A length in a varint saturates at `u64::MAX`.

  | Kind | When | Offset |
  | :- | :- | :- |
  | `TooLarge { max, found }` | The declared length is over `max_decompressed_bytes` | 0 |
  | `LiteralsPastEnd { found, remaining }` | A literal length is more than the output still needs, checked before the literals are read | The sequence's token |
  | `OffsetOutOfRange { offset, produced }` | An offset of 0, or one greater than the bytes produced so far, which reaches before the start of the output | The offset's first byte |
  | `MatchPastEnd { found, remaining }` | A match length is more than the output still needs | The sequence's token |
  | `MatchInLastSequence` | The sequence whose literals complete the output has a token with low bits that aren't zero | Its token |
  | `Malformed(Context<CoreError>)` | The input ends early, a varint isn't canonical, or bytes follow the last sequence | Where the read that failed began |

## Record framing (format version 1)

Built in M2.4 as described here. The WAL and the manifest are sequences of records written in
32 KiB blocks, following the design of LevelDB's log format, so a torn write (a write cut short by
a crash) damages at most the records it touched.

- Each fragment is a masked CRC-32C of its type and payload (4 bytes, little-endian), the payload
  length (2 bytes, little-endian), a type byte (`FULL`, `FIRST`, `MIDDLE`, or `LAST`), and the
  payload.
- A record that doesn't fit in the rest of a block continues in the next as more fragments. A
  block's last 1–6 bytes, too short for a header, are zeros.
- The reader reports a bad checksum or a cut-off fragment in the last block of the last file as a
  `TornTail`, and anywhere else as `Corruption`, each with its byte offset. The storage engine
  decides what each means (`docs/subsystems/storage-engine.md`).
- A record is at most 64 MiB; the transaction layer bounds write batches below that.

```rust
// softshell_codec::framing
pub const BLOCK_BYTES: usize = 32 * 1024;
pub const HEADER_BYTES: usize = 7;
pub const MAX_RECORD_BYTES: usize = 64 * 1024 * 1024;

pub struct Writer { /* the file offset of the next byte */ }
impl Writer {
    pub const fn new() -> Self;
    pub fn append(&mut self, record: &[u8], out: &mut Vec<u8>) -> Result<(), RecordTooLarge>;
    pub fn offset(&self) -> u64;
}

pub enum FilePosition { Last, Earlier }
pub struct Reader<'a> { /* the file's bytes, its position, and where the next record starts */ }
impl<'a> Reader<'a> {
    pub const fn new(file: &'a [u8], position: FilePosition) -> Self;
    pub fn offset(&self) -> u64;
}
impl<'a> Iterator for Reader<'a> { type Item = Result<Cow<'a, [u8]>, FramingError>; }

pub enum FramingErrorKind { TornTail(Damage), Corruption(Damage) }
```

The code settles what the design above left open:

- **The header:** a fragment is laid out as below. The checksum is CRC-32C over the type byte and
  then the payload, masked with `softshell_core::crc32c::mask`. The types are `FULL` = 1, `FIRST`
  = 2, `MIDDLE` = 3, and `LAST` = 4; 0 and 5–255 are unknown.

  ```text
  masked CRC-32C (u32 LE) | payload length (u16 LE) | type (u8) | payload
  ```

- **One framed form for each sequence of records:** the writer makes no choices. Each fragment
  holds as much of the record as its block has room for. A record whose rest fits in the room left,
  exactly or with room to spare, is a `FULL` fragment, or its `LAST`. Otherwise its fragment fills
  the block: a `FIRST`, then a `MIDDLE` for each whole block, and a `LAST` that holds at least one
  byte. So when a block has exactly 7 bytes left, an empty record there is an empty `FULL`, and any
  other record starts with an empty `FIRST`. The reader accepts only this form: a `FIRST` or
  `MIDDLE` that ends before its block does, and an empty `LAST`, are corruption.
- **Padding is written with the fragment after it:** when 1–6 bytes are left in a block, `append`
  writes the zeros that fill them in the same call as the next fragment. So a file written whole
  never ends inside or right after padding, and a file that does was cut.
- **The reader works on a whole file:** the crate does no I/O, so `Reader` takes the file's bytes.
  A record of one `FULL` fragment is borrowed from them, and a longer one is joined into a new
  vector. `FilePosition::Last` marks the newest WAL segment, or a manifest, which is one file.
- **Limits:** `MAX_RECORD_BYTES` belongs to the format, not to `Limits`: `append` refuses a longer
  record with `RecordTooLarge` and writes nothing, and the reader checks each record against it as
  it joins the fragments, before it copies each payload. A record's vector grows only by payloads
  already read, so a corrupt file can't make the reader reserve more than the file holds.
- **Torn tail or corruption:** the reader stops at the first damage. Four kinds of damage are what
  a cut-short write leaves: `CutOff`, `BadChecksum`, `PastBlock`, and `NonZeroPadding`. One of
  them whose offset is in the last block of a `FilePosition::Last` file, the block that holds the
  file's last byte, is `TornTail`; anywhere else it is `Corruption`. The other five kinds are
  `Corruption` wherever they are: a fragment whose checksum matches was written whole, so if the
  writer wouldn't have written it, a crash didn't cause it. A header of zeros, which some
  filesystems show where a crash lost appended bytes, has a checksum that doesn't match, so a
  zeroed tail in the last block is a `TornTail`.
- **Where the valid records end:** after an error, `Reader::offset()` is the end of the last whole
  record, so the file's first `offset()` bytes are exactly the records read, framed. The storage
  engine reports the size of a torn tail from it. A writer never appends after a torn tail: it
  starts a new file.
- **Errors:** a `FramingError` has a byte offset and a kind, `TornTail(Damage)` or
  `Corruption(Damage)`. Its `Display` shows the offset, the class, and the damage, and never a
  byte of a payload: only a header's length or type, for the damage that names one.

  | `Damage` | When | Offset |
  | :- | :- | :- |
  | `CutOff` | The file ends inside a fragment, inside a block's padding or right after it, or where the next fragment of an unfinished record was due | The fragment or padding the file ends in; the file's length when it ends after whole padding or between the fragments of a record |
  | `BadChecksum` | A fragment's stored checksum doesn't match its type and payload | The fragment |
  | `PastBlock { length }` | A header's payload length runs past the end of its block | The fragment |
  | `NonZeroPadding` | The 1–6 bytes at the end of a block aren't all zeros | The padding |
  | `UnknownType { found }` | A fragment whose checksum matches has a type other than 1–4 | The fragment |
  | `OutOfOrder { found }` | A `MIDDLE` or `LAST` with no record unfinished, or a `FULL` or `FIRST` before an unfinished record's `LAST` | The fragment |
  | `ShortFragment` | A `FIRST` or `MIDDLE` ends before its block does | The fragment |
  | `EmptyLast` | A `LAST` holds no bytes | The fragment |
  | `TooLarge { found }` | A record's fragments hold more than `MAX_RECORD_BYTES` | The fragment that passes the limit |

## Typed conversions

Built in M2.5 as described here, in the module `convert`. `ToValue` and `FromValue` convert Rust
types to and from `Value`, and the `record!` macro implements both for a plain struct, with no
procedural macros and no serde (ADR-0013). Without them, every caller would pick fields out of an
`Object` by hand and check each one's variant.

```rust
pub trait ToValue { fn to_value(&self) -> Value; }
pub trait FromValue: Sized {
    fn from_value(value: &Value) -> Result<Self, ConvertError>;
    fn from_missing() -> Option<Self> { None } // `Option<T>` returns `Some(None)`
}

record! {
    pub struct Note { title: String, tags: Vec<String>, created: Timestamp }
}
```

- **The types:** `bool`; `i8`, `i16`, `i32`, `i64`, `u8`, `u16`, and `u32`, as `Int`; `f64`, as
  `Float`; `String` (and `str`, which converts only to a `Value`); `Timestamp`; `Id`; `Value` and
  `Object`, as themselves; `Vec<T>` (and slices, to a `Value` only), as `Array`; and `Option<T>`,
  with `None` as `Null`. `u64` and `usize` have no conversion, because some of their values don't
  fit an `Int`, and a `Vec<u8>` is an array of integers: a field that holds bytes is a `Value`.
- **Strict reading:** each type reads only the variant it writes, so an `i64` doesn't read
  `Float(5.0)`, which `Value::as_i64` also refuses. The one exception is `f64`, which also reads
  an `Int` it holds exactly, because `value!` and JSON write `2` as an `Int`: `2^53` reads, and
  `2^53 + 1` is an error. An integer outside the Rust type's range, such as `300` for a `u8`, is
  an error too, never a truncated number.
- **Records:** `record!` takes one struct with named fields, written as Rust declares it, with
  attributes, doc comments, and visibility. `to_value` writes an `Object` with one entry per
  field, in declared order, keyed by the field's name without the `r#` of a raw identifier, and
  writes `null` for `None`. `from_value` reads the fields in declared order, then rejects any
  other entry. A missing field is an error unless its type's `from_missing` gives a value, which
  only `Option` does, so a missing `Option` field reads as `None`, as `null` does. A field's
  type can be another record, or a caller's own type with hand-written conversions. Tuple and
  unit structs, enums, generics, and renamed keys aren't supported.
- **Errors:** `ConvertError` holds a `ConvertErrorKind` and a path, a list of `PathSegment`s
  (`Field(name)` or `Index(i)`) from the converted value to the place that was wrong, so
  `notes.2.title` is the field `title` of the third element of `notes`. The kinds are:
  - `MissingField` and `UnknownField { entry }`, whose path ends at that field;
  - `WrongType { expected, found }`, with types as `Value::type_name` names them;
  - and `NotRepresentable { target }`, for a number the Rust type can't hold exactly.

  A record reports the first problem in this order: a value that isn't an object, then its fields
  in declared order, then the first entry that is no field, at its position in the object.
- **Safe to log:** `Display` writes the path and the kind, such as
  ``"`tags.1`: expected string, found int"``, or `top-level value` for an empty path. A path's
  fields are the record's own field names, which come from code, except an unknown field's key,
  which came from the value: `Display` leaves that one out and shows the entry's position
  instead, as `DuplicateKeyError` does.
- Converting walks the Rust type, not the value, so it recurses only as deeply as the types nest,
  apart from a `Value` field, which is cloned. Reading a record takes time proportional to its
  number of fields times its object's number of entries, because `Object::get` scans.

## Invariants

1. `Value`'s order is total, and `Eq`, `Ord`, and `Hash` agree with it.
2. For every value, `json::parse(&to_string_compact(&v))` is `identical` to `v`, given limits
   large enough; the same holds for `to_string_pretty`.
3. For every value, `sdoc::decode(&sdoc::encode(&v))` is `identical` to `v`, and for every input
   that decodes, encoding the result returns the same bytes.
4. For all tuples `a` and `b`, comparing `keycode::encode(a)` and `keycode::encode(b)` as bytes
   gives the same result as comparing `a` and `b`, ascending and descending.
5. For every input, `slz::decompress(&slz::compress(x))` returns `x`.
6. Framed records read back in order; a corrupted or cut-off fragment is `TornTail` only in the
   last block of the last file, and `Corruption` everywhere else.
7. No decoder panics, hangs, or allocates past `Limits` on any input.
8. Every NaN encodes to the canonical NaN, and a decoder rejects any other NaN.
9. Every version of each binary format stays readable: the fixtures of each version decode to the
   values stored beside them.
10. For every value `x` of a type with both conversions, records included,
    `T::from_value(&x.to_value())` returns `x`.
11. A conversion that fails returns the first problem, at a path that leads to it, and never
    panics, whatever the value.

## Tests

| Invariant | Test | Task |
| :- | :- | :- |
| 1 | `value::tests::the_order_is_total`, `numbers_compare_like_exact_rationals`, ported | M0.5 |
| 2 | `json::tests::writers_have_one_text_per_value`, `extended_json_round_trips_every_variant`, ported, and the property test `json::tests::json_round_trips`, which also checks that each limit one below what a value's text needs fails with that limit's error | M0.5 |
| 3 | The property tests `sdoc_round_trips` and `sdoc_reencodes_identically` | M2.1 |
| 4 | The property test `keycode_order_matches_value_order`, with integers and floats near ±2^53 and ±2^63, and `keycode::tests::numbers_near_2_53_and_2_63_sort_exactly`, which compares every pair of 96 such numbers, ascending and descending | M2.2 |
| 5 | The property test `slz_round_trips`, over random bytes, short patterns repeated, small alphabets, words, and copies of earlier slices from up to 70,000 bytes back, which also checks the size bound and that a limit one below the input's length fails with `TooLarge`; and `slz::tests::matches_reach_back_at_most_65_535_bytes` | M2.3 |
| 6 | `framing::tests::torn_tail_only_at_the_end_of_the_last_file`, which cuts four framed files within 16 bytes of every fragment's and padding's edges and at every multiple of 512 bytes; `every_flipped_byte_is_caught_where_its_fragment_starts`, which flips every byte of a two-block file, and the bytes near those edges in the other three; and the property test `framing_round_trips` | M2.4 |
| 7 | The fuzz targets `json`, `jsonc`, `sdoc`, `keycode`, `slz`, and `framing` in `fuzz/`, with seeds in `fuzz/corpus/<target>/` | M0.7, M2.1–M2.4 |
| 8 | `sdoc::tests::only_the_canonical_nan_decodes`, and `keycode::tests::only_the_canonical_numbers_decode` | M2.1, M2.2 |
| 9 | `crates/codec/tests/fixtures.rs`, reading `tests/fixtures/sdoc/v1/`, where each `.sdoc` file has its value beside it as extended JSON; `tests/fixtures/keycode/v1/`, where each `.keycode` file has beside it a JSON array of its parts, each `{"asc": value}` or `{"desc": value}`; `tests/fixtures/slz/v1/`, where each `.slz` stream has beside it, in a `.raw` file, the bytes it decompresses to; and `tests/fixtures/framing/v1/`, where each `.framing` file has beside it a JSON array of its records, each `{"$bytes": …}` | M2.1–M2.4 |
| 10 | The property test `convert::tests::records_round_trip`, over records with a field of every type, nested records, and NaN, `-0.0`, and the `i64` and `Timestamp` extremes; `scalars_read_back_what_they_write`; and `records_convert_to_a_value_and_back_unchanged` in `tests/downstream.rs`, which also sends a record through SDOC and extended JSON | M2.5 |
| 11 | The property test `convert::tests::reading_any_value_explains_itself`, which reads random values that are often a record, often nearly one, and sometimes any value, and checks that each error names a real problem where its path says, and that it meets every kind of error | M2.5 |

- Each fuzz target also asserts the round trip: whatever decodes must re-encode to the same bytes.
- `sdoc::tests` also feeds the decoder empty, truncated, oversized, and deeply nested input,
  every unknown tag, non-canonical varints, and each limit at its value and one past it, and
  checks the exact error and offset of each. `sdoc_round_trips` also checks that `field` finds
  every top-level field of an object as `decode` reads it.
- `keycode::tests` likewise checks the exact error and offset of every byte that starts no
  element, every invalid escape, every non-canonical number it lists, every cut through a key,
  and each limit at its value and one past it, in both orders. `keycode_round_trips` checks that
  each key decodes to its values, with whole floats as `Int`, and encodes back to the same bytes.
- `slz::tests` checks the exact stream `compress` writes for each kind of sequence, and the exact
  error and offset of each `SlzErrorKind`: a declared length at the limit and one past it, offsets
  of 0, one past the output, and 65,535, lengths past the end with and without a varint, a match
  in the last sequence for each of the 15 nonzero low bits, trailing bytes, every cut through a
  stream, and non-canonical varints in each of the three places a varint goes.
- `framing::tests` checks the exact bytes `append` writes for each kind of fragment and padding,
  including an empty `FIRST` and an empty record in a block's last 7 bytes, and the exact error
  and offset of each `Damage`, in the last block of the last file, before it, and in an earlier
  file: every byte of padding made nonzero, lengths one within and one past the block, a zeroed
  tail inside and past the last block, unknown types, each fragment out of order, a short `FIRST`
  and `MIDDLE`, an empty `LAST`, and a record of exactly `MAX_RECORD_BYTES` and one whose
  fragments pass it. Each flipped or cut file must read back the records before the damage,
  never a wrong one, and leave `Reader::offset()` at their end.
- The ported JSON tests include the RFC 8259 examples and the base64 vectors of RFC 4648;
  `base64` is fuzzed through the `json` target's `$bytes` form.
- `convert::tests` checks each type's variant, each type against all ten variants, each integer
  type one past each end of its range, the `f64` edges near `2^53` and `2^63`, the order in which a
  record reports its problems, raw identifiers, an empty record, and the exact `Display` of each
  kind, at the top level and nested.
- `crates/codec/tests/downstream.rs`, ported in M0.5, uses the crate only through its public API,
  as a crate above would. From M2.5 it also expands `record!` there, under Clippy with warnings
  as errors: the `Note` above, as written but named `Entry`, a nested record, and a field of the
  caller's own type.
