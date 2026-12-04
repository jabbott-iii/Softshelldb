# softshell-codec

`softshell-codec` holds the byte and text formats that softshellDB reads and writes. Today that is
the `Value` model, JSON, and JSONC. SDOC documents, keycode (keys whose byte order is their value
order), SLZ block compression, record framing, and conversions between Rust types and `Value` are
planned.

It is part of [softshellDB](https://github.com/jabbott-iii/softshellDB), an embedded NoSQL database
engine in Rust for key-value, document, and graph data, built with no third-party crates and no
`unsafe` code. Applications won't use this crate directly. They will depend on
[`softshelldb`](https://crates.io/crates/softshelldb), which builds on it and re-exports what
callers need.

## Status

Version 0.1.0 is an empty placeholder that holds this name on crates.io. It contains no code.
The repository is ahead of it: it has the `Value` model, with one order across every type, and
the JSON and JSONC parsers and writers, with extended JSON for IDs, timestamps, bytes, and
non-finite floats (roadmap task M0.5). Roadmap tasks M2.1–M2.5 will build the binary formats and
the conversions, and a later version will be the first published with code. The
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
