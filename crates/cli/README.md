# softshell-cli

`softshell-cli` will build `softshell`, the softshellDB command-line tool. It will check, dump, and
report statistics on a database, run an interactive shell, and import and export collections.

It is part of [softshellDB](https://github.com/jabbott-iii/softshellDB), an embedded NoSQL database
engine in Rust for key-value, document, and graph data, built with no third-party crates and no
`unsafe` code. It is a program, not a library: it will reach databases through
[`softshelldb`](https://crates.io/crates/softshelldb).

## Status

Versions 0.1.0 and 0.2.0 are empty: they hold this name on crates.io and contain no code. Roadmap
tasks M4.6, M6.7, and M7.5 will build it, and a later version will be the first with code. The
[changelog](https://github.com/jabbott-iii/softshellDB/blob/main/CHANGELOG.md) lists what each
version contains, and the
[roadmap](https://github.com/jabbott-iii/softshellDB/blob/main/docs/roadmap.md) tracks the work.

## Usage

Nothing to install yet. Once it ships, `cargo install softshell-cli` will install the `softshell`
command. The crate named `softshell` is an unrelated project.

## Documentation

- The design: [`docs/subsystems/cli-and-tools.md`](https://github.com/jabbott-iii/softshellDB/blob/main/docs/subsystems/cli-and-tools.md)
- The project and its roadmap: [softshellDB on GitHub](https://github.com/jabbott-iii/softshellDB)

## License

Licensed under the Apache License, Version 2.0. See
[`LICENSE`](https://github.com/jabbott-iii/softshellDB/blob/main/crates/cli/LICENSE) and
[`NOTICE`](https://github.com/jabbott-iii/softshellDB/blob/main/crates/cli/NOTICE).
