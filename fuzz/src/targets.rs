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

//! The fuzz targets: each feeds an input to one decoder and checks what it
//! can of the answer ("The fuzzer" in `docs/subsystems/cli-and-tools.md`).
//!
//! A decoder that rejects an input with an error is working as designed
//! (ADR-0017, hostile input returns an error). A target returns an error
//! only for a wrong answer, which the driver saves as a finding, as it does
//! a panic or a hang.

use std::borrow::Cow;
use std::ops::Bound;
use std::path::Path;
use std::sync::Arc;

use softshell_codec::framing::{
    self, BLOCK_BYTES, FilePosition, FramingError, FramingErrorKind, RecordTooLarge,
};
use softshell_codec::json::{self, JsonError, JsonErrorKind};
use softshell_codec::jsonc;
use softshell_codec::keycode::{self, KeyPart, KeycodeError, KeycodeErrorKind, Order};
use softshell_codec::sdoc::{self, SdocError, SdocErrorKind};
use softshell_codec::slz::{self, SlzError, SlzErrorKind};
use softshell_codec::value::{Object, Value};
use softshell_core::bytes::ByteReader;
use softshell_core::clock::Timestamp;
use softshell_core::id::Id;
use softshell_core::limits::Limits;
use softshell_platform::mem::MemVfs;
use softshell_platform::vfs::Vfs;
use softshell_storage::batch::{BatchError, MAX_BATCH_BYTES, Op, WriteBatch};
use softshell_storage::error::{CorruptionDetail, StorageError};
use softshell_storage::key::{InternalKey, Sequence, ValueKind};
use softshell_storage::manifest::{
    CURRENT_FILE, CurrentError, IDENTITY_FILE, ManifestHeader, ManifestReplay, ManifestWriter,
    VersionEdit, decode_current, decode_identity, encode_current, encode_identity, manifest_name,
    parse_manifest_name, read_current, read_identity, read_manifest, replay,
};
use softshell_storage::sst::{
    Block, BlockBuilder, BlockCursor, BlockHandle, BlockKind, Footer, SstError, Table, TableEntry,
    TableOptions, TableWriter,
};
use softshell_storage::version::VersionSet;
use softshell_storage::wal::{Replayer, SegmentHeader, TornTail};

/// One decoder to fuzz.
#[derive(Clone, Copy, Debug)]
pub(crate) struct Target {
    /// The name `--target` takes, which also names the target's folders
    /// under `corpus/` and `crashes/`.
    pub(crate) name: &'static str,
    /// What it decodes, for the usage text.
    pub(crate) about: &'static str,
    /// Runs one input. An error is a wrong answer, described for the
    /// developer.
    pub(crate) run: fn(&[u8]) -> Result<(), String>,
}

/// Every target, in the order a run without `--target` runs them.
pub(crate) static TARGETS: [Target; 14] = [
    Target {
        name: "json",
        about: "JSON text, `softshell_codec::json::parse`",
        run: json_target,
    },
    Target {
        name: "jsonc",
        about: "JSONC text, `softshell_codec::jsonc::parse`",
        run: jsonc_target,
    },
    Target {
        name: "sdoc",
        about: "SDOC documents, `softshell_codec::sdoc::decode` and `field`",
        run: sdoc_target,
    },
    Target {
        name: "keycode",
        about: "keycode keys, `softshell_codec::keycode::decode`",
        run: keycode_target,
    },
    Target {
        name: "slz",
        about: "SLZ streams, `softshell_codec::slz::decompress`",
        run: slz_target,
    },
    Target {
        name: "framing",
        about: "framed log files, `softshell_codec::framing::Reader`",
        run: framing_target,
    },
    Target {
        name: "wal_segment",
        about: "WAL segments, `softshell_storage::wal::Replayer::read_segment`",
        run: wal_segment_target,
    },
    Target {
        name: "wal_batch",
        about: "WAL batch records, `softshell_storage::batch::WriteBatch::decode`",
        run: wal_batch_target,
    },
    Target {
        name: "sst_block",
        about: "SST blocks, `softshell_storage::sst::Block::decode` and `BlockCursor`",
        run: sst_block_target,
    },
    Target {
        name: "sst_footer",
        about: "SST footers and block handles, `softshell_storage::sst::Footer::decode`",
        run: sst_footer_target,
    },
    Target {
        name: "sst_file",
        about: "SST files, `softshell_storage::sst::Table::open`, `get`, and `range`",
        run: sst_file_target,
    },
    Target {
        name: "manifest",
        about: "manifests, `softshell_storage::manifest::replay`",
        run: manifest_target,
    },
    Target {
        name: "current_file",
        about: "`CURRENT` files, `softshell_storage::manifest::decode_current`",
        run: current_file_target,
    },
    Target {
        name: "identity_file",
        about: "`IDENTITY` files, `softshell_storage::manifest::decode_identity`",
        run: identity_file_target,
    },
];

/// The target named `name`.
pub(crate) fn find(name: &str) -> Option<&'static Target> {
    TARGETS.iter().find(|target| target.name == name)
}

/// The type of `json::parse` and `jsonc::parse`.
type Parse = fn(&str, Limits) -> Result<Value, JsonError>;

/// JSON: what parses must survive tight limits as [`check_limits`] says,
/// and write and read back unchanged.
fn json_target(input: &[u8]) -> Result<(), String> {
    let text = as_text(input);
    let parsed = json::parse(&text, Limits::default());
    check_limits(json::parse, &text, parsed.as_ref())?;
    parsed.map_or(Ok(()), |value| {
        round_trip(&value, json::parse, json::to_string_compact)
    })
}

/// JSONC: as [`json_target`], and it must read every JSON text as JSON
/// does, since JSONC only adds comments and trailing commas.
fn jsonc_target(input: &[u8]) -> Result<(), String> {
    let text = as_text(input);
    let parsed = jsonc::parse(&text, Limits::default());
    check_limits(jsonc::parse, &text, parsed.as_ref())?;
    let plain = json::parse(&text, Limits::default());
    check_superset(plain.as_ref(), parsed.as_ref())?;
    parsed.map_or(Ok(()), |value| {
        round_trip(&value, json::parse, json::to_string_compact)
    })
}

/// The input as text, with each byte that isn't valid UTF-8 replaced by
/// U+FFFD, so every input reaches the parser.
fn as_text(input: &[u8]) -> Cow<'_, str> {
    String::from_utf8_lossy(input)
}

/// Limits small enough that the seeds and mutated inputs pass them, so
/// each limit check runs too.
fn tight_limits() -> Limits {
    let mut limits = Limits::default();
    limits.max_depth = 4;
    limits.max_document_bytes = 4096;
    limits.max_string_bytes = 16;
    limits.max_entries = 8;
    limits.max_key_bytes = 256;
    limits.max_decompressed_bytes = 4096;
    limits
}

/// Whether `kind` is a limit error, the only error tight limits may add.
fn is_limit(kind: &JsonErrorKind) -> bool {
    matches!(
        kind,
        JsonErrorKind::TooDeep { .. }
            | JsonErrorKind::TooLarge { .. }
            | JsonErrorKind::StringTooLong { .. }
            | JsonErrorKind::TooManyEntries { .. }
    )
}

/// Checks that tight limits only ever turn a value into a limit error:
/// a text that `parse` accepts under [`tight_limits`] must give the same
/// value under the defaults, whose result is `default`, and a text it
/// accepts under the defaults may fail under tight limits only with a
/// limit error.
fn check_limits(
    parse: Parse,
    text: &str,
    default: Result<&Value, &JsonError>,
) -> Result<(), String> {
    match (parse(text, tight_limits()), default) {
        (Ok(tight), Ok(value)) if tight.identical(value) => Ok(()),
        (Ok(_), Ok(_)) => Err("tight limits change the value parsed".to_owned()),
        (Ok(_), Err(err)) => Err(format!(
            "tight limits accept a text the defaults reject: {err}"
        )),
        (Err(err), Ok(_)) if !is_limit(err.kind()) => Err(format!(
            "tight limits reject a text the defaults accept, with an error that is not a limit: {err}"
        )),
        (Err(_), _) => Ok(()),
    }
}

/// Checks that JSONC, whose result is `jsonc`, reads a text JSON accepts
/// as the same value JSON does.
fn check_superset(
    json: Result<&Value, &JsonError>,
    jsonc: Result<&Value, &JsonError>,
) -> Result<(), String> {
    match (json, jsonc) {
        (Ok(plain), Ok(value)) if !plain.identical(value) => {
            Err("JSON and JSONC read the text as different values".to_owned())
        }
        (Ok(_), Err(err)) => Err(format!("JSONC rejects a text JSON accepts: {err}")),
        (Ok(_) | Err(_), _) => Ok(()),
    }
}

/// Checks that the text `write` gives for `value` reads back with `parse`
/// as an identical value, which `write` turns into the same text again.
/// The targets pass `json::parse` and `json::to_string_compact`.
fn round_trip(value: &Value, parse: Parse, write: fn(&Value) -> String) -> Result<(), String> {
    let text = write(value);
    let again = parse(&text, Limits::default())
        .map_err(|err| format!("the writer's text does not read back: {err}"))?;
    if !again.identical(value) {
        return Err("the writer's text reads back as a different value".to_owned());
    }
    if write(&again) != text {
        return Err("the writer gives two texts for one value".to_owned());
    }
    Ok(())
}

/// The type of `sdoc::decode` and `sdoc::decode_value`.
type Decode = fn(&[u8], Limits) -> Result<Value, SdocError>;

/// The type of `sdoc::field`.
type Field = for<'a> fn(&'a [u8], &str, Limits) -> Result<Option<&'a [u8]>, SdocError>;

/// SDOC: what decodes must survive tight limits as [`check_sdoc_limits`]
/// says, encode back to the input byte for byte, since each value has one
/// encoding, and give each of its top-level fields through `field`.
fn sdoc_target(input: &[u8]) -> Result<(), String> {
    let decoded = sdoc::decode(input, Limits::default());
    check_sdoc_limits(sdoc::decode, input, decoded.as_ref())?;
    let Ok(value) = decoded else {
        // `field` reads less than `decode`, so it may find a field in an
        // input that `decode` rejects. Either answer is right here; the
        // driver catches a panic or a hang.
        let _ = sdoc::field(input, "a", Limits::default());
        return Ok(());
    };
    check_reencodes(&value, input, sdoc::encode)?;
    check_fields(input, &value, sdoc::field, sdoc::decode_value)
}

/// Whether `kind` is a limit error, the only error tight limits may add.
fn is_sdoc_limit(kind: &SdocErrorKind) -> bool {
    matches!(
        kind,
        SdocErrorKind::TooLarge { .. }
            | SdocErrorKind::TooDeep { .. }
            | SdocErrorKind::StringTooLong { .. }
            | SdocErrorKind::TooManyEntries { .. }
    )
}

/// [`check_limits`] for SDOC: an input that `decode` accepts under
/// [`tight_limits`] must give the same value under the defaults, whose
/// result is `default`, and one it accepts under the defaults may fail
/// under tight limits only with a limit error.
fn check_sdoc_limits(
    decode: Decode,
    input: &[u8],
    default: Result<&Value, &SdocError>,
) -> Result<(), String> {
    match (decode(input, tight_limits()), default) {
        (Ok(tight), Ok(value)) if tight.identical(value) => Ok(()),
        (Ok(_), Ok(_)) => Err("tight limits change the value decoded".to_owned()),
        (Ok(_), Err(err)) => Err(format!(
            "tight limits accept an input the defaults reject: {err}"
        )),
        (Err(err), Ok(_)) if !is_sdoc_limit(err.kind()) => Err(format!(
            "tight limits reject an input the defaults accept, with an error that is not a limit: {err}"
        )),
        (Err(_), _) => Ok(()),
    }
}

/// Checks that `encode` turns `value`, decoded from `input`, back into
/// `input`.
fn check_reencodes(
    value: &Value,
    input: &[u8],
    encode: fn(&Value) -> Vec<u8>,
) -> Result<(), String> {
    if encode(value) == input {
        Ok(())
    } else {
        Err("the decoded value encodes to other bytes than the input".to_owned())
    }
}

/// Checks that `field` finds each top-level field of `value`, decoded from
/// `input`, with bytes that `decode_value` reads as `decode` read the
/// field, and finds nothing else.
fn check_fields(
    input: &[u8],
    value: &Value,
    field: Field,
    decode_value: Decode,
) -> Result<(), String> {
    let limits = Limits::default();
    let rejects = |err: SdocError| format!("`field` rejects a document `decode` accepts: {err}");
    let Some(object) = value.as_object() else {
        return match field(input, "", limits) {
            Ok(None) => Ok(()),
            Ok(Some(_)) => {
                Err("`field` finds a field in a document that isn't an object".to_owned())
            }
            Err(err) => Err(rejects(err)),
        };
    };
    for (key, expected) in object {
        let found = match field(input, key, limits) {
            Ok(Some(found)) => found,
            Ok(None) => return Err("`field` misses a field `decode` read".to_owned()),
            Err(err) => return Err(rejects(err)),
        };
        let found = decode_value(found, limits)
            .map_err(|err| format!("the bytes `field` returns don't decode: {err}"))?;
        if !found.identical(expected) {
            return Err("`field` returns another value than `decode` read".to_owned());
        }
    }
    let mut missing = String::from("\u{0}");
    while object.contains_key(&missing) {
        missing.push('\u{0}');
    }
    match field(input, &missing, limits) {
        Ok(None) => Ok(()),
        Ok(Some(_)) => Err("`field` finds a field the object doesn't have".to_owned()),
        Err(err) => Err(rejects(err)),
    }
}

/// The type of `keycode::decode`.
type DecodeKey = fn(&[u8], Limits) -> Result<Vec<(Value, Order)>, KeycodeError>;

/// The type of `keycode::encode`.
type EncodeKey = for<'a, 'b> fn(&'a [KeyPart<'b>]) -> Vec<u8>;

/// The most decoded parts [`check_key_order`] compares with each other, so
/// a key of thousands of one-byte elements costs a bounded time.
const MAX_COMPARED_PARTS: usize = 16;

/// Keycode: what decodes must survive tight limits as
/// [`check_keycode_limits`] says, encode back to the input byte for byte,
/// since each key has one encoding, and sort as its values do.
fn keycode_target(input: &[u8]) -> Result<(), String> {
    let decoded = keycode::decode(input, Limits::default());
    check_keycode_limits(keycode::decode, input, decoded.as_ref())?;
    let Ok(parts) = decoded else {
        return Ok(());
    };
    check_key_reencodes(&parts, input, keycode::encode)?;
    check_key_order(&parts, keycode::encode)
}

/// Whether `kind` is a limit error, the only error tight limits may add.
fn is_keycode_limit(kind: &KeycodeErrorKind) -> bool {
    matches!(
        kind,
        KeycodeErrorKind::TooLong { .. } | KeycodeErrorKind::TooDeep { .. }
    )
}

/// Whether two decoded keys hold identical values in the same orders.
fn same_parts(a: &[(Value, Order)], b: &[(Value, Order)]) -> bool {
    a.len() == b.len()
        && a.iter()
            .zip(b)
            .all(|((x, p), (y, q))| x.identical(y) && p == q)
}

/// [`check_limits`] for keycode: an input that `decode` accepts under
/// [`tight_limits`] must give the same parts under the defaults, whose
/// result is `default`, and one it accepts under the defaults may fail
/// under tight limits only with a limit error.
fn check_keycode_limits(
    decode: DecodeKey,
    input: &[u8],
    default: Result<&Vec<(Value, Order)>, &KeycodeError>,
) -> Result<(), String> {
    match (decode(input, tight_limits()), default) {
        (Ok(tight), Ok(parts)) if same_parts(&tight, parts) => Ok(()),
        (Ok(_), Ok(_)) => Err("tight limits change the key decoded".to_owned()),
        (Ok(_), Err(err)) => Err(format!(
            "tight limits accept an input the defaults reject: {err}"
        )),
        (Err(err), Ok(_)) if !is_keycode_limit(err.kind()) => Err(format!(
            "tight limits reject an input the defaults accept, with an error that is not a limit: {err}"
        )),
        (Err(_), _) => Ok(()),
    }
}

/// The parts of a decoded key, ready to encode.
fn key_parts(parts: &[(Value, Order)]) -> Vec<KeyPart<'_>> {
    parts
        .iter()
        .map(|(value, order)| KeyPart {
            value,
            order: *order,
        })
        .collect()
}

/// Checks that `encode` turns `parts`, decoded from `input`, back into
/// `input`.
fn check_key_reencodes(
    parts: &[(Value, Order)],
    input: &[u8],
    encode: EncodeKey,
) -> Result<(), String> {
    if encode(&key_parts(parts)) == input {
        Ok(())
    } else {
        Err("the decoded key encodes to other bytes than the input".to_owned())
    }
}

/// One value of each type, and numbers on both sides of zero, for decoded
/// values to be compared with.
fn probe_values() -> Vec<Value> {
    vec![
        Value::Null,
        Value::Bool(false),
        Value::Bool(true),
        Value::Int(-1),
        Value::Int(0),
        Value::Float(0.5),
        Value::Float(f64::INFINITY),
        Value::Float(f64::NAN),
        Value::String(String::new()),
        Value::String("a".to_owned()),
        Value::Bytes(Vec::new()),
        Value::Id(Id::from_u128(0)),
        Value::Timestamp(Timestamp::UNIX_EPOCH),
        Value::Array(Vec::new()),
        Value::Object(Object::new()),
    ]
}

