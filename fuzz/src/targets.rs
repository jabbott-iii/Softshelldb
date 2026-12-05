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

use softshell_codec::framing::{
    self, BLOCK_BYTES, FilePosition, FramingError, FramingErrorKind, RecordTooLarge,
};
use softshell_codec::json::{self, JsonError, JsonErrorKind};
use softshell_codec::jsonc;
use softshell_codec::keycode::{self, KeyPart, KeycodeError, KeycodeErrorKind, Order};
use softshell_codec::sdoc::{self, SdocError, SdocErrorKind};
use softshell_codec::slz::{self, SlzError, SlzErrorKind};
use softshell_codec::value::{Object, Value};
use softshell_core::clock::Timestamp;
use softshell_core::id::Id;
use softshell_core::limits::Limits;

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
pub(crate) static TARGETS: [Target; 6] = [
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

#[cfg(test)]
mod tests {
    use std::path::Path;

    use softshell_codec::value::Object;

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
            ["json", "jsonc", "sdoc", "keycode", "slz", "framing"]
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
}
