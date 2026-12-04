# softshell-core

`softshell-core` is the foundation that every other softshellDB crate builds on: checked byte
readers, variable-length integers (varints), the limits every decoder obeys, checksums, hashes,
seeded random numbers, time-ordered IDs, time, logging, metrics, a command-line parser, and a
property-test harness.

It is part of [softshellDB](https://github.com/jabbott-iii/softshellDB), an embedded NoSQL database
engine in Rust for key-value, document, and graph data, built with no third-party crates and no
`unsafe` code. Applications won't use this crate directly. They will depend on
[`softshelldb`](https://crates.io/crates/softshelldb), which builds on it and re-exports what
callers need.

## Status

Version 0.1.0 is an empty placeholder that holds this name on crates.io. It contains no code.
The repository is ahead of it: it has the checked byte readers and writers, varints, errors, and
limits (roadmap task M0.2); CRC-32C, hashes, and a seeded random number generator (M0.3); and
IDs, time, logging, metrics, the command-line parser, and the property-test harness (M0.4). A
later version will be the first published with code. The
[roadmap](https://github.com/jabbott-iii/softshellDB/blob/main/docs/roadmap.md) tracks the work.

## Usage

Nothing to use yet: don't depend on version 0.1.0.

## Documentation

- The API reference: [docs.rs/softshell-core](https://docs.rs/softshell-core)
- The design: [`docs/subsystems/core.md`](https://github.com/jabbott-iii/softshellDB/blob/main/docs/subsystems/core.md)
- The project and its roadmap: [softshellDB on GitHub](https://github.com/jabbott-iii/softshellDB)

## License

Licensed under the Apache License, Version 2.0. See
[`LICENSE`](https://github.com/jabbott-iii/softshellDB/blob/main/crates/core/LICENSE) and
[`NOTICE`](https://github.com/jabbott-iii/softshellDB/blob/main/crates/core/NOTICE).