/// Checks that each of the first [`MAX_COMPARED_PARTS`] decoded values,
/// encoded alone in its order, compares with the others of that order and
/// with [`probe_values`] as the values compare, reversed when descending.
fn check_key_order(parts: &[(Value, Order)], encode: EncodeKey) -> Result<(), String> {
    let probes = probe_values();
    let compared = parts.get(..MAX_COMPARED_PARTS).unwrap_or(parts);
    for (value, order) in compared {
        let element = |value| {
            encode(&[KeyPart {
                value,
                order: *order,
            }])
        };
        let mine = element(value);
        let others = compared
            .iter()
            .filter(|(_, other_order)| other_order == order)
            .map(|(other, _)| other)
            .chain(&probes);
        for other in others {
            let expected = match order {
                Order::Asc => value.cmp(other),
                Order::Desc => value.cmp(other).reverse(),
            };
            if mine.cmp(&element(other)) != expected {
                return Err(
                    "two values' keys compare differently from the values themselves".to_owned(),
                );
            }
        }
    }
    Ok(())
}

/// The type of `slz::decompress`.
type Decompress = fn(&[u8], Limits) -> Result<Vec<u8>, SlzError>;

/// SLZ: what decompresses must survive tight limits as
/// [`check_slz_limits`] says, and compress to a stream that decompresses
/// back to it. Many streams decompress to the same bytes, so that stream
/// needn't be the input. The input itself, as bytes to compress, must
/// round-trip too, which tries the encoder on every input.
fn slz_target(input: &[u8]) -> Result<(), String> {
    let decompressed = slz::decompress(input, Limits::default());
    check_slz_limits(slz::decompress, input, decompressed.as_ref())?;
    if let Ok(output) = &decompressed {
        check_compresses(output, slz::compress, slz::decompress)?;
    }
    check_compresses(input, slz::compress, slz::decompress)
}

/// Whether `kind` is a limit error, the only error tight limits may add.
fn is_slz_limit(kind: &SlzErrorKind) -> bool {
    matches!(kind, SlzErrorKind::TooLarge { .. })
}

/// [`check_limits`] for SLZ: an input that `decompress` accepts under
/// [`tight_limits`] must give the same bytes under the defaults, whose
/// result is `default`, and one it accepts under the defaults may fail
/// under tight limits only with a limit error.
fn check_slz_limits(
    decompress: Decompress,
    input: &[u8],
    default: Result<&Vec<u8>, &SlzError>,
) -> Result<(), String> {
    match (decompress(input, tight_limits()), default) {
        (Ok(tight), Ok(output)) if tight == *output => Ok(()),
        (Ok(_), Ok(_)) => Err("tight limits change the bytes decompressed".to_owned()),
        (Ok(_), Err(err)) => Err(format!(
            "tight limits accept an input the defaults reject: {err}"
        )),
        (Err(err), Ok(_)) if !is_slz_limit(err.kind()) => Err(format!(
            "tight limits reject an input the defaults accept, with an error that is not a limit: {err}"
        )),
        (Err(_), _) => Ok(()),
    }
}

/// The most bytes `slz::compress` writes for `n` bytes, as its
/// documentation promises.
fn slz_bound(n: usize) -> usize {
    n.saturating_add(n / 128).saturating_add(12)
}

/// Checks that `compress` turns `data` into a stream no longer than
/// [`slz_bound`] allows, which `decompress` turns back into `data` under a
/// limit of exactly its length.
fn check_compresses(
    data: &[u8],
    compress: fn(&[u8]) -> Vec<u8>,
    decompress: Decompress,
) -> Result<(), String> {
    let stream = compress(data);
    if stream.len() > slz_bound(data.len()) {
        return Err(format!(
            "{} bytes compress to {}, over the bound of {}",
            data.len(),
            stream.len(),
            slz_bound(data.len())
        ));
    }
    let mut limits = Limits::default();
    limits.max_decompressed_bytes = data.len();
    match decompress(&stream, limits) {
        Ok(back) if back == data => Ok(()),
        Ok(_) => Err("the compressed stream decompresses to other bytes".to_owned()),
        Err(err) => Err(format!("the compressed stream doesn't decompress: {err}")),
    }
}

/// What reading a framed file at one position gives: the records before
/// the reader stopped, the error it stopped at, if any, and its offset
/// then.
#[derive(Debug)]
struct Outcome<'a> {
    records: Vec<Cow<'a, [u8]>>,
    error: Option<FramingError>,
    offset: u64,
}

/// Reads every record of the framed file `input` at `position`.
fn read_framed(input: &[u8], position: FilePosition) -> Outcome<'_> {
    let mut reader = framing::Reader::new(input, position);
    let mut records = Vec::new();
    let mut error = None;
    for item in reader.by_ref() {
        match item {
            Ok(record) => records.push(record),
            Err(err) => error = Some(err),
        }
    }
    Outcome {
        records,
        error,
        offset: reader.offset(),
    }
}

/// The type of a function that frames records into a file from its start.
type Frame = fn(&[&[u8]]) -> Result<Vec<u8>, RecordTooLarge>;

/// `records` framed by one `framing::Writer`.
fn frame_records(records: &[&[u8]]) -> Result<Vec<u8>, RecordTooLarge> {
    let mut writer = framing::Writer::new();
    let mut file = Vec::new();
    for record in records {
        writer.append(record, &mut file)?;
    }
    Ok(file)
}

/// Record framing: the input is a framed file. Read as the last file and
/// as an earlier one, it must give the same records and stop at the same
/// damage, as [`check_positions`] says. The records read must frame to the
/// file's bytes up to where the reader stopped, which is the whole file
/// when it read to the end. And the input itself, as one record and as
/// two, must frame and read back, which tries the writer on every input.
fn framing_target(input: &[u8]) -> Result<(), String> {
    let last = read_framed(input, FilePosition::Last);
    let earlier = read_framed(input, FilePosition::Earlier);
    check_positions(&last, &earlier, input.len())?;
    check_reframes(&last, input, frame_records)?;
    check_frames(input, frame_records)
}

/// Whether `offset` is in the last block of a file of `len` bytes, the
/// block that holds its last byte, or at its end.
fn in_last_block(offset: u64, len: usize) -> bool {
    let block = u64::try_from(BLOCK_BYTES).unwrap_or(u64::MAX);
    let last = u64::try_from(len.saturating_sub(1)).unwrap_or(u64::MAX);
    offset >= last - last % block
}

/// Checks that the same file read as the `last` and as an `earlier` file
/// gives the same records and the same offset, and stops at the same
/// damage: corruption in the earlier file, and in the last file the same
/// corruption or a torn tail, which must be in its last block. The file
/// is `len` bytes long.
fn check_positions(last: &Outcome<'_>, earlier: &Outcome<'_>, len: usize) -> Result<(), String> {
    if last.records != earlier.records || last.offset != earlier.offset {
        return Err("the last file and an earlier one read different records".to_owned());
    }
    match (&last.error, &earlier.error) {
        (None, None) => Ok(()),
        (Some(at_last), Some(at_earlier)) => {
            let corruption = FramingErrorKind::Corruption(at_last.kind().damage().clone());
            if at_earlier.offset() != at_last.offset() || *at_earlier.kind() != corruption {
                return Err(format!(
                    "the last file stops with \"{at_last}\", but an earlier one with \"{at_earlier}\""
                ));
            }
            let torn = matches!(at_last.kind(), FramingErrorKind::TornTail(_));
            if torn && !in_last_block(at_last.offset(), len) {
                return Err(format!("a torn tail before the last block: {at_last}"));
            }
            Ok(())
        }
        (Some(_), None) | (None, Some(_)) => {
            Err("only one of the last file and an earlier one stops at damage".to_owned())
        }
    }
}

/// Checks that the records of `outcome`, framed again by `frame`, are the
/// bytes of `input` up to the reader's offset.
fn check_reframes(outcome: &Outcome<'_>, input: &[u8], frame: Frame) -> Result<(), String> {
    let records: Vec<&[u8]> = outcome.records.iter().map(AsRef::as_ref).collect();
    let framed = frame(&records).map_err(|err| format!("the records read don't frame: {err}"))?;
    let prefix = usize::try_from(outcome.offset)
        .ok()
        .and_then(|end| input.get(..end));
    match prefix {
        Some(prefix) if prefix == framed.as_slice() => Ok(()),
        Some(_) => Err("the records read frame to other bytes than the file holds".to_owned()),
        None => Err(format!(
            "the reader's offset {} is past the file's end",
            outcome.offset
        )),
    }
}

/// Checks that `data`, as one record and as its two halves, frames with
/// `frame` into a file that reads back as those records, to its end.
fn check_frames(data: &[u8], frame: Frame) -> Result<(), String> {
    let (front, back) = data.split_at(data.len() / 2);
    for records in [vec![data], vec![front, back]] {
        let file = frame(&records).map_err(|err| format!("the input doesn't frame: {err}"))?;
        let outcome = read_framed(&file, FilePosition::Last);
        if let Some(err) = outcome.error {
            return Err(format!("framed records don't read back: {err}"));
        }
        let same = outcome.records.len() == records.len()
            && outcome
                .records
                .iter()
                .zip(&records)
                .all(|(read, record)| read.as_ref() == *record);
        if !same {
            return Err("framed records read back as other records".to_owned());
        }
        if usize::try_from(outcome.offset).ok() != Some(file.len()) {
            return Err(format!(
                "the reader ends at {} in a file of {} bytes",
                outcome.offset,
                file.len()
            ));
        }
    }
    Ok(())
}

/// The database a `wal_segment` input is read as when its first record
/// isn't a header that names one.
const FUZZ_DATABASE: Id = Id::from_u128(0x5EA5);

/// The path a `wal_segment` input is read from, for its errors.
const SEGMENT_PATH: &str = "fuzz.wal";

/// What replaying a `wal_segment` input gives: how it ended, the batches it
/// applied, and its last sequence number then.
#[derive(Debug)]
struct Replay {
    result: Result<Option<TornTail>, StorageError>,
    batches: Vec<(Sequence, WriteBatch)>,
    last: Sequence,
}

/// WAL segments: the input is a segment file, read as the segment its
/// header says it is, after the sequence number right before its first
/// batch, as [`segment_expectations`] works out, so a valid segment gets
/// past those checks to its batches. Read as the newest segment and as an
/// earlier one, it must replay the same batches and stop at the same
/// problem, as [`check_segment_positions`] says. Tight limits may only stop
/// it sooner with a limit error, and the header and batches it replays must
/// frame to the file's bytes up to where it stopped.
fn wal_segment_target(input: &[u8]) -> Result<(), String> {
    let (header, after) = segment_expectations(input);
    let read = |limits, position| replay_segment(input, header, after, limits, position);
    let last = read(Limits::default(), FilePosition::Last);
    let earlier = read(Limits::default(), FilePosition::Earlier);
    check_segment_positions(&last, &earlier, input.len())?;
    check_segment_limits(&last, &read(tight_limits(), FilePosition::Last))?;
    check_segment_reframes(&last, header, input)
}

/// The header a `wal_segment` input is read as, from its first record when
/// that is a header, and the sequence number replay starts after: one
/// before the first sequence number its second record gives, when that is
/// in range.
fn segment_expectations(input: &[u8]) -> (SegmentHeader, Sequence) {
    let mut records = framing::Reader::new(input, FilePosition::Last);
    let header = records
        .next()
        .and_then(Result::ok)
        .and_then(|record| SegmentHeader::decode(&record).ok())
        .unwrap_or(SegmentHeader {
            database: FUZZ_DATABASE,
            number: 1,
        });
    let after = records
        .next()
        .and_then(Result::ok)
        .and_then(|record| {
            record
                .get(..8)
                .and_then(|first| <[u8; 8]>::try_from(first).ok())
        })
        .map(u64::from_le_bytes)
        .and_then(|first| first.checked_sub(1))
        .and_then(Sequence::new)
        .unwrap_or(Sequence::ZERO);
    (header, after)
}

/// Replays `input` as segment `header` at `position`, after `after`, under
/// `limits`.
fn replay_segment(
    input: &[u8],
    header: SegmentHeader,
    after: Sequence,
    limits: Limits,
    position: FilePosition,
) -> Replay {
    let mut replayer = Replayer::new(header.database, after, limits);
    let mut batches = Vec::new();
    let result = replayer.read_segment(
        Path::new(SEGMENT_PATH),
        header.number,
        input,
        position,
        |first, batch| {
            batches.push((first, batch));
            Ok(())
        },
    );
    Replay {
        result,
        batches,
        last: replayer.last_sequence(),
    }
}

/// How a replay ended, for a finding's message.
fn describe(result: &Result<Option<TornTail>, StorageError>) -> String {
    match result {
        Ok(None) => "its end".to_owned(),
        Ok(Some(torn)) => format!(
            "a torn tail of {} bytes at offset {}",
            torn.bytes, torn.offset
        ),
        Err(err) => format!("\"{err}\""),
    }
}

/// Checks that one segment of `len` bytes replayed as the newest, `last`,
/// and as an earlier one, `earlier`, applies the same batches and stops at
/// the same problem: the same error, or in the newest a torn tail that runs
/// to the end of the file where the earlier one finds corruption in the
/// framing at or after the torn tail's offset, or no header in an empty
/// file.
fn check_segment_positions(last: &Replay, earlier: &Replay, len: usize) -> Result<(), String> {
    if last.batches != earlier.batches || last.last != earlier.last {
        return Err("the newest segment and an earlier one replay different batches".to_owned());
    }
    let len = u64::try_from(len).unwrap_or(u64::MAX);
    let agree = match (&last.result, &earlier.result) {
        (Ok(None), Ok(None)) => true,
        (Ok(Some(torn)), Err(StorageError::Corruption { offset, detail, .. })) => {
            let to_the_end = torn.offset.checked_add(torn.bytes) == Some(len);
            to_the_end
                && match detail {
                    CorruptionDetail::Framing(_) => (torn.offset..=len).contains(offset),
                    CorruptionDetail::MissingHeader => len == 0,
                    _ => false,
                }
        }
        (Err(at_last), Err(at_earlier)) => at_last.to_string() == at_earlier.to_string(),
        _ => false,
    };
    if agree {
        Ok(())
    } else {
        Err(format!(
            "the newest segment ends with {}, but an earlier one with {}",
            describe(&last.result),
            describe(&earlier.result)
        ))
    }
}

/// Checks that tight limits, under which the same segment replayed as
/// `tight`, only ever stop the replay sooner, with a limit error: otherwise
/// it must replay exactly as under the defaults, as `default`.
fn check_segment_limits(default: &Replay, tight: &Replay) -> Result<(), String> {
    match &tight.result {
        Err(StorageError::Limit { .. }) if default.batches.starts_with(&tight.batches) => Ok(()),
        Err(StorageError::Limit { .. }) => {
            Err("tight limits replay batches the defaults don't".to_owned())
        }
        result
            if tight.batches == default.batches
                && describe(result) == describe(&default.result) =>
        {
            Ok(())
        }
        result => Err(format!(
            "tight limits change the replay: it ends with {}, not {}",
            describe(result),
            describe(&default.result)
        )),
    }
}

/// Checks that `header` and the batches `replay` applied, framed again, are
/// the bytes of `input` up to where the replay stopped: its end, a torn
/// tail, or a batch record that doesn't decode, doesn't follow on, or is
/// over a limit. Damage to the framing or the header is left to the
/// `framing` target and the replay's own checks.
fn check_segment_reframes(
    replay: &Replay,
    header: SegmentHeader,
    input: &[u8],
) -> Result<(), String> {
    let end = match &replay.result {
        Ok(None) => u64::try_from(input.len()).unwrap_or(u64::MAX),
        Ok(Some(torn)) => torn.offset,
        Err(StorageError::Corruption {
            offset,
            detail: CorruptionDetail::Batch(_) | CorruptionDetail::SequenceGap { .. },
            ..
        }) => *offset,
        Err(StorageError::Limit {
            location: Some(location),
            ..
        }) => location.offset,
        Err(_) => return Ok(()),
    };
    let mut records = Vec::new();
    if end > 0 {
        records.push(header.encode().to_vec());
    }
    for (first, batch) in &replay.batches {
        let record = batch
            .encode(*first)
            .map_err(|err| format!("a replayed batch doesn't encode: {err}"))?;
        records.push(record);
    }
    let records: Vec<&[u8]> = records.iter().map(Vec::as_slice).collect();
    let framed = frame_records(&records)
        .map_err(|err| format!("the records replayed don't frame: {err}"))?;
    match usize::try_from(end).ok().and_then(|end| input.get(..end)) {
        Some(prefix) if prefix == framed.as_slice() => Ok(()),
        Some(_) => Err(
            "the header and batches replayed frame to other bytes than the segment holds"
                .to_owned(),
        ),
        None => Err(format!(
            "replay stopped at offset {end}, past the segment's end"
        )),
    }
}

/// The type of `WriteBatch::decode`.
type DecodeBatch = fn(&[u8], &Limits) -> Result<(Sequence, WriteBatch), BatchError>;

/// WAL batches: the input is one batch record. What decodes must survive
/// tight limits as [`check_batch_limits`] says, and encode and rebuild as
/// [`check_batch_reencodes`] says. And a batch built from the input's two
/// halves must encode and decode back, which tries the writer on every
/// input.
fn wal_batch_target(input: &[u8]) -> Result<(), String> {
    let decoded = WriteBatch::decode(input, &Limits::default());
    check_batch_limits(WriteBatch::decode, input, decoded.as_ref())?;
    if let Ok((first, batch)) = &decoded {
        check_batch_reencodes(*first, batch, input)?;
    }
    check_batch_builds(WriteBatch::decode, input)
}

/// Checks that tight limits only ever turn a batch into a limit error: a
/// record that `decode` accepts under [`tight_limits`] must give the same
/// batch under the defaults, whose result is `default`, and a record may
/// fail under tight limits only with the defaults' error or a limit error.
fn check_batch_limits(
    decode: DecodeBatch,
    input: &[u8],
    default: Result<&(Sequence, WriteBatch), &BatchError>,
) -> Result<(), String> {
    match (decode(input, &tight_limits()), default) {
        (Ok(tight), Ok(read)) if tight == *read => Ok(()),
        (Ok(_), Ok(_)) => Err("tight limits change the batch decoded".to_owned()),
        (Ok(_), Err(err)) => Err(format!(
            "tight limits accept a batch the defaults reject: {err}"
        )),
        (Err(err), Ok(_)) if !err.is_limit() => Err(format!(
            "tight limits reject a batch the defaults accept, with an error that is not a limit: {err}"
        )),
        (Err(err), Err(default)) if !err.is_limit() && err != *default => Err(format!(
            "tight limits reject a batch with another error that is not a limit: {err}, not {default}"
        )),
        (Err(_), _) => Ok(()),
    }
}

