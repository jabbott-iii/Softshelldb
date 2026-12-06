# softshell-txn

`softshell-txn` will provide softshellDB's keyspaces, snapshot reads, and serializable write
transactions over its storage engine.

It is part of [softshellDB](https://github.com/jabbott-iii/softshellDB), an embedded NoSQL database
engine in Rust for key-value, document, and graph data, built with no third-party crates and no
`unsafe` code. Applications won't use this crate directly. They will depend on
[`softshelldb`](https://crates.io/crates/softshelldb), which builds on it and re-exports what
callers need.

## Status

Versions 0.1.0 and 0.2.0 are empty: they hold this name on crates.io and contain no code. Roadmap
tasks M5.1–M5.3 will build it, and a later version will be the first with code. The
[changelog](https://github.com/jabbott-iii/softshellDB/blob/main/CHANGELOG.md) lists what each
version contains, and the
[roadmap](https://github.com/jabbott-iii/softshellDB/blob/main/docs/roadmap.md) tracks the work.

## Usage

Nothing to use yet: don't depend on this crate before a version with code.

## Documentation

- The API reference: [docs.rs/softshell-txn](https://docs.rs/softshell-txn)
- The design: [`docs/subsystems/transactions.md`](https://github.com/jabbott-iii/softshellDB/blob/main/docs/subsystems/transactions.md)
- The project and its roadmap: [softshellDB on GitHub](https://github.com/jabbott-iii/softshellDB)

## License

Licensed under the Apache License, Version 2.0. See
[`LICENSE`](https://github.com/jabbott-iii/softshellDB/blob/main/crates/txn/LICENSE) and
[`NOTICE`](https://github.com/jabbott-iii/softshellDB/blob/main/crates/txn/NOTICE).
