# softshelldb

`softshelldb` will be the crate applications depend on. It will open databases, own the catalog of
keyspaces, collections, indexes, and graphs, and run one transaction across keys, documents with
their indexes, and graph edges.

It is part of [softshellDB](https://github.com/jabbott-iii/softshellDB), an embedded NoSQL database
engine in Rust for key-value, document, and graph data, built with no third-party crates and no
`unsafe` code. It builds on the other `softshell-*` crates and will re-export what callers need, so
an application depends on this crate alone.

## Status

Versions 0.1.0 and 0.2.0 are empty: they hold this name on crates.io and contain no code. Roadmap
tasks M5.4, M5.5, M6.6, and M7.4 will build it, and a later version will be the first with code. The
[changelog](https://github.com/jabbott-iii/softshellDB/blob/main/CHANGELOG.md) lists what each
version contains, and the
[roadmap](https://github.com/jabbott-iii/softshellDB/blob/main/docs/roadmap.md) tracks the work.

## Usage

Nothing to use yet: don't depend on this crate before a version with code.

## Documentation

- The API reference: [docs.rs/softshelldb](https://docs.rs/softshelldb)
- The design: [`docs/subsystems/facade.md`](https://github.com/jabbott-iii/softshellDB/blob/main/docs/subsystems/facade.md)
- The project and its roadmap: [softshellDB on GitHub](https://github.com/jabbott-iii/softshellDB)

## License

Licensed under the Apache License, Version 2.0. See
[`LICENSE`](https://github.com/jabbott-iii/softshellDB/blob/main/crates/softshelldb/LICENSE) and
[`NOTICE`](https://github.com/jabbott-iii/softshellDB/blob/main/crates/softshelldb/NOTICE).