/// Checks that `batch`, which decoded from `input` with `first`, encodes
/// back to `input` exactly, and that its operations, read back, rebuild an
/// equal batch.
fn check_batch_reencodes(first: Sequence, batch: &WriteBatch, input: &[u8]) -> Result<(), String> {
    let encoded = batch
        .encode(first)
        .map_err(|err| format!("a decoded batch doesn't encode: {err}"))?;
    if encoded != input || batch.encoded_len() != input.len() {
        return Err("the batch doesn't encode back to its record".to_owned());
    }
    let mut rebuilt = WriteBatch::new(MAX_BATCH_BYTES, &Limits::default());
    for op in batch {
        rebuilt
            .push(op)
            .map_err(|err| format!("an operation read doesn't fit a new batch: {err}"))?;
    }
    if rebuilt != *batch || batch.iter().count() != batch.len() {
        return Err("the operations read rebuild another batch".to_owned());
    }
    Ok(())
}

/// Checks that a batch built from `input`'s two halves, a put of the front
/// to the back, a delete of the front, and a put of the back to nothing,
/// numbered from a first sequence number taken from the input, encodes and
/// decodes back with `decode` as the same batch.
fn check_batch_builds(decode: DecodeBatch, input: &[u8]) -> Result<(), String> {
    let (front, back) = input.split_at(input.len() / 2);
    let mut limits = Limits::default();
    limits.max_key_bytes = limits.max_key_bytes.max(input.len());
    limits.max_document_bytes = limits.max_document_bytes.max(input.len());
    let ops = [
        Op::Put {
            key: front,
            value: back,
        },
        Op::Delete { key: front },
        Op::Put {
            key: back,
            value: b"",
        },
    ];
    let mut batch = WriteBatch::new(MAX_BATCH_BYTES, &limits);
    for op in ops {
        batch
            .push(op)
            .map_err(|err| format!("the input's halves don't make a batch: {err}"))?;
    }
    // The first 8 bytes, as a number from 1 to the largest first sequence
    // number of a batch of 3, so every input tries another one.
    let raw = input
        .iter()
        .take(8)
        .fold(0_u64, |n, &byte| (n << 8) | u64::from(byte));
    let firsts = Sequence::MAX.get() - 2;
    let first = Sequence::new(raw % firsts + 1).ok_or("a first sequence number out of range")?;
    let record = batch
        .encode(first)
        .map_err(|err| format!("a built batch doesn't encode: {err}"))?;
    match decode(&record, &limits) {
        Ok((read_first, read)) if read_first == first && read == batch && read.iter().eq(ops) => {
            Ok(())
        }
        Ok(_) => Err("a built batch decodes as another batch".to_owned()),
        Err(err) => Err(format!("a built batch doesn't decode: {err}")),
    }
}

/// SST blocks: the input is a block's contents, after decompression,
/// read as a data, an index, and a metaindex block. Under tight limits a
/// block may only gain a limit error, as [`check_block_limits`] says. A
/// block that decodes must walk the same entries forward and backward, in
/// its order, find each by seeking, and rebuild to the input exactly, as
/// [`check_block_walks`] says.
fn sst_block_target(input: &[u8]) -> Result<(), String> {
    for kind in [BlockKind::Data, BlockKind::Index, BlockKind::Metaindex] {
        let decoded = Block::decode(input.to_vec(), kind, &Limits::default());
        check_block_limits(kind, input, decoded.as_ref())?;
        if let Ok(block) = decoded {
            check_block_walks(Arc::new(block), input)?;
        }
    }
    Ok(())
}

/// Checks that tight limits only ever turn a block of `kind` into a limit
/// error: a block that decodes under [`tight_limits`] must decode under
/// the defaults, whose result is `default`, with as many entries, and one
/// that fails under tight limits must fail with a limit error or the
/// defaults' error.
fn check_block_limits(
    kind: BlockKind,
    input: &[u8],
    default: Result<&Block, &SstError>,
) -> Result<(), String> {
    match (
        Block::decode(input.to_vec(), kind, &tight_limits()),
        default,
    ) {
        (Ok(tight), Ok(block)) if tight.len() == block.len() => Ok(()),
        (Ok(_), Ok(_)) => Err(format!("{kind:?}: tight limits change the entries decoded")),
        (Ok(_), Err(err)) => Err(format!(
            "{kind:?}: tight limits accept a block the defaults reject: {err}"
        )),
        (Err(err), Ok(_)) if !err.is_limit() => Err(format!(
            "{kind:?}: tight limits reject a block the defaults accept, with an error that is not a limit: {err}"
        )),
        (Err(err), Err(default)) if !err.is_limit() && err != *default => Err(format!(
            "{kind:?}: tight limits reject a block with another error that is not a limit: {err}, not {default}"
        )),
        (Err(_), _) => Ok(()),
    }
}

/// A block entry's key and value, as a cursor reads them.
type BlockEntry = (Vec<u8>, Vec<u8>);

/// The keys and values a cursor reads from its position on, moving it
/// with `step`: [`BlockCursor::advance`] or [`BlockCursor::retreat`].
fn walk(
    cursor: &mut BlockCursor,
    step: fn(&mut BlockCursor) -> Result<(), SstError>,
) -> Result<Vec<BlockEntry>, String> {
    let mut entries = Vec::new();
    while cursor.is_valid() {
        entries.push((cursor.key().to_vec(), cursor.value().to_vec()));
        step(cursor).map_err(|err| format!("a cursor fails in a decoded block: {err}"))?;
    }
    Ok(entries)
}

/// Checks a decoded `block` of the bytes `input`: a cursor walks its
/// entries forward, as many as it has, each key after the one before in
/// the block's order, and a tombstone's value empty in a data block; walks
/// the same entries backward; seeks to each key and finds it; and the
/// entries, added to a [`BlockBuilder`], give `input` again.
fn check_block_walks(block: Arc<Block>, input: &[u8]) -> Result<(), String> {
    let kind = block.kind();
    let cursor_error =
        |err: SstError| format!("{kind:?}: a cursor fails in a decoded block: {err}");
    let mut cursor = BlockCursor::new(Arc::clone(&block));
    cursor.seek_to_first().map_err(cursor_error)?;
    let forward = walk(&mut cursor, BlockCursor::advance)?;
    if forward.len() != block.len() {
        return Err(format!(
            "{kind:?}: a cursor walks {} entries of {}",
            forward.len(),
            block.len()
        ));
    }
    for pair in forward.windows(2) {
        let [(a, _), (b, _)] = pair else { continue };
        let ordered = match kind {
            BlockKind::Metaindex => a < b,
            BlockKind::Data | BlockKind::Index => {
                match (InternalKey::decode(a), InternalKey::decode(b)) {
                    (Some(a), Some(b)) => a < b,
                    _ => false,
                }
            }
        };
        if !ordered {
            return Err(format!("{kind:?}: the keys walked aren't in order"));
        }
    }
    if kind == BlockKind::Data {
        let tombstone_value = forward.iter().any(|(key, value)| {
            InternalKey::decode(key).is_some_and(|key| key.kind() == ValueKind::Delete)
                && !value.is_empty()
        });
        if tombstone_value {
            return Err("a decoded data block holds a tombstone with a value".to_owned());
        }
    }
    cursor.seek_to_last().map_err(cursor_error)?;
    let mut backward = walk(&mut cursor, BlockCursor::retreat)?;
    backward.reverse();
    if backward != forward {
        return Err(format!("{kind:?}: walking backward reads other entries"));
    }
    for (key, value) in &forward {
        cursor.seek(key).map_err(cursor_error)?;
        if !cursor.is_valid()
            || cursor.key() != key.as_slice()
            || cursor.value() != value.as_slice()
        {
            return Err(format!("{kind:?}: seeking a key doesn't find its entry"));
        }
    }
    let mut builder = BlockBuilder::new();
    for (key, value) in &forward {
        builder.add(key, value);
    }
    if builder.finish() != input {
        return Err(format!("{kind:?}: the entries rebuild to other bytes"));
    }
    Ok(())
}

/// SST footers: the input is read as a footer, and its first bytes as a
/// block handle. A footer that decodes must encode back to the input, and
/// a handle to the bytes it was read from: each has one encoding.
fn sst_footer_target(input: &[u8]) -> Result<(), String> {
    if let Ok(footer) = Footer::decode(input)
        && footer.encode().as_slice() != input
    {
        return Err("a decoded footer encodes to other bytes".to_owned());
    }
    let mut r = ByteReader::new(input);
    if let Ok(handle) = BlockHandle::decode(&mut r)
        && input.get(..r.position()) != Some(handle.encode().as_slice())
    {
        return Err("a decoded block handle encodes to other bytes".to_owned());
    }
    Ok(())
}

/// The path an `sst_file` input is opened at.
const TABLE_PATH: &str = "000001.sst";

/// An SST file opened, and every entry it holds, read forward.
type ReadTable = (Table, Vec<TableEntry>);

/// Opens `input` as an SST file under `limits`, and reads every entry.
fn read_table(input: &[u8], limits: &Limits) -> Result<ReadTable, StorageError> {
    let vfs = MemVfs::new();
    let path = Path::new(TABLE_PATH);
    let mut file = vfs.create_new(path).map_err(StorageError::Io)?;
    file.append(input).map_err(StorageError::Io)?;
    let table = Table::open(&vfs, path, limits)?;
    let entries = table.iter().collect::<Result<Vec<_>, _>>()?;
    Ok((table, entries))
}

/// SST files: the input is a whole file. Under tight limits it may only
/// gain a limit error, as [`check_table_limits`] says. A file that opens
/// and reads must read as [`check_table`] says, and its entries, written
/// again by the writer, must read back the same.
fn sst_file_target(input: &[u8]) -> Result<(), String> {
    let default = read_table(input, &Limits::default());
    check_table_limits(&default, &read_table(input, &tight_limits()))?;
    match default {
        Ok((table, entries)) => {
            check_table(&table, &entries)?;
            check_table_rewrites(&entries)
        }
        Err(_) => Ok(()),
    }
}

/// Checks that tight limits only ever turn a read into a limit error:
/// otherwise the file must read as under the defaults, as `default`, to
/// the same entries or the same error.
fn check_table_limits(
    default: &Result<ReadTable, StorageError>,
    tight: &Result<ReadTable, StorageError>,
) -> Result<(), String> {
    match (tight, default) {
        (Err(StorageError::Limit { .. }), _) => Ok(()),
        (Ok((_, tight)), Ok((_, read))) if tight == read => Ok(()),
        (Ok(_), Ok(_)) => Err("tight limits change the entries read".to_owned()),
        (Ok(_), Err(err)) => Err(format!(
            "tight limits read a file the defaults reject: {err}"
        )),
        (Err(err), Ok(_)) => Err(format!(
            "tight limits reject a file the defaults read, with an error that is not a limit: {err}"
        )),
        (Err(err), Err(default)) if err.to_string() != default.to_string() => Err(format!(
            "tight limits reject a file with another error that is not a limit: {err}, not {default}"
        )),
        (Err(_), Err(_)) => Ok(()),
    }
}

/// The entry `get(user_key, at)` must find among `entries`: the first at
/// or after the newest version of `user_key` at `at`, if it is of
/// `user_key`.
fn expected_get<'a>(
    entries: &'a [TableEntry],
    user_key: &[u8],
    at: Sequence,
) -> Option<&'a TableEntry> {
    let target = InternalKey::new(user_key, at, ValueKind::Put);
    let index = entries.partition_point(|entry| entry.key() < &target);
    entries
        .get(index)
        .filter(|entry| entry.user_key() == user_key)
}

/// The entries among `entries` whose user keys are within `bounds`.
fn expected_range<'a>(
    entries: &'a [TableEntry],
    bounds: (Bound<&[u8]>, Bound<&[u8]>),
) -> Vec<&'a TableEntry> {
    entries
        .iter()
        .filter(|entry| std::ops::RangeBounds::contains(&bounds, entry.user_key()))
        .collect()
}

/// Checks a `table` whose `entries` read forward without an error: there
/// is one or more, each key after the one before; the last is the largest
/// key the properties give; reading backward gives the same entries;
/// `get` finds what [`expected_get`] does for each entry's key and
/// sequence number, unless the filter rules the key out; and two ranges
/// read, from each end, what [`expected_range`] gives.
fn check_table(table: &Table, entries: &[TableEntry]) -> Result<(), String> {
    let Some(last) = entries.last() else {
        return Err("a file that opens holds no entries".to_owned());
    };
    if entries.windows(2).any(|pair| match pair {
        [a, b] => a.key() >= b.key(),
        _ => false,
    }) {
        return Err("the entries read aren't in order".to_owned());
    }
    if last.key() != &table.properties().largest {
        return Err("the last entry isn't the largest key the properties give".to_owned());
    }
    let mut backward = table
        .iter()
        .rev()
        .collect::<Result<Vec<_>, _>>()
        .map_err(|err| format!("reading backward fails where reading forward doesn't: {err}"))?;
    backward.reverse();
    if backward != entries {
        return Err("reading backward gives other entries".to_owned());
    }
    for entry in entries.iter().take(MAX_CHECKED_GETS) {
        let user_key = entry.user_key();
        let found = table
            .get(user_key, entry.sequence())
            .map_err(|err| format!("get fails where reading every entry doesn't: {err}"))?;
        let expected = if table.may_contain(user_key) {
            expected_get(entries, user_key, entry.sequence())
        } else {
            None
        };
        if found.as_ref() != expected {
            return Err("get finds another entry than the entries read".to_owned());
        }
    }
    let first = entries.first().map_or(&[][..], TableEntry::user_key);
    let middle = entries
        .get(entries.len() / 2)
        .map_or(&[][..], TableEntry::user_key);
    let ranges = [
        (Bound::Excluded(first), Bound::Included(last.user_key())),
        (Bound::Included(first), Bound::Excluded(middle)),
    ];
    for bounds in ranges {
        let expected = expected_range(entries, bounds);
        let forward = table
            .range(bounds)
            .collect::<Result<Vec<_>, _>>()
            .map_err(|err| format!("a range fails where reading every entry doesn't: {err}"))?;
        let mut backward = table
            .range(bounds)
            .rev()
            .collect::<Result<Vec<_>, _>>()
            .map_err(|err| format!("a range fails where reading every entry doesn't: {err}"))?;
        backward.reverse();
        if !forward.iter().eq(expected.iter().copied()) || backward != forward {
            return Err("a range reads other entries than the entries read".to_owned());
        }
    }
    Ok(())
}

/// The most entries of a file whose `get` the `sst_file` target checks.
const MAX_CHECKED_GETS: usize = 256;

/// Checks that `entries`, written to a new file by [`TableWriter`] with
/// the default options and limits, read back the same.
fn check_table_rewrites(entries: &[TableEntry]) -> Result<(), String> {
    let vfs = MemVfs::new();
    let dir = Path::new("rewrite");
    let limits = Limits::default();
    let mut writer = TableWriter::create(&vfs, dir, 1, TableOptions::default(), &limits)
        .map_err(|err| format!("the writer doesn't start: {err}"))?;
    for entry in entries {
        writer
            .add(entry.user_key(), entry.sequence(), entry.value())
            .map_err(|err| format!("the writer refuses an entry read: {err}"))?;
    }
    let info = writer
        .finish()
        .map_err(|err| format!("the writer doesn't finish: {err}"))?;
    let table = Table::open(&vfs, &info.path, &limits)
        .map_err(|err| format!("a rewritten file doesn't open: {err}"))?;
    let read = table
        .iter()
        .collect::<Result<Vec<_>, _>>()
        .map_err(|err| format!("a rewritten file doesn't read: {err}"))?;
    if read != entries {
        return Err("a rewritten file reads other entries".to_owned());
    }
    Ok(())
}

/// The path a `manifest` input is read from, for its errors.
const MANIFEST_PATH: &str = "MANIFEST-000002";

/// The database a `manifest` input is read as: the one its first record
/// names, when that is a header, so a valid manifest gets past that check
/// to its edits.
fn manifest_database(input: &[u8]) -> Id {
    framing::Reader::new(input, FilePosition::Last)
        .next()
        .and_then(Result::ok)
        .and_then(|record| ManifestHeader::decode(&record).ok())
        .map_or(FUZZ_DATABASE, |header| header.database)
}

/// Replays `input` as a manifest of `database` under `limits`.
fn replay_manifest(
    input: &[u8],
    database: Id,
    limits: &Limits,
) -> Result<ManifestReplay, StorageError> {
    replay(Path::new(MANIFEST_PATH), input, database, limits)
}

/// Manifests: the input is a whole manifest, replayed as the database its
/// header names. Tight limits may only turn the replay into a limit error,
/// as [`check_manifest_limits`] says. A manifest that replays must frame
/// again as [`check_manifest_reframes`] says, and the version set it
/// builds must survive a new manifest, as [`check_manifest_snapshot`]
/// says.
fn manifest_target(input: &[u8]) -> Result<(), String> {
    let database = manifest_database(input);
    let default = replay_manifest(input, database, &Limits::default());
    check_manifest_limits(&default, &replay_manifest(input, database, &tight_limits()))?;
    match default {
        Ok(replayed) => {
            check_manifest_reframes(&replayed, database, input)?;
            check_manifest_snapshot(&replayed.versions, database)
        }
        Err(_) => Ok(()),
    }
}

