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

use softshell_codec::json::{self, JsonError, JsonErrorKind};
use softshell_codec::jsonc;
use softshell_codec::value::Value;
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
pub(crate) static TARGETS: [Target; 2] = [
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
        assert_eq!(names, ["json", "jsonc"]);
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
}
