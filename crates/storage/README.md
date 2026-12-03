# softshell-storage

`softshell-storage` will be softshellDB's storage engine: a log-structured merge tree (LSM tree)
that keeps ordered byte keys and values on disk, with a write-ahead log, atomic write batches,
snapshots, and durable commits.

It is part of [softshellDB](https://github.com/jabbott-iii/softshellDB), an embedded NoSQL database
engine in Rust for key-value, document, and graph data, built with no third-party crates and no
`unsafe` code. Applications won't use this crate directly. They will depend on
[`softshelldb`](https://crates.io/crates/softshelldb), which builds on it and re-exports what
callers need.

## Status

Version 0.1.0 is an empty placeholder that holds this name on crates.io. It contains no code.
Roadmap milestones M3 and M4 will build it, and a later version will be the first with code. The
[roadmap](https://github.com/jabbott-iii/softshellDB/blob/main/docs/roadmap.md) tracks the work.

## Usage

Nothing to use yet: don't depend on version 0.1.0.

## Documentation

- The API reference: [docs.rs/softshell-storage](https://docs.rs/softshell-storage)
- The design: [`docs/subsystems/storage-engine.md`](https://github.com/jabbott-iii/softshellDB/blob/main/docs/subsystems/storage-engine.md)
- The project and its roadmap: [softshellDB on GitHub](https://github.com/jabbott-iii/softshellDB)

## License

Licensed under the Apache License, Version 2.0. See
[`LICENSE`](https://github.com/jabbott-iii/softshellDB/blob/main/crates/storage/LICENSE) and
[`NOTICE`](https://github.com/jabbott-iii/softshellDB/blob/main/crates/storage/NOTICE).