/// Checks that tight limits only ever turn a replay into a limit error:
/// otherwise the manifest must replay as under the defaults, as `default`,
/// to the same version set or the same error.
fn check_manifest_limits(
    default: &Result<ManifestReplay, StorageError>,
    tight: &Result<ManifestReplay, StorageError>,
) -> Result<(), String> {
    match (tight, default) {
        (Err(StorageError::Limit { .. }), _) => Ok(()),
        (Ok(tight), Ok(read)) if tight == read => Ok(()),
        (Ok(_), Ok(_)) => Err("tight limits change the replay".to_owned()),
        (Ok(_), Err(err)) => Err(format!(
            "tight limits replay a manifest the defaults reject: {err}"
        )),
        (Err(err), Ok(_)) => Err(format!(
            "tight limits reject a manifest the defaults replay, with an error that is not a limit: {err}"
        )),
        (Err(err), Err(default)) if err.to_string() != default.to_string() => Err(format!(
            "tight limits reject a manifest with another error that is not a limit: {err}, not {default}"
        )),
        (Err(_), Err(_)) => Ok(()),
    }
}

/// Checks that the header of `database` and the edits `replayed` applied,
/// each decoded and encoded again, frame to the bytes of `input` up to
/// where the replay stopped: its end, or a torn last edit. Each edit has
/// one encoding, so they must.
fn check_manifest_reframes(
    replayed: &ManifestReplay,
    database: Id,
    input: &[u8],
) -> Result<(), String> {
    let count = usize::try_from(replayed.edits).unwrap_or(usize::MAX);
    let edits = framing::Reader::new(input, FilePosition::Last)
        .skip(1)
        .take(count)
        .map(|record| {
            let record = record.ok()?;
            VersionEdit::decode(&record, &Limits::default()).ok()
        })
        .collect::<Option<Vec<_>>>()
        .filter(|edits| edits.len() == count)
        .ok_or_else(|| "the edits replay applied don't read and decode again".to_owned())?;
    let mut records = vec![ManifestHeader { database }.encode().to_vec()];
    records.extend(edits.iter().map(VersionEdit::encode));
    let records: Vec<&[u8]> = records.iter().map(Vec::as_slice).collect();
    let framed = frame_records(&records)
        .map_err(|err| format!("the records replayed don't frame: {err}"))?;
    let end = replayed.torn.map_or(input.len(), |torn| {
        usize::try_from(torn.offset).unwrap_or(usize::MAX)
    });
    if input.get(..end) == Some(framed.as_slice()) {
        Ok(())
    } else {
        Err("the header and edits replayed frame to other bytes than the manifest holds".to_owned())
    }
}

/// Checks that `versions`, written as the snapshot that starts a new
/// manifest of `database`, replays to the same version set, as it must
/// when the database reopens or the manifest rotates.
fn check_manifest_snapshot(versions: &VersionSet, database: Id) -> Result<(), String> {
    let vfs = MemVfs::new();
    let dir = Path::new("snapshot");
    vfs.create_dir_all(dir)
        .map_err(|err| format!("the snapshot's folder can't be made: {err}"))?;
    let writer = ManifestWriter::create(&vfs, dir, 2, database, versions)
        .map_err(|err| format!("the version set doesn't write as a new manifest: {err}"))?;
    match read_manifest(&vfs, writer.path(), database, &Limits::default()) {
        Ok(replayed) if replayed.versions == *versions && replayed.torn.is_none() => Ok(()),
        Ok(_) => Err("the version set, written as a new manifest, replays to another".to_owned()),
        Err(err) => Err(format!(
            "the version set, written as a new manifest, doesn't replay: {err}"
        )),
    }
}

/// The folder a `current_file` or `identity_file` input is read from.
const SMALL_FILE_DIR: &str = "db";

/// A `MemVfs` whose file `name`, in [`SMALL_FILE_DIR`], holds `input`.
fn small_file(name: &str, input: &[u8]) -> Result<MemVfs, StorageError> {
    let vfs = MemVfs::new();
    let dir = Path::new(SMALL_FILE_DIR);
    vfs.create_dir_all(dir).map_err(StorageError::Io)?;
    let mut file = vfs.create_new(&dir.join(name)).map_err(StorageError::Io)?;
    file.append(input).map_err(StorageError::Io)?;
    Ok(vfs)
}

/// Reads `input` as `CURRENT` in a folder, as the engine does.
fn read_current_file(input: &[u8]) -> Result<u64, StorageError> {
    let vfs = small_file(CURRENT_FILE, input)?;
    read_current(&vfs, Path::new(SMALL_FILE_DIR))
}

/// `CURRENT` files: the input is the file. One that decodes must encode
/// back to the input, since it has one encoding, and name a manifest whose
/// name reads back as the same number. Read from a folder, which reads at
/// most 129 bytes of it, it must give what decoding all of it gives, as
/// [`check_current_reads`] says.
fn current_file_target(input: &[u8]) -> Result<(), String> {
    let decoded = decode_current(input);
    if let Ok(number) = decoded {
        if encode_current(number) != input {
            return Err("a decoded `CURRENT` encodes to other bytes".to_owned());
        }
        if parse_manifest_name(&manifest_name(number)) != Some(number) {
            return Err(format!(
                "the name of manifest {number} doesn't read back as {number}"
            ));
        }
    }
    check_current_reads(decoded, &read_current_file(input))
}

/// Checks that `read`, the manifest number `read_current` gives for a
/// `CURRENT` file, or its error, is what `decode_current` gives for the
/// whole file, `decoded`.
fn check_current_reads(
    decoded: Result<u64, CurrentError>,
    read: &Result<u64, StorageError>,
) -> Result<(), String> {
    let agree = match (read, decoded) {
        (Ok(read), Ok(decoded)) => *read == decoded,
        (
            Err(StorageError::Corruption {
                offset: 0,
                detail: CorruptionDetail::Current(read),
                ..
            }),
            Err(decoded),
        ) => *read == decoded,
        _ => false,
    };
    if agree {
        Ok(())
    } else {
        let decoded = decoded.map_or_else(|err| format!("\"{err}\""), |n| format!("manifest {n}"));
        let read = read
            .as_ref()
            .map_or_else(|err| format!("\"{err}\""), |n| format!("manifest {n}"));
        Err(format!(
            "`CURRENT` read from a folder gives {read}, but decoded whole gives {decoded}"
        ))
    }
}

/// Reads `input` as `IDENTITY` in a folder, as the engine does.
fn read_identity_file(input: &[u8]) -> Result<Id, StorageError> {
    let vfs = small_file(IDENTITY_FILE, input)?;
    read_identity(&vfs, Path::new(SMALL_FILE_DIR))
}

/// `IDENTITY` files: the input is the file. One that decodes must encode
/// back to the input, since it has one encoding. Read from a folder, which
/// reads at most 64 bytes of it, it must give what decoding all of it
/// gives, as [`check_identity_reads`] says.
fn identity_file_target(input: &[u8]) -> Result<(), String> {
    let decoded = decode_identity(input);
    if let Ok(database) = decoded
        && encode_identity(database) != input
    {
        return Err("a decoded `IDENTITY` encodes to other bytes".to_owned());
    }
    check_identity_reads(&decoded, &read_identity_file(input))
}

/// Checks that `read`, the ID `read_identity` gives for an `IDENTITY`
/// file, is what `decode_identity` gives for the whole file, `decoded`, or
/// that both reject it with the same kind of corruption. Only the kind:
/// the read stops at 64 bytes, so a longer file's error may count fewer
/// bytes after the ID.
fn check_identity_reads(
    decoded: &Result<Id, CorruptionDetail>,
    read: &Result<Id, StorageError>,
) -> Result<(), String> {
    let agree = match (read, decoded) {
        (Ok(read), Ok(decoded)) => read == decoded,
        (
            Err(StorageError::Corruption {
                offset: 0, detail, ..
            }),
            Err(decoded),
        ) => std::mem::discriminant(detail) == std::mem::discriminant(decoded),
        _ => false,
    };
    if agree {
        Ok(())
    } else {
        let decoded = decoded
            .as_ref()
            .map_or_else(|err| format!("\"{err}\""), |id| format!("ID {id}"));
        let read = read
            .as_ref()
            .map_or_else(|err| format!("\"{err}\""), |id| format!("ID {id}"));
        Err(format!(
            "`IDENTITY` read from a folder gives {read}, but decoded whole gives {decoded}"
        ))
    }
}

#[cfg(test)]
mod tests {
    use std::path::Path;

    use softshell_codec::framing::Damage;
    use softshell_codec::value::Object;
    use softshell_core::error::CoreError;
    use softshell_storage::error::{Format, InvalidInput, Measure};
    use softshell_storage::manifest::{Field as ManifestField, ManifestError, RecordedFormat};
    use softshell_storage::sst::Part;

    use super::*;

    /// The seeds in `fuzz/corpus/<name>/`, by file name.
    fn seeds(name: &str) -> Vec<(String, Vec<u8>)> {
        let dir = Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("corpus")
            .join(name);
        let mut seeds: Vec<_> = std::fs::read_dir(&dir)
            .unwrap()
            .map(|entry| {
                let entry = entry.unwrap();
                let name = entry.file_name().into_string().unwrap();
                (name, std::fs::read(entry.path()).unwrap())
            })
            .collect();
        seeds.sort();
        seeds
    }

    fn syntax_error() -> JsonError {
        json::parse("@", Limits::default()).unwrap_err()
    }

    fn accepts_null(_: &str, _: Limits) -> Result<Value, JsonError> {
        Ok(Value::Null)
    }

    fn rejects_syntax(_: &str, _: Limits) -> Result<Value, JsonError> {
        Err(syntax_error())
    }

    #[test]
    fn find_knows_every_target_by_name() {
        let names: Vec<_> = TARGETS.iter().map(|target| target.name).collect();
        assert_eq!(
            names,
            [
                "json",
                "jsonc",
                "sdoc",
                "keycode",
                "slz",
                "framing",
                "wal_segment",
                "wal_batch",
                "sst_block",
                "sst_footer",
                "sst_file",
                "manifest",
                "current_file",
                "identity_file"
            ]
        );
        for target in TARGETS {
            assert_eq!(find(target.name).map(|found| found.name), Some(target.name));
        }
        assert!(find("JSON").is_none());
        assert!(find("").is_none());
    }

    #[test]
    fn every_seed_passes_its_target() {
        for target in TARGETS {
            let seeds = seeds(target.name);
            assert!(seeds.len() >= 10, "{}: {} seeds", target.name, seeds.len());
            for (name, bytes) in seeds {
                assert_eq!((target.run)(&bytes), Ok(()), "{}/{name}", target.name);
            }
        }
    }

    #[test]
    fn rejected_input_is_not_a_finding() {
        let inputs: [&[u8]; 6] = [b"", b"{", b"[1,,]", b"\xFF\xFE", b"01", b"/* never closed"];
        for target in TARGETS {
            for input in inputs {
                assert_eq!((target.run)(input), Ok(()), "{}: {input:?}", target.name);
            }
        }
    }

    #[test]
    fn invalid_utf8_reaches_the_parser_as_replacement_characters() {
        assert_eq!(as_text(b"\"a\xFFb\""), "\"a\u{FFFD}b\"");
        assert_eq!(as_text(b"[1]"), "[1]");
    }

    #[test]
    fn tight_limits_add_only_limit_errors() {
        let value = json::parse("[[[[[1]]]]]", Limits::default()).unwrap();
        assert_eq!(check_limits(json::parse, "[[[[[1]]]]]", Ok(&value)), Ok(()));
        assert_eq!(
            check_limits(
                json::parse,
                "[[[[1]]]]",
                Ok(&json::parse("[[[[1]]]]", Limits::default()).unwrap())
            ),
            Ok(())
        );
        assert_eq!(
            check_limits(rejects_syntax, "", Err(&syntax_error())),
            Ok(())
        );
        assert_eq!(check_limits(accepts_null, "", Ok(&Value::Null)), Ok(()));
    }

    #[test]
    fn tight_limits_that_change_an_answer_are_reported() {
        assert_eq!(
            check_limits(accepts_null, "", Ok(&Value::Int(1))),
            Err("tight limits change the value parsed".to_owned())
        );
        assert_eq!(
            check_limits(accepts_null, "", Err(&syntax_error())),
            Err(format!(
                "tight limits accept a text the defaults reject: {}",
                syntax_error()
            ))
        );
        assert_eq!(
            check_limits(rejects_syntax, "", Ok(&Value::Null)),
            Err(format!(
                "tight limits reject a text the defaults accept, with an error that is not a limit: {}",
                syntax_error()
            ))
        );
    }

    #[test]
    fn the_limit_errors_are_the_four_limit_kinds() {
        let mut limits = tight_limits();
        for (text, max_depth) in [
            ("[[[[[1]]]]]", 4),
            ("[1,2,3,4,5,6,7,8,9]", 64),
            ("\"aaaaaaaaaaaaaaaaa\"", 64),
        ] {
            limits.max_depth = max_depth;
            let err = json::parse(text, limits).unwrap_err();
            assert!(is_limit(err.kind()), "{text}: {err}");
        }
        let long = "1".repeat(4097);
        assert!(is_limit(
            json::parse(&long, tight_limits()).unwrap_err().kind()
        ));
        assert!(!is_limit(syntax_error().kind()));
        assert!(!is_limit(
            json::parse("[1,]", Limits::default()).unwrap_err().kind()
        ));
    }

    #[test]
    fn jsonc_must_read_json_as_json_does() {
        let err = syntax_error();
        assert_eq!(
            check_superset(Ok(&Value::Int(1)), Ok(&Value::Int(1))),
            Ok(())
        );
        assert_eq!(check_superset(Err(&err), Ok(&Value::Int(1))), Ok(()));
        assert_eq!(check_superset(Err(&err), Err(&err)), Ok(()));
        assert_eq!(
            check_superset(Ok(&Value::Int(1)), Ok(&Value::Int(2))),
            Err("JSON and JSONC read the text as different values".to_owned())
        );
        assert_eq!(
            check_superset(Ok(&Value::Int(1)), Err(&err)),
            Err(format!("JSONC rejects a text JSON accepts: {err}"))
        );
    }

    #[test]
    fn round_trip_accepts_what_reads_back() {
        let value = json::parse(
            r#"{"a": [1, -0.0, 1e300, "\u00e9"], "id": {"$id": "01ARZ3NDEKTSV4RRFFQ69G5FAV"}, "f": {"$float": "NaN"}}"#,
            Limits::default(),
        )
        .unwrap();
        assert_eq!(
            round_trip(&value, json::parse, json::to_string_compact),
            Ok(())
        );
    }

