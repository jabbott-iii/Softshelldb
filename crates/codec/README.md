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

Version 0.1.0 is an empty placeholder that holds this name on crates.io. It contains no code.
The repository is ahead of it: it has the `Value` model, with one order across every type, and
the JSON and JSONC parsers and writers, with extended JSON for IDs, timestamps, bytes, and
non-finite floats (roadmap task M0.5), SDOC, with one encoding per value and a reader for one
top-level field (M2.1), keycode, which encodes a tuple of values, each ascending or descending, so
that the keys sort as the tuples do (M2.2), SLZ, an LZ77 compression format whose decoder checks
the decompressed length against a limit before it allocates (M2.3), and record framing, which
writes log records as checksummed fragments in 32 KiB blocks and tells a torn tail, left by a
crash, apart from corruption (M2.4). It also has the `ToValue` and `FromValue` traits and the
`record!` macro, which convert a plain struct to an object and back with no serde, and name the
field that didn't convert (M2.5). A later version will be the first published with code. The
[roadmap](https://github.com/jabbott-iii/softshellDB/blob/main/docs/roadmap.md) tracks the work.

## Usage

Nothing to use yet: don't depend on version 0.1.0.

## Documentation

- The API reference: [docs.rs/softshell-codec](https://docs.rs/softshell-codec)
- The design: [`docs/subsystems/codec.md`](https://github.com/jabbott-iii/softshellDB/blob/main/docs/subsystems/codec.md)
- The project and its roadmap: [softshellDB on GitHub](https://github.com/jabbott-iii/softshellDB)

## License

Licensed under the Apache License, Version 2.0. See
[`LICENSE`](https://github.com/jabbott-iii/softshellDB/blob/main/crates/codec/LICENSE) and
[`NOTICE`](https://github.com/jabbott-iii/softshellDB/blob/main/crates/codec/NOTICE).
