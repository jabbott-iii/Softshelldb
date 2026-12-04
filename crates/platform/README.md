# softshell-platform

`softshell-platform` is the only softshellDB crate that touches files and the operating system. It
defines the `Vfs` trait (a virtual filesystem: the file operations the storage engine needs), whose
operations are specified to mean the same thing on Linux, macOS, and Windows. It has the trait;
`MemVfs`, which keeps files in memory; and, on Linux, `OsVfs` over the real filesystem and
`OsEntropy`, OS-seeded randomness for IDs. macOS and Windows support, and an implementation with
injected faults, are planned.

It is part of [softshellDB](https://github.com/jabbott-iii/softshellDB), an embedded NoSQL database
engine in Rust for key-value, document, and graph data, built with no third-party crates and no
`unsafe` code. Applications won't use this crate directly. They will depend on
[`softshelldb`](https://crates.io/crates/softshelldb), which builds on it and re-exports what
callers need.

## Status

Version 0.1.0 is an empty placeholder that holds this name on crates.io. It contains no code.
The repository is ahead of it: it has the `Vfs` trait, its file handles and errors, `MemVfs`, and
a conformance suite that every implementation must pass (roadmap task M1.1). On Linux, it also has
`OsVfs`, which passes that suite on the real filesystem, and `OsEntropy`, which reads
`/dev/urandom` (M1.2). Roadmap tasks M1.3 and M1.4 will bring both to macOS and Windows, M1.5 will
build `FaultVfs`, and a later version will be the first published with code. The
[roadmap](https://github.com/jabbott-iii/softshellDB/blob/main/docs/roadmap.md) tracks the work.

## Usage

Nothing to use yet: don't depend on version 0.1.0.

## Platforms

In the repository today, `OsVfs` and `OsEntropy` are compiled on Linux only, and the rest of the
crate on every supported OS. The design, which
[`docs/03-platforms.md`](https://github.com/jabbott-iii/softshellDB/blob/main/docs/03-platforms.md)
specifies, gives each operation the same meaning on Linux, macOS, and Windows.

## Documentation

- The API reference: [docs.rs/softshell-platform](https://docs.rs/softshell-platform)
- The design: [`docs/subsystems/platform.md`](https://github.com/jabbott-iii/softshellDB/blob/main/docs/subsystems/platform.md)
- The project and its roadmap: [softshellDB on GitHub](https://github.com/jabbott-iii/softshellDB)

## License

Licensed under the Apache License, Version 2.0. See
[`LICENSE`](https://github.com/jabbott-iii/softshellDB/blob/main/crates/platform/LICENSE) and
[`NOTICE`](https://github.com/jabbott-iii/softshellDB/blob/main/crates/platform/NOTICE).