    #[test]
    fn round_trip_reports_a_text_that_does_not_read_back() {
        // An object whose own key is `$id` has no JSON form: the writer
        // writes it, and the parser reads `$id` as an extended JSON id.
        let mut object = Object::new();
        object.insert("$id", Value::Int(1));
        let text = json::to_string_compact(&Value::Object(object.clone()));
        assert_eq!(text, r#"{"$id":1}"#);
        let err = json::parse(&text, Limits::default()).unwrap_err();
        assert_eq!(
            round_trip(&Value::Object(object), json::parse, json::to_string_compact),
            Err(format!("the writer's text does not read back: {err}"))
        );
    }

    #[test]
    fn round_trip_reports_a_text_that_reads_back_as_another_value() {
        assert_eq!(
            round_trip(&Value::Int(1), accepts_null, json::to_string_compact),
            Err("the writer's text reads back as a different value".to_owned())
        );
    }

    /// A NaN with a payload: identical to every other NaN, written
    /// differently by [`write_float_bits`].
    fn parse_nan_with_payload(_: &str, _: Limits) -> Result<Value, JsonError> {
        Ok(Value::Float(f64::from_bits(0x7FF8_0000_0000_0001)))
    }

    /// Writes a float as its bits, so two NaNs can give two texts.
    fn write_float_bits(value: &Value) -> String {
        match value {
            Value::Float(float) => float.to_bits().to_string(),
            _ => String::new(),
        }
    }

    #[test]
    fn round_trip_reports_two_texts_for_one_value() {
        assert_eq!(
            round_trip(
                &Value::Float(f64::NAN),
                parse_nan_with_payload,
                write_float_bits
            ),
            Err("the writer gives two texts for one value".to_owned())
        );
    }

    fn sdoc_error() -> SdocError {
        sdoc::decode(&[0x01, 0x0B], Limits::default()).unwrap_err()
    }

    fn decodes_null(_: &[u8], _: Limits) -> Result<Value, SdocError> {
        Ok(Value::Null)
    }

    fn rejects_tag(_: &[u8], _: Limits) -> Result<Value, SdocError> {
        Err(sdoc_error())
    }

    fn finds_nothing<'a>(_: &'a [u8], _: &str, _: Limits) -> Result<Option<&'a [u8]>, SdocError> {
        Ok(None)
    }

    fn finds_null<'a>(_: &'a [u8], _: &str, _: Limits) -> Result<Option<&'a [u8]>, SdocError> {
        Ok(Some(&[0x00]))
    }

    fn finds_unknown_tag<'a>(
        _: &'a [u8],
        _: &str,
        _: Limits,
    ) -> Result<Option<&'a [u8]>, SdocError> {
        Ok(Some(&[0x0B]))
    }

    fn fails<'a>(_: &'a [u8], _: &str, _: Limits) -> Result<Option<&'a [u8]>, SdocError> {
        Err(sdoc_error())
    }

    /// `sdoc::field`, except that it fails for a name that starts with
    /// U+0000, as `check_fields` makes for a field no object has.
    fn fails_when_missing<'a>(
        input: &'a [u8],
        name: &str,
        limits: Limits,
    ) -> Result<Option<&'a [u8]>, SdocError> {
        if name.starts_with('\u{0}') {
            return Err(sdoc_error());
        }
        sdoc::field(input, name, limits)
    }

    #[test]
    fn sdoc_tight_limits_add_only_limit_errors() {
        let deep = json::parse("[[[[[1]]]]]", Limits::default()).unwrap();
        let bytes = sdoc::encode(&deep);
        assert_eq!(check_sdoc_limits(sdoc::decode, &bytes, Ok(&deep)), Ok(()));
        let shallow = json::parse("[[[[1]]]]", Limits::default()).unwrap();
        let bytes = sdoc::encode(&shallow);
        assert_eq!(
            check_sdoc_limits(sdoc::decode, &bytes, Ok(&shallow)),
            Ok(())
        );
        assert_eq!(
            check_sdoc_limits(rejects_tag, &[], Err(&sdoc_error())),
            Ok(())
        );
        assert_eq!(
            check_sdoc_limits(decodes_null, &[], Ok(&Value::Null)),
            Ok(())
        );
    }

    #[test]
    fn sdoc_tight_limits_that_change_an_answer_are_reported() {
        assert_eq!(
            check_sdoc_limits(decodes_null, &[], Ok(&Value::Int(1))),
            Err("tight limits change the value decoded".to_owned())
        );
        assert_eq!(
            check_sdoc_limits(decodes_null, &[], Err(&sdoc_error())),
            Err(format!(
                "tight limits accept an input the defaults reject: {}",
                sdoc_error()
            ))
        );
        assert_eq!(
            check_sdoc_limits(rejects_tag, &[], Ok(&Value::Null)),
            Err(format!(
                "tight limits reject an input the defaults accept, with an error that is not a limit: {}",
                sdoc_error()
            ))
        );
    }

    #[test]
    fn the_sdoc_limit_errors_are_the_four_limit_kinds() {
        let limits = tight_limits();
        let inputs = [
            json::parse("[[[[[1]]]]]", Limits::default()).unwrap(),
            json::parse("[1,2,3,4,5,6,7,8,9]", Limits::default()).unwrap(),
            json::parse("\"aaaaaaaaaaaaaaaaa\"", Limits::default()).unwrap(),
            Value::Bytes(vec![0; 4096]),
        ];
        let kinds: Vec<SdocErrorKind> = inputs
            .iter()
            .map(|value| {
                let err = sdoc::decode(&sdoc::encode(value), limits).unwrap_err();
                assert!(is_sdoc_limit(err.kind()), "{err}");
                err.kind().clone()
            })
            .collect();
        assert_eq!(
            kinds,
            [
                SdocErrorKind::TooDeep { max: 4 },
                SdocErrorKind::TooManyEntries { max: 8, found: 9 },
                SdocErrorKind::StringTooLong { max: 16, found: 17 },
                SdocErrorKind::TooLarge {
                    max: 4096,
                    found: 4100
                },
            ]
        );
        assert!(!is_sdoc_limit(sdoc_error().kind()));
        let trailing = sdoc::decode(&[0x01, 0x00, 0x00], Limits::default()).unwrap_err();
        assert!(!is_sdoc_limit(trailing.kind()));
    }

    #[test]
    fn sdoc_reencoding_to_other_bytes_is_reported() {
        assert_eq!(
            check_reencodes(&Value::Null, &[0x01, 0x00], sdoc::encode),
            Ok(())
        );
        assert_eq!(
            check_reencodes(&Value::Null, &[0x01, 0x01], sdoc::encode),
            Err("the decoded value encodes to other bytes than the input".to_owned())
        );
    }

    #[test]
    fn sdoc_fields_must_be_what_decode_read() {
        let object = json::parse(r#"{"a": 1, "b": "x"}"#, Limits::default()).unwrap();
        let bytes = sdoc::encode(&object);
        let check = |field: Field| check_fields(&bytes, &object, field, sdoc::decode_value);
        assert_eq!(check(sdoc::field), Ok(()));
        assert_eq!(
            check(finds_nothing),
            Err("`field` misses a field `decode` read".to_owned())
        );
        assert_eq!(
            check(finds_null),
            Err("`field` returns another value than `decode` read".to_owned())
        );
        assert_eq!(
            check(finds_unknown_tag),
            Err(
                "the bytes `field` returns don't decode: SDOC at offset 0: tag 0x0B names no type"
                    .to_owned()
            )
        );
        let rejects = format!(
            "`field` rejects a document `decode` accepts: {}",
            sdoc_error()
        );
        assert_eq!(check(fails), Err(rejects.clone()));
        assert_eq!(check(fails_when_missing), Err(rejects.clone()));

        // A field that finds every name finds one the object lacks.
        let nulls = json::parse(r#"{"a": null}"#, Limits::default()).unwrap();
        assert_eq!(
            check_fields(
                &sdoc::encode(&nulls),
                &nulls,
                finds_null,
                sdoc::decode_value
            ),
            Err("`field` finds a field the object doesn't have".to_owned())
        );

        // A document that isn't an object has no fields.
        let null = sdoc::encode(&Value::Null);
        let check = |field: Field| check_fields(&null, &Value::Null, field, sdoc::decode_value);
        assert_eq!(check(sdoc::field), Ok(()));
        assert_eq!(
            check(finds_null),
            Err("`field` finds a field in a document that isn't an object".to_owned())
        );
        assert_eq!(check(fails), Err(rejects));
    }

    #[test]
    fn sdoc_input_that_decode_rejects_is_not_a_finding() {
        for input in [
            &[][..],
            &[0x01],
            &[0x01, 0x0B],
            &[0x02, 0x00],
            &[0x01, 0x00, 0x00],
        ] {
            assert_eq!(sdoc_target(input), Ok(()), "{input:02X?}");
        }
        let document =
            json::parse(r#"{"a": [1, {"b": null}], "c": 2.5}"#, Limits::default()).unwrap();
        assert_eq!(sdoc_target(&sdoc::encode(&document)), Ok(()));
    }

    fn keycode_error() -> KeycodeError {
        keycode::decode(&[0x11], Limits::default()).unwrap_err()
    }

    fn decodes_no_parts(_: &[u8], _: Limits) -> Result<Vec<(Value, Order)>, KeycodeError> {
        Ok(Vec::new())
    }

    fn rejects_byte(_: &[u8], _: Limits) -> Result<Vec<(Value, Order)>, KeycodeError> {
        Err(keycode_error())
    }

    /// Encodes every key as the same bytes, so values that differ compare
    /// equal.
    fn encodes_nothing(_: &[KeyPart<'_>]) -> Vec<u8> {
        Vec::new()
    }

    /// `keycode::encode`, with descending parts encoded as ascending.
    fn ignores_order(parts: &[KeyPart<'_>]) -> Vec<u8> {
        let ascending: Vec<KeyPart<'_>> = parts.iter().map(|p| KeyPart::asc(p.value)).collect();
        keycode::encode(&ascending)
    }

    #[test]
    fn keycode_tight_limits_add_only_limit_errors() {
        let parts = |value: &Value| vec![(value.clone(), Order::Asc)];
        let deep = json::parse("[[[[[1]]]]]", Limits::default()).unwrap();
        let bytes = keycode::encode(&[KeyPart::asc(&deep)]);
        assert_eq!(
            check_keycode_limits(keycode::decode, &bytes, Ok(&parts(&deep))),
            Ok(())
        );
        let shallow = json::parse("[[[[1]]]]", Limits::default()).unwrap();
        let bytes = keycode::encode(&[KeyPart::asc(&shallow)]);
        assert_eq!(
            check_keycode_limits(keycode::decode, &bytes, Ok(&parts(&shallow))),
            Ok(())
        );
        assert_eq!(
            check_keycode_limits(rejects_byte, &[], Err(&keycode_error())),
            Ok(())
        );
        assert_eq!(
            check_keycode_limits(decodes_no_parts, &[], Ok(&Vec::new())),
            Ok(())
        );
    }

    #[test]
    fn keycode_tight_limits_that_change_an_answer_are_reported() {
        let one = vec![(Value::Int(1), Order::Asc)];
        assert_eq!(
            check_keycode_limits(decodes_no_parts, &[], Ok(&one)),
            Err("tight limits change the key decoded".to_owned())
        );
        let descending = vec![(Value::Int(1), Order::Desc)];
        let ascending_one = |_: &[u8], _: Limits| Ok(vec![(Value::Int(1), Order::Asc)]);
        assert_eq!(
            check_keycode_limits(ascending_one, &[], Ok(&descending)),
            Err("tight limits change the key decoded".to_owned())
        );
        assert_eq!(
            check_keycode_limits(decodes_no_parts, &[], Err(&keycode_error())),
            Err(format!(
                "tight limits accept an input the defaults reject: {}",
                keycode_error()
            ))
        );
        assert_eq!(
            check_keycode_limits(rejects_byte, &[], Ok(&Vec::new())),
            Err(format!(
                "tight limits reject an input the defaults accept, with an error that is not a limit: {}",
                keycode_error()
            ))
        );
    }

    #[test]
    fn the_keycode_limit_errors_are_the_two_limit_kinds() {
        let limits = tight_limits();
        let deep = json::parse("[[[[[1]]]]]", Limits::default()).unwrap();
        let long = Value::Bytes(vec![1; 254]);
        let kinds: Vec<KeycodeErrorKind> = [deep, long]
            .iter()
            .map(|value| {
                let bytes = keycode::encode(&[KeyPart::asc(value)]);
                let err = keycode::decode(&bytes, limits).unwrap_err();
                assert!(is_keycode_limit(err.kind()), "{err}");
                err.kind().clone()
            })
            .collect();
        assert_eq!(
            kinds,
            [
                KeycodeErrorKind::TooDeep { max: 4 },
                KeycodeErrorKind::TooLong {
                    max: 256,
                    found: 257
                },
            ]
        );
        assert!(!is_keycode_limit(keycode_error().kind()));
        let cut = keycode::decode(&[0x30, 0x80], Limits::default()).unwrap_err();
        assert!(!is_keycode_limit(cut.kind()));
    }

    #[test]
    fn keycode_reencoding_to_other_bytes_is_reported() {
        let parts = vec![(Value::Null, Order::Asc)];
        assert_eq!(
            check_key_reencodes(&parts, &[0x10], keycode::encode),
            Ok(())
        );
        assert_eq!(
            check_key_reencodes(&parts, &[0xEF], keycode::encode),
            Err("the decoded key encodes to other bytes than the input".to_owned())
        );
    }

    #[test]
    fn keycode_order_must_match_value_order() {
        let parts: Vec<(Value, Order)> = vec![
            (Value::Int(3), Order::Asc),
            (Value::String("b".to_owned()), Order::Desc),
            (Value::Float(f64::NAN), Order::Desc),
        ];
        assert_eq!(check_key_order(&parts, keycode::encode), Ok(()));
        let wrong =
            Err("two values' keys compare differently from the values themselves".to_owned());
        assert_eq!(check_key_order(&parts, encodes_nothing), wrong);
        // Ascending parts alone don't show an encoder that ignores order.
        assert_eq!(check_key_order(&parts[..1], ignores_order), Ok(()));
        assert_eq!(check_key_order(&parts, ignores_order), wrong);
        assert_eq!(check_key_order(&[], encodes_nothing), Ok(()));
    }

    #[test]
    fn keycode_input_that_decode_rejects_is_not_a_finding() {
        for input in [
            &[0x11][..],
            &[0x30, 0x80],
            &[0x40, 0x61],
            &[0x90, 0x10, 0x10, 0x00],
            &[0x80; 70],
        ] {
            assert_eq!(keycode_target(input), Ok(()), "{input:02X?}");
        }
        let document =
            json::parse(r#"{"a": [1, {"b": null}], "c": 2.5}"#, Limits::default()).unwrap();
        let key = keycode::encode(&[KeyPart::desc(&document), KeyPart::asc(&document)]);
        assert_eq!(keycode_target(&key), Ok(()));
    }

    fn slz_error() -> SlzError {
        slz::decompress(&[], Limits::default()).unwrap_err()
    }

    fn decompresses_nothing(_: &[u8], _: Limits) -> Result<Vec<u8>, SlzError> {
        Ok(Vec::new())
    }

    fn rejects_stream(_: &[u8], _: Limits) -> Result<Vec<u8>, SlzError> {
        Err(slz_error())
    }

    /// A compressor that writes one byte more than the bound allows.
    fn expands(data: &[u8]) -> Vec<u8> {
        vec![0; slz_bound(data.len()) + 1]
    }

    #[test]
    fn slz_tight_limits_add_only_limit_errors() {
        let small = slz::compress(&[b'a'; 4096]);
        let output = vec![b'a'; 4096];
        assert_eq!(
            check_slz_limits(slz::decompress, &small, Ok(&output)),
            Ok(())
        );
        let large = slz::compress(&[b'a'; 4097]);
        let output = vec![b'a'; 4097];
        assert_eq!(
            check_slz_limits(slz::decompress, &large, Ok(&output)),
            Ok(())
        );
        assert_eq!(
            check_slz_limits(rejects_stream, &[], Err(&slz_error())),
            Ok(())
        );
        assert_eq!(
            check_slz_limits(decompresses_nothing, &[], Ok(&Vec::new())),
            Ok(())
        );
    }

    #[test]
    fn slz_tight_limits_that_change_an_answer_are_reported() {
        assert_eq!(
            check_slz_limits(decompresses_nothing, &[], Ok(&vec![1])),
            Err("tight limits change the bytes decompressed".to_owned())
        );
        assert_eq!(
            check_slz_limits(decompresses_nothing, &[], Err(&slz_error())),
            Err(format!(
                "tight limits accept an input the defaults reject: {}",
                slz_error()
            ))
        );
        assert_eq!(
            check_slz_limits(rejects_stream, &[], Ok(&Vec::new())),
            Err(format!(
                "tight limits reject an input the defaults accept, with an error that is not a limit: {}",
                slz_error()
            ))
        );
    }

    #[test]
    fn the_slz_limit_error_is_too_large() {
        let err = slz::decompress(&slz::compress(&[0; 4097]), tight_limits()).unwrap_err();
        assert_eq!(
            err.kind(),
            &SlzErrorKind::TooLarge {
                max: 4096,
                found: 4097
            }
        );
        assert!(is_slz_limit(err.kind()));
        assert!(!is_slz_limit(slz_error().kind()));
        let past_end =
            slz::decompress(&[0x02, 0x30, b'a', b'b', b'c'], tight_limits()).unwrap_err();
        assert!(!is_slz_limit(past_end.kind()));
    }

    #[test]
    fn slz_compressing_must_round_trip_within_the_bound() {
        let data = b"tide tables, tide tables";
        assert_eq!(
            check_compresses(data, slz::compress, slz::decompress),
            Ok(())
        );
        assert_eq!(
            check_compresses(&[], slz::compress, slz::decompress),
            Ok(())
        );
        assert_eq!(
            check_compresses(data, slz::compress, decompresses_nothing),
            Err("the compressed stream decompresses to other bytes".to_owned())
        );
        assert_eq!(
            check_compresses(data, slz::compress, rejects_stream),
            Err(format!(
                "the compressed stream doesn't decompress: {}",
                slz_error()
            ))
        );
        assert_eq!(
            check_compresses(data, expands, slz::decompress),
            Err("24 bytes compress to 37, over the bound of 36".to_owned())
        );
        // The limit is exactly the input's length, so a stream that
        // declares one byte more fails.
        let one_more = |data: &[u8]| slz::compress(&[data, b"!"].concat());
        let err = slz::decompress(&one_more(data), {
            let mut limits = Limits::default();
            limits.max_decompressed_bytes = data.len();
            limits
        })
        .unwrap_err();
        assert_eq!(
            check_compresses(data, one_more, slz::decompress),
            Err(format!("the compressed stream doesn't decompress: {err}"))
        );
    }

    #[test]
    fn slz_input_that_decompress_rejects_is_not_a_finding() {
        for input in [
            &[][..],
            &[0x05, 0x10, b'a', 0x02, 0x00, 0x00],
            &[0x02, 0x30, b'a', b'b', b'c'],
            &[0x01, 0x11, b'a'],
            &[0xFF; 11],
        ] {
            assert_eq!(slz_target(input), Ok(()), "{input:02X?}");
        }
        assert_eq!(slz_target(&slz::compress(&[b'x'; 5000])), Ok(()));
    }

    /// `records` framed by a real writer.
    fn framed(records: &[&[u8]]) -> Vec<u8> {
        frame_records(records).unwrap()
    }

    /// The error `framing::Writer::append` gives for a record one byte
    /// over the limit.
    fn too_large() -> RecordTooLarge {
        let record = vec![0; framing::MAX_RECORD_BYTES + 1];
        framing::Writer::new()
            .append(&record, &mut Vec::new())
            .unwrap_err()
    }

    fn frames_nothing(_: &[&[u8]]) -> Result<Vec<u8>, RecordTooLarge> {
        Ok(Vec::new())
    }

    fn frames_a_zero_more(records: &[&[u8]]) -> Result<Vec<u8>, RecordTooLarge> {
        let mut file = frame_records(records)?;
        file.push(0);
        Ok(file)
    }

    fn refuses(_: &[&[u8]]) -> Result<Vec<u8>, RecordTooLarge> {
        Err(too_large())
    }

    #[test]
    fn framing_positions_that_agree_pass() {
        let file = framed(&[b"edit", b"more"]);
        let corrupt = [file.as_slice(), &[0; 40_000]].concat();
        for input in [&file[..], &file[..13], &corrupt[..], &[]] {
            let last = read_framed(input, FilePosition::Last);
            let earlier = read_framed(input, FilePosition::Earlier);
            assert_eq!(check_positions(&last, &earlier, input.len()), Ok(()));
        }
    }

    #[test]
    fn framing_positions_that_disagree_are_reported() {
        let file = framed(&[b"edit", b"more"]);
        let whole = read_framed(&file, FilePosition::Earlier);
        let first = read_framed(&file[..11], FilePosition::Earlier);
        assert_eq!(
            check_positions(&whole, &first, file.len()),
            Err("the last file and an earlier one read different records".to_owned())
        );
        let torn = read_framed(&file[..13], FilePosition::Last);
        assert_eq!(
            check_positions(&torn, &first, 13),
            Err("only one of the last file and an earlier one stops at damage".to_owned())
        );
        let err = torn.error.clone().unwrap();
        assert_eq!(
            check_positions(&torn, &torn, 13),
            Err(format!(
                "the last file stops with \"{err}\", but an earlier one with \"{err}\""
            ))
        );
        let corrupt = read_framed(&file[..13], FilePosition::Earlier);
        assert_eq!(check_positions(&torn, &corrupt, 13), Ok(()));
        // The same torn tail, in a file a block longer, isn't in the last
        // block.
        assert_eq!(
            check_positions(&torn, &corrupt, 13 + BLOCK_BYTES),
            Err(format!("a torn tail before the last block: {err}"))
        );
    }

    #[test]
    fn framing_reframing_to_other_bytes_is_reported() {
        let file = framed(&[b"edit", b"more"]);
        let whole = read_framed(&file, FilePosition::Last);
        assert_eq!(check_reframes(&whole, &file, frame_records), Ok(()));
        let torn = read_framed(&file[..13], FilePosition::Last);
        assert_eq!(check_reframes(&torn, &file[..13], frame_records), Ok(()));
        assert_eq!(
            check_reframes(&whole, &file, frames_a_zero_more),
            Err("the records read frame to other bytes than the file holds".to_owned())
        );
        assert_eq!(
            check_reframes(&whole, &file, refuses),
            Err(format!("the records read don't frame: {}", too_large()))
        );
        assert_eq!(
            check_reframes(&whole, &file[..5], frame_records),
            Err("the reader's offset 22 is past the file's end".to_owned())
        );
    }

    #[test]
    fn framing_the_input_must_read_back() {
        for data in [&b""[..], b"x", &[7; 40_000]] {
            assert_eq!(check_frames(data, frame_records), Ok(()));
        }
        assert_eq!(
            check_frames(b"data", frames_nothing),
            Err("framed records read back as other records".to_owned())
        );
        assert_eq!(
            check_frames(b"data", refuses),
            Err(format!("the input doesn't frame: {}", too_large()))
        );
        let file = frames_a_zero_more(&[b"data"]).unwrap();
        let err = read_framed(&file, FilePosition::Last).error.unwrap();
        assert_eq!(
            check_frames(b"data", frames_a_zero_more),
            Err(format!("framed records don't read back: {err}"))
        );
    }

    #[test]
    fn framing_input_the_reader_rejects_is_not_a_finding() {
        let file = framed(&[b"edit", &[3; 40_000]]);
        let flipped = {
            let mut flipped = file.clone();
            flipped[100] ^= 0xFF;
            flipped
        };
        for input in [
            &[][..],
            &[0; 3],
            &[0xFF; 11],
            &file[..13],
            &file[..33_000],
            &flipped,
        ] {
            assert_eq!(framing_target(input), Ok(()), "{} bytes", input.len());
        }
        assert_eq!(framing_target(&file), Ok(()));
    }

    /// A batch record of one put, `k` = `v`, numbered from 1: 17 bytes.
    fn one_put_record() -> Vec<u8> {
        let mut batch = WriteBatch::new(MAX_BATCH_BYTES, &Limits::default());
        batch.put(b"k", b"v").unwrap();
        batch.encode(Sequence::new(1).unwrap()).unwrap()
    }

    /// A batch record of one delete of `k`, numbered from `first`: 15
    /// bytes.
    fn delete_record(first: u64) -> Vec<u8> {
        let mut batch = WriteBatch::new(MAX_BATCH_BYTES, &Limits::default());
        batch.delete(b"k").unwrap();
        batch.encode(Sequence::new(first).unwrap()).unwrap()
    }

    fn decodes_one_delete(_: &[u8], _: &Limits) -> Result<(Sequence, WriteBatch), BatchError> {
        WriteBatch::decode(&delete_record(1), &Limits::default())
    }

    fn rejects_as_empty(_: &[u8], _: &Limits) -> Result<(Sequence, WriteBatch), BatchError> {
        Err(BatchError::Empty)
    }

    #[test]
    fn wal_batch_tight_limits_add_only_limit_errors() {
        let mut batch = WriteBatch::new(MAX_BATCH_BYTES, &Limits::default());
        batch.put(&[b'K'; 300], b"").unwrap();
        let over_tight = batch.encode(Sequence::new(1).unwrap()).unwrap();
        let tight = WriteBatch::decode(&over_tight, &tight_limits());
        assert!(tight.as_ref().is_err_and(BatchError::is_limit), "{tight:?}");
        for input in [over_tight, one_put_record(), Vec::new(), vec![0; 12]] {
            let default = WriteBatch::decode(&input, &Limits::default());
            assert_eq!(
                check_batch_limits(WriteBatch::decode, &input, default.as_ref()),
                Ok(()),
                "{input:02X?}"
            );
        }
    }

    #[test]
    fn wal_batch_tight_limits_that_change_an_answer_are_reported() {
        let record = one_put_record();
        let read = WriteBatch::decode(&record, &Limits::default()).unwrap();
        let empty = BatchError::Empty;
        assert_eq!(
            check_batch_limits(decodes_one_delete, &record, Ok(&read)),
            Err("tight limits change the batch decoded".to_owned())
        );
        assert_eq!(
            check_batch_limits(decodes_one_delete, &record, Err(&empty)),
            Err(
                "tight limits accept a batch the defaults reject: the batch has no operations"
                    .to_owned()
            )
        );
        assert_eq!(
            check_batch_limits(rejects_as_empty, &record, Ok(&read)),
            Err("tight limits reject a batch the defaults accept, with an error that is not a limit: the batch has no operations".to_owned())
        );
        let unknown = BatchError::UnknownKind {
            offset: 12,
            found: 7,
        };
        assert_eq!(
            check_batch_limits(rejects_as_empty, &record, Err(&unknown)),
            Err(format!(
                "tight limits reject a batch with another error that is not a limit: the batch has no operations, not {unknown}"
            ))
        );
        assert_eq!(
            check_batch_limits(rejects_as_empty, &record, Err(&empty)),
            Ok(())
        );
    }

    #[test]
    fn wal_batch_reencoding_to_other_bytes_is_reported() {
        let record = one_put_record();
        let (first, batch) = WriteBatch::decode(&record, &Limits::default()).unwrap();
        assert_eq!(check_batch_reencodes(first, &batch, &record), Ok(()));
        let message = Err("the batch doesn't encode back to its record".to_owned());
        let longer = [record.as_slice(), b"x"].concat();
        assert_eq!(check_batch_reencodes(first, &batch, &longer), message);
        let next = Sequence::new(2).unwrap();
        assert_eq!(check_batch_reencodes(next, &batch, &record), message);
    }

    #[test]
    fn wal_batch_built_batches_must_decode_back() {
        for input in [&b""[..], b"x", b"ab", &[0xFF; 40_000], &one_put_record()] {
            assert_eq!(check_batch_builds(WriteBatch::decode, input), Ok(()));
        }
        assert_eq!(
            check_batch_builds(decodes_one_delete, b"input"),
            Err("a built batch decodes as another batch".to_owned())
        );
        assert_eq!(
            check_batch_builds(rejects_as_empty, b"input"),
            Err("a built batch doesn't decode: the batch has no operations".to_owned())
        );
    }

    #[test]
    fn wal_batch_input_that_decode_rejects_is_not_a_finding() {
        let record = one_put_record();
        for input in [
            &[][..],
            &record[..11],
            &record[..16],
            &[record.as_slice(), &[0]].concat(),
            &[0xFF; 30],
            &[1, 0, 0, 0, 0, 0, 0, 0, 1, 0, 0, 0, 2, 0],
        ] {
            assert_eq!(wal_batch_target(input), Ok(()), "{input:02X?}");
        }
        assert_eq!(wal_batch_target(&record), Ok(()));
    }

    /// The header of [`two_batch_segment`].
    fn segment_header() -> SegmentHeader {
        SegmentHeader {
            database: Id::from_u128(7),
            number: 3,
        }
    }

    /// A segment holding a put numbered 1 and a delete numbered 2: its
    /// header ends at 39 bytes, the put at 63, and the delete at 85.
    fn two_batch_segment() -> Vec<u8> {
        framed(&[
            &segment_header().encode(),
            &one_put_record(),
            &delete_record(2),
        ])
    }

    /// `input`, replayed as `wal_segment_target` replays it, as the newest
    /// segment and as an earlier one.
    fn replay_both(input: &[u8]) -> (Replay, Replay) {
        let (header, after) = segment_expectations(input);
        let read = |position| replay_segment(input, header, after, Limits::default(), position);
        (read(FilePosition::Last), read(FilePosition::Earlier))
    }

    /// A replay that ended with `result` after the batches of `like`.
    fn replay_like(like: &Replay, result: Result<Option<TornTail>, StorageError>) -> Replay {
        Replay {
            result,
            batches: like.batches.clone(),
            last: like.last,
        }
    }

    #[test]
    fn a_segment_is_read_as_what_its_header_and_first_batch_say() {
        let header = segment_header();
        let default = SegmentHeader {
            database: FUZZ_DATABASE,
            number: 1,
        };
        let seq = |n| Sequence::new(n).unwrap();
        let cases = [
            (two_batch_segment(), (header, Sequence::ZERO)),
            (
                framed(&[&header.encode(), &delete_record(42)]),
                (header, seq(41)),
            ),
            (framed(&[&header.encode()]), (header, Sequence::ZERO)),
            (
                framed(&[&header.encode(), &[0; 8]]),
                (header, Sequence::ZERO),
            ),
            (
                framed(&[&header.encode(), &(1_u64 << 56).to_le_bytes()]),
                (header, Sequence::MAX),
            ),
            (
                framed(&[&header.encode(), &u64::MAX.to_le_bytes()]),
                (header, Sequence::ZERO),
            ),
            (
                framed(&[&header.encode(), &[5; 7]]),
                (header, Sequence::ZERO),
            ),
            (Vec::new(), (default, Sequence::ZERO)),
            (framed(&[b"not a header"]), (default, Sequence::ZERO)),
        ];
        for (input, expected) in cases {
            assert_eq!(segment_expectations(&input), expected, "{input:02X?}");
        }
    }

    #[test]
    fn wal_segment_positions_that_agree_pass() {
        let file = two_batch_segment();
        let corrupt = [file.as_slice(), &[0; 40_000]].concat();
        let mut bad_magic = file.clone();
        bad_magic[7] = b'X';
        for input in [
            &file[..],
            &file[..83],
            &file[..63],
            &file[..39],
            &file[..20],
            &[],
            &corrupt[..],
            &bad_magic[..],
        ] {
            let (last, earlier) = replay_both(input);
            assert_eq!(
                check_segment_positions(&last, &earlier, input.len()),
                Ok(()),
                "{} bytes",
                input.len()
            );
        }
    }

    #[test]
    fn wal_segment_positions_that_disagree_are_reported() {
        let file = two_batch_segment();
        let (whole, _) = replay_both(&file);
        let (torn, corrupt) = replay_both(&file[..83]);
        assert_eq!(
            check_segment_positions(&whole, &corrupt, file.len()),
            Err("the newest segment and an earlier one replay different batches".to_owned())
        );
        let torn_text = "a torn tail of 20 bytes at offset 63";
        assert_eq!(
            check_segment_positions(&torn, &torn, 83),
            Err(format!(
                "the newest segment ends with {torn_text}, but an earlier one with {torn_text}"
            ))
        );
        assert_eq!(check_segment_positions(&torn, &corrupt, 83), Ok(()));
        // The torn tail must run to the end of the file.
        assert_eq!(
            check_segment_positions(&torn, &corrupt, 84),
            Err(format!(
                "the newest segment ends with {torn_text}, but an earlier one with {}",
                describe(&corrupt.result)
            ))
        );
        let missing = replay_like(
            &torn,
            Err(StorageError::Corruption {
                file: SEGMENT_PATH.into(),
                offset: 63,
                detail: CorruptionDetail::MissingHeader,
            }),
        );
        assert_eq!(
            check_segment_positions(&torn, &missing, 83),
            Err(format!(
                "the newest segment ends with {torn_text}, but an earlier one with \"corruption in fuzz.wal at offset 63: {}\"",
                CorruptionDetail::MissingHeader
            ))
        );
        let at_the_end = replay_like(&torn, Ok(None));
        assert_eq!(
            check_segment_positions(&torn, &at_the_end, 83),
            Err(format!(
                "the newest segment ends with {torn_text}, but an earlier one with its end"
            ))
        );
    }

    #[test]
    fn wal_segment_tight_limits_add_only_limit_errors() {
        let mut big = WriteBatch::new(MAX_BATCH_BYTES, &Limits::default());
        big.put(&[b'K'; 300], b"").unwrap();
        let big = big.encode(Sequence::new(2).unwrap()).unwrap();
        let over_tight = framed(&[&segment_header().encode(), &one_put_record(), &big]);
        for input in [over_tight, two_batch_segment(), Vec::new()] {
            let (header, after) = segment_expectations(&input);
            let read = |limits| replay_segment(&input, header, after, limits, FilePosition::Last);
            assert_eq!(
                check_segment_limits(&read(Limits::default()), &read(tight_limits())),
                Ok(()),
                "{} bytes",
                input.len()
            );
        }
    }

    #[test]
    fn wal_segment_tight_limits_that_change_an_answer_are_reported() {
        let file = two_batch_segment();
        let (whole, _) = replay_both(&file);
        let (torn, _) = replay_both(&file[..83]);
        assert_eq!(
            check_segment_limits(&whole, &torn),
            Err(
                "tight limits change the replay: it ends with a torn tail of 20 bytes at offset 63, not its end"
                    .to_owned()
            )
        );
        let limit = || StorageError::Limit {
            what: softshell_storage::error::Measure::Key,
            max: 1,
            found: 2,
            location: None,
        };
        assert_eq!(
            check_segment_limits(&whole, &replay_like(&torn, Err(limit()))),
            Ok(())
        );
        assert_eq!(
            check_segment_limits(&torn, &replay_like(&whole, Err(limit()))),
            Err("tight limits replay batches the defaults don't".to_owned())
        );
    }

    #[test]
    fn wal_segment_reframing_to_other_bytes_is_reported() {
        let file = two_batch_segment();
        let header = segment_header();
        let (whole, _) = replay_both(&file);
        let (torn, corrupt) = replay_both(&file[..83]);
        assert_eq!(check_segment_reframes(&whole, header, &file), Ok(()));
        assert_eq!(check_segment_reframes(&torn, header, &file[..83]), Ok(()));
        // Damage to the framing is the `framing` target's to check.
        assert_eq!(check_segment_reframes(&corrupt, header, &[]), Ok(()));
        let other = Err(
            "the header and batches replayed frame to other bytes than the segment holds"
                .to_owned(),
        );
        let mut changed = file.clone();
        changed[84] ^= 1;
        assert_eq!(check_segment_reframes(&whole, header, &changed), other);
        let another = SegmentHeader {
            number: 4,
            ..header
        };
        assert_eq!(check_segment_reframes(&whole, another, &file), other);
        assert_eq!(
            check_segment_reframes(&torn, header, &file[..10]),
            Err("replay stopped at offset 63, past the segment's end".to_owned())
        );
    }

    #[test]
    fn wal_segment_reframes_up_to_a_batch_that_stops_the_replay() {
        let header = segment_header();
        let gap = framed(&[&header.encode(), &one_put_record(), &delete_record(3)]);
        let unknown = framed(&[
            &header.encode(),
            &one_put_record(),
            &[2, 0, 0, 0, 0, 0, 0, 0, 1, 0, 0, 0, 9, 0],
        ]);
        let mut big = WriteBatch::new(MAX_BATCH_BYTES, &Limits::default());
        big.put(&[b'K'; 300], b"").unwrap();
        let big = big.encode(Sequence::new(2).unwrap()).unwrap();
        let over_tight = framed(&[&header.encode(), &one_put_record(), &big]);
        for (input, limits) in [
            (gap, Limits::default()),
            (unknown, Limits::default()),
            (over_tight, tight_limits()),
        ] {
            let (_, after) = segment_expectations(&input);
            let replay = replay_segment(&input, header, after, limits, FilePosition::Last);
            assert!(replay.result.is_err(), "{replay:?}");
            assert_eq!(replay.batches.len(), 1);
            assert_eq!(check_segment_reframes(&replay, header, &input), Ok(()));
            assert_eq!(
                check_segment_reframes(&replay, header, &input[..62]),
                Err("replay stopped at offset 63, past the segment's end".to_owned())
            );
        }
    }

    #[test]
    fn wal_segment_input_replay_rejects_is_not_a_finding() {
        let file = two_batch_segment();
        let header = segment_header();
        let flipped = {
            let mut flipped = file.clone();
            flipped[50] ^= 0xFF;
            flipped
        };
        let foreign = {
            let mut foreign = header.encode();
            foreign[4] = 2;
            framed(&[&foreign, &one_put_record()])
        };
        for input in [
            &[][..],
            &[0; 3],
            &[0xFF; 11],
            &file[..20],
            &file[..70],
            &flipped,
            &foreign,
            &framed(&[&header.encode(), &delete_record(5), &delete_record(9)]),
            &framed(&[&header.encode(), &[]]),
            &[file.as_slice(), &[0; 7]].concat(),
        ] {
            assert_eq!(wal_segment_target(input), Ok(()), "{} bytes", input.len());
        }
        assert_eq!(wal_segment_target(&file), Ok(()));
    }

    /// The bytes of the seed `name` in `fuzz/corpus/<target>/`.
    fn seed(target: &str, name: &str) -> Vec<u8> {
        seeds(target)
            .into_iter()
            .find(|(seed, _)| seed == name)
            .unwrap()
            .1
    }

    /// The seeds of `target` that its decoder accepts, without the
    /// `invalid-` ones.
    fn valid_seeds(target: &str) -> Vec<(String, Vec<u8>)> {
        seeds(target)
            .into_iter()
            .filter(|(name, _)| !name.starts_with("invalid-"))
            .collect()
    }

    /// A data block holding one put whose user key is 300 bytes: over the
    /// 256-byte key limit of [`tight_limits`].
    fn block_over_tight_limits() -> Vec<u8> {
        let key = InternalKey::new(&[b'K'; 300], Sequence::new(1).unwrap(), ValueKind::Put);
        let mut builder = BlockBuilder::new();
        builder.add(key.as_bytes(), b"v");
        builder.finish()
    }

    #[test]
    fn sst_block_seeds_decode_as_their_names_say() {
        for (name, bytes) in valid_seeds("sst_block") {
            let kind = match name.split('-').next() {
                Some("data") => BlockKind::Data,
                Some("index") => BlockKind::Index,
                Some("metaindex") => BlockKind::Metaindex,
                other => panic!("{name}: no block kind {other:?}"),
            };
            let block = Block::decode(bytes, kind, &Limits::default());
            assert!(block.is_ok(), "{name}: {:?}", block.err());
        }
        let cases = [
            (
                "invalid-empty.block",
                SstError::Malformed {
                    part: Part::Data,
                    error: CoreError::UnexpectedEnd {
                        offset: 0,
                        needed: 4,
                        available: 0,
                    },
                },
            ),
            (
                "invalid-no-restarts.block",
                SstError::BadRestarts { part: Part::Data },
            ),
            (
                "invalid-out-of-order.block",
                SstError::OutOfOrder {
                    part: Part::Data,
                    offset: 13,
                },
            ),
            (
                "invalid-shared-at-a-restart.block",
                SstError::BadPrefix {
                    part: Part::Data,
                    offset: 0,
                },
            ),
        ];
        for (name, expected) in cases {
            let decoded =
                Block::decode(seed("sst_block", name), BlockKind::Data, &Limits::default());
            assert_eq!(decoded.err(), Some(expected), "{name}");
        }
        let truncated = seed("sst_block", "invalid-truncated.block");
        let decoded = Block::decode(truncated, BlockKind::Data, &Limits::default());
        assert!(
            matches!(
                decoded,
                Err(SstError::Malformed {
                    part: Part::Data,
                    error: CoreError::UnexpectedEnd { .. }
                })
            ),
            "{:?}",
            decoded.err()
        );
    }

    #[test]
    fn sst_block_tight_limits_add_only_limit_errors() {
        let over_tight = block_over_tight_limits();
        let tight = Block::decode(over_tight.clone(), BlockKind::Data, &tight_limits());
        assert!(
            tight.as_ref().is_err_and(SstError::is_limit),
            "{:?}",
            tight.err()
        );
        let mut inputs = vec![over_tight, Vec::new(), vec![0; 4]];
        inputs.extend(seeds("sst_block").into_iter().map(|(_, bytes)| bytes));
        for input in inputs {
            for kind in [BlockKind::Data, BlockKind::Index, BlockKind::Metaindex] {
                let default = Block::decode(input.clone(), kind, &Limits::default());
                assert_eq!(
                    check_block_limits(kind, &input, default.as_ref()),
                    Ok(()),
                    "{kind:?} {input:02X?}"
                );
            }
        }
    }

    #[test]
    fn sst_block_tight_limits_that_change_an_answer_are_reported() {
        let kind = BlockKind::Data;
        let good = seed("sst_block", "data-restart-points.block");
        let other = Block::decode(
            seed("sst_block", "data-versions-of-one-key.block"),
            kind,
            &Limits::default(),
        )
        .unwrap();
        assert_eq!(
            check_block_limits(kind, &good, Ok(&other)),
            Err("Data: tight limits change the entries decoded".to_owned())
        );
        let restarts = SstError::BadRestarts { part: Part::Data };
        assert_eq!(
            check_block_limits(kind, &good, Err(&restarts)),
            Err(format!(
                "Data: tight limits accept a block the defaults reject: {restarts}"
            ))
        );
        let bad = seed("sst_block", "invalid-shared-at-a-restart.block");
        let prefix = SstError::BadPrefix {
            part: Part::Data,
            offset: 0,
        };
        assert_eq!(
            check_block_limits(kind, &bad, Ok(&other)),
            Err(format!(
                "Data: tight limits reject a block the defaults accept, with an error that is not a limit: {prefix}"
            ))
        );
        assert_eq!(
            check_block_limits(kind, &bad, Err(&restarts)),
            Err(format!(
                "Data: tight limits reject a block with another error that is not a limit: {prefix}, not {restarts}"
            ))
        );
        assert_eq!(check_block_limits(kind, &bad, Err(&prefix)), Ok(()));
    }

    #[test]
    fn sst_block_walks_and_rebuilds_every_block_that_decodes() {
        for (name, bytes) in seeds("sst_block") {
            for kind in [BlockKind::Data, BlockKind::Index, BlockKind::Metaindex] {
                if let Ok(block) = Block::decode(bytes.clone(), kind, &Limits::default()) {
                    assert_eq!(
                        check_block_walks(Arc::new(block), &bytes),
                        Ok(()),
                        "{name} {kind:?}"
                    );
                }
            }
        }
    }

    #[test]
    fn sst_block_rebuilding_to_other_bytes_is_reported() {
        let bytes = seed("sst_block", "index-many-blocks.block");
        let block =
            Arc::new(Block::decode(bytes.clone(), BlockKind::Index, &Limits::default()).unwrap());
        let longer = [bytes.as_slice(), b"x"].concat();
        assert_eq!(
            check_block_walks(block, &longer),
            Err("Index: the entries rebuild to other bytes".to_owned())
        );
    }

    #[test]
    fn sst_block_input_that_decode_rejects_is_not_a_finding() {
        let restart_points = seed("sst_block", "data-restart-points.block");
        let mut inputs = vec![
            vec![0xFF; 4],
            vec![0xFF; 40],
            restart_points[1..].to_vec(),
            [restart_points.as_slice(), &[0]].concat(),
        ];
        inputs.extend(
            seeds("sst_block")
                .into_iter()
                .filter(|(name, _)| name.starts_with("invalid-"))
                .map(|(_, bytes)| bytes),
        );
        for input in inputs {
            for kind in [BlockKind::Data, BlockKind::Index, BlockKind::Metaindex] {
                assert!(
                    Block::decode(input.clone(), kind, &Limits::default()).is_err(),
                    "{kind:?} {input:02X?}"
                );
            }
            assert_eq!(sst_block_target(&input), Ok(()), "{input:02X?}");
        }
    }

    #[test]
    fn sst_footer_seeds_decode_as_their_names_say() {
        for (name, bytes) in valid_seeds("sst_footer") {
            let footer = Footer::decode(&bytes).unwrap();
            assert_eq!(footer.encode().as_slice(), bytes.as_slice(), "{name}");
        }
        let malformed = |error| CorruptionDetail::Sst(SstError::MalformedFooter(error));
        let cases = [
            (
                "invalid-51-bytes.footer",
                malformed(CoreError::UnexpectedEnd {
                    offset: 0,
                    needed: 52,
                    available: 51,
                }),
            ),
            (
                "invalid-53-bytes.footer",
                malformed(CoreError::TrailingBytes {
                    offset: 52,
                    count: 1,
                }),
            ),
            (
                "invalid-bad-checksum.footer",
                CorruptionDetail::Sst(SstError::FooterChecksum),
            ),
            (
                "invalid-bad-magic.footer",
                CorruptionDetail::BadMagic {
                    format: Format::Sst,
                },
            ),
            (
                "invalid-nonzero-padding.footer",
                malformed(CoreError::TrailingBytes {
                    offset: 19,
                    count: 1,
                }),
            ),
            (
                "invalid-overlong-varint.footer",
                malformed(CoreError::VarintNonMinimal { offset: 0 }),
            ),
            (
                "invalid-version-2.footer",
                CorruptionDetail::UnsupportedVersion {
                    format: Format::Sst,
                    found: 2,
                },
            ),
        ];
        for (name, expected) in cases {
            assert_eq!(
                Footer::decode(&seed("sst_footer", name)).err(),
                Some(expected),
                "{name}"
            );
        }
    }

    #[test]
    fn sst_footer_input_that_decode_rejects_is_not_a_finding() {
        let mut inputs = vec![Vec::new(), vec![0x80; 52], vec![0xFF; 3], vec![0; 52]];
        inputs.extend(seeds("sst_footer").into_iter().map(|(_, bytes)| bytes));
        for input in inputs {
            assert_eq!(sst_footer_target(&input), Ok(()), "{input:02X?}");
        }
    }

    /// The seed `name` of `sst_file`, opened and read under the defaults.
    fn read_seed(name: &str) -> Result<ReadTable, StorageError> {
        read_table(&seed("sst_file", name), &Limits::default())
    }

    /// A limit error, as tight limits give one.
    fn key_limit() -> StorageError {
        StorageError::Limit {
            what: Measure::Key,
            max: 1,
            found: 2,
            location: None,
        }
    }

    #[test]
    fn sst_file_seeds_read_as_their_names_say() {
        for (name, _) in valid_seeds("sst_file") {
            let read = read_seed(&name);
            assert!(read.is_ok(), "{name}: {:?}", read.err());
        }
        let footer = 1013;
        let corruption = |offset, detail| StorageError::Corruption {
            file: TABLE_PATH.into(),
            offset,
            detail,
        };
        let cases = [
            (
                "invalid-bad-magic.sst",
                corruption(
                    footer,
                    CorruptionDetail::BadMagic {
                        format: Format::Sst,
                    },
                ),
            ),
            (
                "invalid-empty.sst",
                corruption(
                    0,
                    CorruptionDetail::Sst(SstError::MalformedFooter(CoreError::UnexpectedEnd {
                        offset: 0,
                        needed: 52,
                        available: 0,
                    })),
                ),
            ),
            (
                "invalid-flipped-data-byte.sst",
                corruption(
                    0,
                    CorruptionDetail::Sst(SstError::BlockChecksum {
                        part: Part::Data,
                        handle: BlockHandle {
                            offset: 0,
                            size: 830,
                        },
                    }),
                ),
            ),
            (
                "invalid-index-past-the-end.sst",
                corruption(
                    footer,
                    CorruptionDetail::Sst(SstError::OutOfBounds {
                        part: Part::Index,
                        handle: BlockHandle {
                            offset: 1065,
                            size: 10,
                        },
                        end: footer,
                    }),
                ),
            ),
            (
                "invalid-short.sst",
                corruption(
                    0,
                    CorruptionDetail::Sst(SstError::MalformedFooter(CoreError::UnexpectedEnd {
                        offset: 0,
                        needed: 52,
                        available: 51,
                    })),
                ),
            ),
            (
                "invalid-version-2.sst",
                corruption(
                    footer,
                    CorruptionDetail::UnsupportedVersion {
                        format: Format::Sst,
                        found: 2,
                    },
                ),
            ),
        ];
        for (name, expected) in cases {
            let read = read_seed(name);
            assert_eq!(
                read.as_ref().err().map(ToString::to_string),
                Some(expected.to_string()),
                "{name}"
            );
        }
    }

    #[test]
    fn sst_file_tight_limits_add_only_limit_errors() {
        for name in ["long-shared-prefix.sst", "big-value.sst", "compressed.sst"] {
            let tight = read_table(&seed("sst_file", name), &tight_limits());
            assert!(
                matches!(tight, Err(StorageError::Limit { .. })),
                "{name}: {:?}",
                tight.map(|(_, entries)| entries.len())
            );
        }
        for (name, bytes) in seeds("sst_file") {
            assert_eq!(
                check_table_limits(
                    &read_table(&bytes, &Limits::default()),
                    &read_table(&bytes, &tight_limits())
                ),
                Ok(()),
                "{name}"
            );
        }
    }

    #[test]
    fn sst_file_tight_limits_that_change_an_answer_are_reported() {
        let put = read_seed("one-put.sst");
        let delete = read_seed("one-delete.sst");
        let magic = read_seed("invalid-bad-magic.sst");
        let version = read_seed("invalid-version-2.sst");
        let text =
            |read: &Result<ReadTable, StorageError>| read.as_ref().err().unwrap().to_string();
        assert_eq!(
            check_table_limits(&put, &delete),
            Err("tight limits change the entries read".to_owned())
        );
        assert_eq!(
            check_table_limits(&magic, &put),
            Err(format!(
                "tight limits read a file the defaults reject: {}",
                text(&magic)
            ))
        );
        assert_eq!(
            check_table_limits(&put, &magic),
            Err(format!(
                "tight limits reject a file the defaults read, with an error that is not a limit: {}",
                text(&magic)
            ))
        );
        assert_eq!(
            check_table_limits(&magic, &version),
            Err(format!(
                "tight limits reject a file with another error that is not a limit: {}, not {}",
                text(&version),
                text(&magic)
            ))
        );
        assert_eq!(
            check_table_limits(&magic, &read_seed("invalid-bad-magic.sst")),
            Ok(())
        );
        assert_eq!(check_table_limits(&put, &read_seed("one-put.sst")), Ok(()));
        assert_eq!(check_table_limits(&put, &Err(key_limit())), Ok(()));
        assert_eq!(check_table_limits(&magic, &Err(key_limit())), Ok(()));
    }

    #[test]
    fn expected_get_finds_the_newest_version_at_a_sequence() {
        let (_, entries) = read_seed("versions-of-one-key.sst").unwrap();
        let found = |user_key: &[u8], at| {
            expected_get(&entries, user_key, Sequence::new(at).unwrap())
                .map(|entry| (entry.sequence().get(), entry.kind()))
        };
        assert_eq!(found(b"key", 100), Some((90, ValueKind::Put)));
        assert_eq!(found(b"key", 90), Some((90, ValueKind::Put)));
        assert_eq!(found(b"key", 89), Some((70, ValueKind::Delete)));
        assert_eq!(found(b"key", 50), Some((50, ValueKind::Put)));
        assert_eq!(found(b"key", 10), Some((10, ValueKind::Put)));
        assert_eq!(found(b"key", 9), None);
        assert_eq!(found(b"ke", 100), None);
        assert_eq!(found(b"kez", 100), None);
    }

    #[test]
    fn expected_range_keeps_the_user_keys_within_its_bounds() {
        let (_, entries) = read_seed("binary-keys.sst").unwrap();
        let keys = |bounds| {
            expected_range(&entries, bounds)
                .into_iter()
                .map(|entry| entry.user_key().to_vec())
                .collect::<Vec<_>>()
        };
        assert_eq!(
            keys((Bound::Excluded(&b""[..]), Bound::Included(&b"\x7F"[..]))),
            [&b"\x00"[..], b"\x00\x00", b"\x00\xFF", b"\x7F"]
        );
        assert_eq!(
            keys((
                Bound::Included(&b"\x00\x00"[..]),
                Bound::Excluded(&b"\x7F"[..])
            )),
            [&b"\x00\x00"[..], b"\x00\xFF"]
        );
        assert_eq!(
            keys((Bound::Unbounded, Bound::Excluded(&b""[..]))),
            Vec::<Vec<u8>>::new()
        );
    }

    #[test]
    fn sst_file_checks_pass_for_every_seed_that_reads() {
        for (name, bytes) in seeds("sst_file") {
            if let Ok((table, entries)) = read_table(&bytes, &Limits::default()) {
                assert_eq!(check_table(&table, &entries), Ok(()), "{name}");
                assert_eq!(check_table_rewrites(&entries), Ok(()), "{name}");
            }
        }
    }

    #[test]
    fn sst_file_entries_the_table_does_not_hold_are_reported() {
        let (table, entries) = read_seed("restart-points.sst").unwrap();
        let reversed: Vec<_> = entries.iter().rev().cloned().collect();
        let cases = [
            (&[][..], "a file that opens holds no entries"),
            (&reversed[..], "the entries read aren't in order"),
            (
                &entries[..entries.len() - 1],
                "the last entry isn't the largest key the properties give",
            ),
            (&entries[1..], "reading backward gives other entries"),
        ];
        for (given, expected) in cases {
            assert_eq!(check_table(&table, given), Err(expected.to_owned()));
        }
    }

    #[test]
    fn sst_file_entries_the_writer_refuses_are_reported() {
        let (_, entries) = read_seed("restart-points.sst").unwrap();
        let reversed: Vec<_> = entries.iter().rev().cloned().collect();
        let not_after = StorageError::InvalidInput(InvalidInput::KeyNotAfter);
        assert_eq!(
            check_table_rewrites(&reversed),
            Err(format!("the writer refuses an entry read: {not_after}"))
        );
        let empty = StorageError::InvalidInput(InvalidInput::EmptyTable);
        assert_eq!(
            check_table_rewrites(&[]),
            Err(format!("the writer doesn't finish: {empty}"))
        );
    }

    #[test]
    fn sst_file_input_that_open_rejects_is_not_a_finding() {
        let file = seed("sst_file", "restart-points.sst");
        let mut inputs = vec![
            vec![0; 52],
            vec![0xFF; 200],
            file[..file.len() - 1].to_vec(),
            file[1..].to_vec(),
            [file.as_slice(), &[0]].concat(),
        ];
        inputs.extend(
            seeds("sst_file")
                .into_iter()
                .filter(|(name, _)| name.starts_with("invalid-"))
                .map(|(_, bytes)| bytes),
        );
        for input in inputs {
            assert!(
                matches!(
                    read_table(&input, &Limits::default()),
                    Err(StorageError::Corruption { .. })
                ),
                "{} bytes",
                input.len()
            );
            assert_eq!(sst_file_target(&input), Ok(()), "{} bytes", input.len());
        }
    }

    /// Replays the seed `name` of `manifest` under `limits`.
    fn replay_seed(name: &str, limits: &Limits) -> Result<ManifestReplay, StorageError> {
        let input = seed("manifest", name);
        replay_manifest(&input, manifest_database(&input), limits)
    }

    /// The error replay gives for `detail` at `offset` in the manifest.
    fn manifest_corruption(offset: u64, detail: CorruptionDetail) -> String {
        StorageError::Corruption {
            file: MANIFEST_PATH.into(),
            offset,
            detail,
        }
        .to_string()
    }

    /// The database of the `manifest` seeds.
    fn seed_database() -> Id {
        manifest_database(&seed("manifest", "one-flush.manifest"))
    }

    #[test]
    fn manifest_database_is_the_one_the_header_names() {
        assert_eq!(seed_database().to_string(), "01JXFAAKGHF8YSRATFC20X5RX4");
        for input in [
            &[][..],
            &[0; 40],
            &seed("manifest", "invalid-bad-magic.manifest"),
        ] {
            assert_eq!(manifest_database(input), FUZZ_DATABASE, "{input:02X?}");
        }
    }

    #[test]
    fn manifest_seeds_replay_as_their_names_say() {
        for (name, _) in valid_seeds("manifest") {
            let replayed = replay_seed(&name, &Limits::default());
            assert!(replayed.is_ok(), "{name}: {:?}", replayed.err());
        }
        let torn = replay_seed("torn-last-edit.manifest", &Limits::default()).unwrap();
        assert_eq!(torn.edits, 1);
        assert_eq!(
            torn.torn,
            Some(softshell_storage::manifest::TornEdit {
                offset: 58,
                bytes: 42
            })
        );
        let edit = |offset, err| manifest_corruption(offset, CorruptionDetail::Manifest(err));
        let level = |n| softshell_storage::version::Level::new(n).unwrap();
        let cases = [
            (
                "invalid-bad-file.manifest",
                edit(
                    58,
                    ManifestError::BadFile {
                        number: 4,
                        offset: 7,
                    },
                ),
            ),
            (
                "invalid-bad-level.manifest",
                edit(
                    58,
                    ManifestError::BadLevel {
                        found: 7,
                        offset: 7,
                    },
                ),
            ),
            (
                "invalid-bad-magic.manifest",
                manifest_corruption(
                    0,
                    CorruptionDetail::BadMagic {
                        format: Format::Manifest,
                    },
                ),
            ),
            (
                "invalid-cut-edit.manifest",
                edit(
                    58,
                    ManifestError::Malformed(CoreError::UnexpectedEnd {
                        offset: 2,
                        needed: 1,
                        available: 0,
                    }),
                ),
            ),
            (
                "invalid-duplicate-file.manifest",
                edit(
                    105,
                    ManifestError::DuplicateFile {
                        level: level(0),
                        number: 4,
                    },
                ),
            ),
            (
                "invalid-empty-edit.manifest",
                edit(58, ManifestError::Empty),
            ),
            (
                "invalid-empty.manifest",
                manifest_corruption(0, CorruptionDetail::MissingHeader),
            ),
            (
                "invalid-flipped-header-byte.manifest",
                manifest_corruption(0, CorruptionDetail::Framing(Damage::BadChecksum)),
            ),
            (
                "invalid-format-version-2.manifest",
                edit(
                    31,
                    ManifestError::UnsupportedFormat {
                        format: RecordedFormat::Sst,
                        found: 2,
                    },
                ),
            ),
            (
                "invalid-header-only.manifest",
                edit(31, ManifestError::MissingField(ManifestField::LogNumber)),
            ),
            (
                "invalid-missing-format.manifest",
                edit(
                    31,
                    ManifestError::MissingFormat {
                        format: RecordedFormat::Keycode,
                    },
                ),
            ),
            (
                "invalid-no-formats.manifest",
                edit(44, ManifestError::MissingField(ManifestField::Formats)),
            ),
            (
                "invalid-no-such-file.manifest",
                edit(
                    58,
                    ManifestError::NoSuchFile {
                        level: level(0),
                        number: 9,
                    },
                ),
            ),
            (
                "invalid-not-internal-key.manifest",
                edit(58, ManifestError::NotInternalKey { offset: 12 }),
            ),
            (
                "invalid-out-of-order.manifest",
                edit(58, ManifestError::OutOfOrder { tag: 1, offset: 2 }),
            ),
            (
                "invalid-overlap.manifest",
                edit(
                    31,
                    ManifestError::Overlap {
                        level: level(1),
                        number: 5,
                    },
                ),
            ),
            (
                "invalid-sequence-out-of-range.manifest",
                edit(
                    58,
                    ManifestError::SequenceOutOfRange {
                        found: 1 << 56,
                        offset: 1,
                    },
                ),
            ),
            (
                "invalid-sequence-past-last.manifest",
                edit(
                    58,
                    ManifestError::SequencePastLast {
                        number: 4,
                        largest: Sequence::new(10).unwrap(),
                        last: Sequence::ZERO,
                    },
                ),
            ),
            (
                "invalid-unknown-field.manifest",
                edit(58, ManifestError::UnknownField { tag: 7, offset: 0 }),
            ),
            (
                "invalid-unknown-format.manifest",
                edit(31, ManifestError::UnknownFormat { tag: 7, offset: 20 }),
            ),
            (
                "invalid-version-2.manifest",
                manifest_corruption(
                    0,
                    CorruptionDetail::UnsupportedVersion {
                        format: Format::Manifest,
                        found: 2,
                    },
                ),
            ),
        ];
        let invalid = seeds("manifest")
            .into_iter()
            .filter(|(name, _)| name.starts_with("invalid-"))
            .count();
        assert_eq!(cases.len(), invalid);
        for (name, expected) in cases {
            let replayed = replay_seed(name, &Limits::default());
            assert_eq!(
                replayed.as_ref().err().map(ToString::to_string),
                Some(expected),
                "{name}"
            );
        }
    }

    #[test]
    fn manifest_tight_limits_add_only_limit_errors() {
        let tight = replay_seed("over-tight-limits.manifest", &tight_limits());
        assert!(
            matches!(tight, Err(StorageError::Limit { .. })),
            "{:?}",
            tight.map(|replayed| replayed.edits)
        );
        for (name, bytes) in seeds("manifest") {
            let database = manifest_database(&bytes);
            assert_eq!(
                check_manifest_limits(
                    &replay_manifest(&bytes, database, &Limits::default()),
                    &replay_manifest(&bytes, database, &tight_limits())
                ),
                Ok(()),
                "{name}"
            );
        }
    }

    #[test]
    fn manifest_tight_limits_that_change_an_answer_are_reported() {
        let defaults = Limits::default();
        let flush = replay_seed("one-flush.manifest", &defaults);
        let new = replay_seed("new-database.manifest", &defaults);
        let magic = replay_seed("invalid-bad-magic.manifest", &defaults);
        let version = replay_seed("invalid-version-2.manifest", &defaults);
        let text = |replayed: &Result<ManifestReplay, StorageError>| {
            replayed.as_ref().err().unwrap().to_string()
        };
        assert_eq!(
            check_manifest_limits(&flush, &new),
            Err("tight limits change the replay".to_owned())
        );
        assert_eq!(
            check_manifest_limits(&magic, &flush),
            Err(format!(
                "tight limits replay a manifest the defaults reject: {}",
                text(&magic)
            ))
        );
        assert_eq!(
            check_manifest_limits(&flush, &magic),
            Err(format!(
                "tight limits reject a manifest the defaults replay, with an error that is not a limit: {}",
                text(&magic)
            ))
        );
        assert_eq!(
            check_manifest_limits(&version, &magic),
            Err(format!(
                "tight limits reject a manifest with another error that is not a limit: {}, not {}",
                text(&magic),
                text(&version)
            ))
        );
        assert_eq!(check_manifest_limits(&magic, &magic), Ok(()));
        assert_eq!(check_manifest_limits(&flush, &flush), Ok(()));
        let limit = Err(key_limit());
        assert_eq!(check_manifest_limits(&flush, &limit), Ok(()));
        assert_eq!(check_manifest_limits(&magic, &limit), Ok(()));
    }

    #[test]
    fn manifest_reframing_to_other_bytes_is_reported() {
        let defaults = Limits::default();
        let database = seed_database();
        let flush = replay_seed("one-flush.manifest", &defaults).unwrap();
        let torn = replay_seed("torn-last-edit.manifest", &defaults).unwrap();
        let one_flush = seed("manifest", "one-flush.manifest");
        assert_eq!(
            check_manifest_reframes(&flush, database, &one_flush),
            Ok(())
        );
        assert_eq!(
            check_manifest_reframes(
                &torn,
                database,
                &seed("manifest", "torn-last-edit.manifest")
            ),
            Ok(())
        );
        let other = Id::from_u128(database.as_u128() ^ 1);
        assert_eq!(
            check_manifest_reframes(&flush, other, &one_flush),
            Err(
                "the header and edits replayed frame to other bytes than the manifest holds"
                    .to_owned()
            )
        );
        // A replay that read to the end must account for every byte.
        let longer = [one_flush.as_slice(), &[0; 7]].concat();
        assert_eq!(
            check_manifest_reframes(&flush, database, &longer),
            Err(
                "the header and edits replayed frame to other bytes than the manifest holds"
                    .to_owned()
            )
        );
        for input in [
            seed("manifest", "new-database.manifest"),
            seed("manifest", "invalid-empty-edit.manifest"),
        ] {
            assert_eq!(
                check_manifest_reframes(&flush, database, &input),
                Err("the edits replay applied don't read and decode again".to_owned()),
                "{input:02X?}"
            );
        }
    }

    #[test]
    fn manifest_snapshots_that_do_not_replay_are_reported() {
        // A key past the default limits: replay would never build this set,
        // but a broken one could, and its snapshot must then be reported.
        let mut versions = VersionSet::new();
        let key = InternalKey::new(&[b'K'; 9000], Sequence::new(1).unwrap(), ValueKind::Put);
        let mut edit = VersionEdit::new();
        edit.set_last_sequence(Sequence::new(1).unwrap());
        edit.add_file(
            softshell_storage::version::Level::ZERO,
            softshell_storage::version::FileMeta {
                number: 4,
                size: 100,
                smallest: key.clone(),
                largest: key,
                smallest_sequence: Sequence::new(1).unwrap(),
                largest_sequence: Sequence::new(1).unwrap(),
            },
        );
        versions.apply(&edit).unwrap();
        let found = check_manifest_snapshot(&versions, seed_database());
        assert!(
            found.as_ref().is_err_and(|err| err
                .starts_with("the version set, written as a new manifest, doesn't replay: ")),
            "{found:?}"
        );
        for (name, _) in valid_seeds("manifest") {
            let replayed = replay_seed(&name, &Limits::default()).unwrap();
            assert_eq!(
                check_manifest_snapshot(&replayed.versions, seed_database()),
                Ok(()),
                "{name}"
            );
        }
    }

    #[test]
    fn manifest_inputs_replay_rejects_are_not_findings() {
        let file = seed("manifest", "one-flush.manifest");
        let mut flipped = file.clone();
        flipped[80] ^= 0xFF;
        for input in [
            &[][..],
            &[0; 3],
            &[0xFF; 40],
            &file[..20],
            &file[..70],
            &flipped,
            &[file.as_slice(), &[0; 7]].concat(),
        ] {
            assert_eq!(manifest_target(input), Ok(()), "{} bytes", input.len());
        }
        assert_eq!(manifest_target(&file), Ok(()));
    }

    #[test]
    fn current_file_seeds_decode_as_their_names_say() {
        for (name, number) in [
            ("largest-number.current", u64::MAX),
            ("manifest-2.current", 2),
            ("seven-digits.current", 1_000_000),
            ("six-digits.current", 999_999),
        ] {
            assert_eq!(
                decode_current(&seed("current_file", name)),
                Ok(number),
                "{name}"
            );
        }
        assert_eq!(valid_seeds("current_file").len(), 4);
        let body = b"softshell CURRENT 1\nMANIFEST-000002\n";
        let cases = [
            (
                "invalid-bad-checksum.current",
                CurrentError::ChecksumMismatch {
                    stored: 0,
                    computed: softshell_core::crc32c::crc32c(body),
                },
            ),
            ("invalid-crlf.current", CurrentError::FirstLine),
            ("invalid-empty.current", CurrentError::FirstLine),
            ("invalid-first-line.current", CurrentError::FirstLine),
            ("invalid-manifest-name.current", CurrentError::ManifestName),
            ("invalid-too-long.current", CurrentError::Layout),
            ("invalid-two-lines.current", CurrentError::Layout),
            (
                "invalid-uppercase-checksum.current",
                CurrentError::ChecksumLine,
            ),
            (
                "invalid-version-2.current",
                CurrentError::UnsupportedVersion { found: 2 },
            ),
        ];
        assert_eq!(cases.len(), seeds("current_file").len() - 4);
        for (name, expected) in cases {
            assert_eq!(
                decode_current(&seed("current_file", name)),
                Err(expected),
                "{name}"
            );
        }
    }

    #[test]
    fn current_file_reads_past_129_bytes_agree_with_decoding() {
        let good = seed("current_file", "manifest-2.current");
        let long = [good.as_slice(), &[b'x'; 200]].concat();
        let long_line = [&[b's'; 300][..], b"\n"].concat();
        for input in [long, long_line] {
            assert_eq!(current_file_target(&input), Ok(()), "{} bytes", input.len());
        }
    }

    #[test]
    fn current_file_reads_that_disagree_are_reported() {
        let current = |err| StorageError::Corruption {
            file: Path::new(SMALL_FILE_DIR).join(CURRENT_FILE),
            offset: 0,
            detail: CorruptionDetail::Current(err),
        };
        assert_eq!(check_current_reads(Ok(2), &Ok(2)), Ok(()));
        assert_eq!(
            check_current_reads(
                Err(CurrentError::Layout),
                &Err(current(CurrentError::Layout))
            ),
            Ok(())
        );
        assert_eq!(
            check_current_reads(Ok(2), &Ok(3)),
            Err(
                "`CURRENT` read from a folder gives manifest 3, but decoded whole gives manifest 2"
                    .to_owned()
            )
        );
        let first_line = || current(CurrentError::FirstLine);
        assert_eq!(
            check_current_reads(Err(CurrentError::Layout), &Err(first_line())),
            Err(format!(
                "`CURRENT` read from a folder gives \"{}\", but decoded whole gives \"{}\"",
                first_line(),
                CurrentError::Layout
            ))
        );
        assert_eq!(
            check_current_reads(Ok(2), &Err(first_line())),
            Err(format!(
                "`CURRENT` read from a folder gives \"{}\", but decoded whole gives manifest 2",
                first_line()
            ))
        );
    }

    #[test]
    fn identity_file_seeds_decode_as_their_names_say() {
        for (name, id) in [
            ("largest.identity", "7ZZZZZZZZZZZZZZZZZZZZZZZZZ"),
            ("typical.identity", "01JXFAAKGHF8YSRATFC20X5RX4"),
            ("zero.identity", "00000000000000000000000000"),
        ] {
            let decoded = decode_identity(&seed("identity_file", name));
            assert_eq!(
                decoded.map(|id| id.to_string()),
                Ok(id.to_owned()),
                "{name}"
            );
        }
        assert_eq!(valid_seeds("identity_file").len(), 3);
        let malformed = |available| {
            CorruptionDetail::MalformedFile(CoreError::UnexpectedEnd {
                offset: 0,
                needed: 4,
                available,
            })
        };
        let cases = [
            (
                "invalid-bad-checksum.identity",
                CorruptionDetail::BadChecksum,
            ),
            (
                "invalid-bad-magic.identity",
                CorruptionDetail::BadMagic {
                    format: Format::Identity,
                },
            ),
            ("invalid-empty.identity", malformed(0)),
            (
                "invalid-flipped-id-byte.identity",
                CorruptionDetail::BadChecksum,
            ),
            (
                "invalid-long.identity",
                CorruptionDetail::MalformedFile(CoreError::TrailingBytes {
                    offset: 28,
                    count: 1,
                }),
            ),
            (
                "invalid-short.identity",
                CorruptionDetail::MalformedFile(CoreError::UnexpectedEnd {
                    offset: 24,
                    needed: 4,
                    available: 3,
                }),
            ),
            (
                "invalid-version-2.identity",
                CorruptionDetail::UnsupportedVersion {
                    format: Format::Identity,
                    found: 2,
                },
            ),
        ];
        assert_eq!(cases.len(), seeds("identity_file").len() - 3);
        for (name, expected) in cases {
            assert_eq!(
                decode_identity(&seed("identity_file", name)),
                Err(expected),
                "{name}"
            );
        }
    }

    #[test]
    fn identity_file_reads_past_64_bytes_agree_with_decoding() {
        let good = seed("identity_file", "typical.identity");
        let long = [good.as_slice(), &[0; 80]].concat();
        assert!(matches!(
            decode_identity(&long),
            Err(CorruptionDetail::MalformedFile(_))
        ));
        assert_eq!(identity_file_target(&long), Ok(()));
    }

    #[test]
    fn identity_file_reads_that_disagree_are_reported() {
        let identity = |detail| StorageError::Corruption {
            file: Path::new(SMALL_FILE_DIR).join(IDENTITY_FILE),
            offset: 0,
            detail,
        };
        let a = Id::from_u128(1);
        let b = Id::from_u128(2);
        assert_eq!(check_identity_reads(&Ok(a), &Ok(a)), Ok(()));
        assert_eq!(
            check_identity_reads(
                &Err(CorruptionDetail::MalformedFile(CoreError::TrailingBytes {
                    offset: 28,
                    count: 72
                })),
                &Err(identity(CorruptionDetail::MalformedFile(
                    CoreError::TrailingBytes {
                        offset: 28,
                        count: 36
                    }
                )))
            ),
            Ok(())
        );
        assert_eq!(
            check_identity_reads(&Ok(a), &Ok(b)),
            Err(format!(
                "`IDENTITY` read from a folder gives ID {b}, but decoded whole gives ID {a}"
            ))
        );
        let bad_magic = || {
            identity(CorruptionDetail::BadMagic {
                format: Format::Identity,
            })
        };
        assert_eq!(
            check_identity_reads(&Err(CorruptionDetail::BadChecksum), &Err(bad_magic())),
            Err(format!(
                "`IDENTITY` read from a folder gives \"{}\", but decoded whole gives \"{}\"",
                bad_magic(),
                CorruptionDetail::BadChecksum
            ))
        );
        assert_eq!(
            check_identity_reads(&Ok(a), &Err(bad_magic())),
            Err(format!(
                "`IDENTITY` read from a folder gives \"{}\", but decoded whole gives ID {a}",
                bad_magic()
            ))
        );
    }
}
