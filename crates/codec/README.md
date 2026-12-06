# softshell-codec

`softshell-codec` holds the byte and text formats that softshellDB reads and writes. Today that is
the `Value` model, JSON, JSONC, SDOC (the binary encoding of stored documents), keycode (keys whose
byte order is their value order), SLZ (the block compression of SST files), record framing (the
checksummed fragments of the write-ahead log and the manifest), and conversions between Rust types
and `Value`.

It is part of [softshellDB](https://github.com/jabbott-iii/softshellDB), an embedded NoSQL database
engine in Rust for key-value, document, and graph data, built with no third-party crates and no
`unsafe` code. Applications won't use this crate directly. They will depend on
[`softshelldb`](https://crates.io/crates/softshelldb), which builds on it and re-exports what
callers need.

## Status

Version 0.2.0 is the first version with code, and its API will change before 1.0. It has the `Value`
model, with one order across every type, and the JSON and JSONC parsers and writers, with extended
JSON for IDs, timestamps, bytes, and non-finite floats (roadmap task M0.5); SDOC, with one encoding
per value and a reader for one top-level field (M2.1); keycode, which encodes a tuple of values,
each ascending or descending, so that the keys sort as the tuples do (M2.2); SLZ, an LZ77
compression format whose decoder checks the decompressed length against a limit before it allocates
(M2.3); and record framing, which writes log records as checksummed fragments in 32 KiB blocks and
tells a torn tail, left by a crash, apart from corruption (M2.4). It also has the `ToValue` and
`FromValue` traits and the `record!` macro, which convert a plain struct to an object and back with
no serde, and name the field that didn't convert (M2.5). Version 0.1.0 is an empty placeholder that
held this name on crates.io. The
[changelog](https://github.com/jabbott-iii/softshellDB/blob/main/CHANGELOG.md) lists what each
version contains, and the
[roadmap](https://github.com/jabbott-iii/softshellDB/blob/main/docs/roadmap.md) tracks the work.

## Usage

Until `softshelldb` has code, you can try this crate on its own. Add it to `Cargo.toml`, with
`softshell-core` for `Limits` and `Id`:

```toml
[dependencies]
softshell-codec = "0.2.0"
softshell-core = "0.2.0"
```

Reading a document with an ID in it, writing it back, and storing it as SDOC:

```rust
use softshell_codec::value::{Value, value};
use softshell_codec::{json, sdoc};
use softshell_core::id::Id;
use softshell_core::limits::Limits;

fn main() -> Result<(), Box<dyn std::error::Error>> {
    let text = r#"{"_id": {"$id": "01ARZ3NDEKTSV4RRFFQ69G5FAV"}, "tags": ["ocean"], "depth": 2.5}"#;
    let doc: Value = json::parse(text, Limits::default())?;

    let id: Id = "01ARZ3NDEKTSV4RRFFQ69G5FAV".parse()?;
    assert!(doc.identical(&value!({ "_id": id, "tags": ["ocean"], "depth": 2.5 })));
    assert_eq!(
        json::to_string_compact(&doc),
        r#"{"_id":{"$id":"01ARZ3NDEKTSV4RRFFQ69G5FAV"},"tags":["ocean"],"depth":2.5}"#,
    );

    // SDOC is the form a document is stored in: one encoding per value.
    let stored = sdoc::encode(&doc);
    assert!(sdoc::decode(&stored, Limits::default())?.identical(&doc));

    // Hostile text is an error with a position, never a panic.
    let err = json::parse("[1, 2", Limits::default()).unwrap_err();
    assert_eq!((err.line(), err.column()), (1, 6));
    Ok(())
}
```

- The parsers and decoders check every size against the `Limits` they are given before they
  allocate, and never panic on any input. They recurse once per level of nesting, so keep
  `max_depth` at its default of 64 unless the thread's stack is known to be large enough.
- `==`, `Ord`, and `Hash` on `Value` follow the value order, not the variant: `Int(5) ==
  Float(5.0)`. Compare with `Value::identical` to tell variants apart.
- `FromValue` reads only the variant a type writes, so an `i64` doesn't read `Float(5.0)`.

"Using it safely" in the API reference lists the rest.

## Documentation

- The API reference: [docs.rs/softshell-codec](https://docs.rs/softshell-codec)
- The design: [`docs/subsystems/codec.md`](https://github.com/jabbott-iii/softshellDB/blob/main/docs/subsystems/codec.md)
- The project and its roadmap: [softshellDB on GitHub](https://github.com/jabbott-iii/softshellDB)

## License

Licensed under the Apache License, Version 2.0. See
[`LICENSE`](https://github.com/jabbott-iii/softshellDB/blob/main/crates/codec/LICENSE) and
[`NOTICE`](https://github.com/jabbott-iii/softshellDB/blob/main/crates/codec/NOTICE).
