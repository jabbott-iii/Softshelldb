# softshell-platform

`softshell-platform` is the only softshellDB crate that touches files and the operating system. It
defines the `Vfs` trait (a virtual filesystem: the file operations the storage engine needs), whose
operations are specified to mean the same thing on Linux, macOS, and Windows. It has the trait;
`MemVfs`, which keeps files in memory; `FaultVfs`, which simulates crashes and I/O errors for
tests; and, on Linux, `OsVfs` over the real filesystem and `OsEntropy`, OS-seeded randomness for
IDs. macOS and Windows support for `OsVfs` and `OsEntropy` is planned.

It is part of [softshellDB](https://github.com/jabbott-iii/softshellDB), an embedded NoSQL database
engine in Rust for key-value, document, and graph data, built with no third-party crates and no
`unsafe` code. Applications won't use this crate directly. They will depend on
[`softshelldb`](https://crates.io/crates/softshelldb), which builds on it and re-exports what
callers need.

## Status

Version 0.2.0 is the first version with code, and its API will change before 1.0. It has the `Vfs`
trait, its file handles and errors, and `MemVfs` (roadmap task M1.1). On Linux, it also has `OsVfs`,
over the real filesystem, and `OsEntropy`, which reads `/dev/urandom` (M1.2). It also has
`FaultVfs`, which wraps another `Vfs`, simulates a power loss by keeping only what was synced, and
makes chosen calls fail (M1.5). Every implementation passes the same conformance suite. Roadmap
tasks M1.3 and M1.4 will bring `OsVfs` and `OsEntropy` to macOS and Windows. Version 0.1.0 is an
empty placeholder that held this name on crates.io. The
[changelog](https://github.com/jabbott-iii/softshellDB/blob/main/CHANGELOG.md) lists what each
version contains, and the
[roadmap](https://github.com/jabbott-iii/softshellDB/blob/main/docs/roadmap.md) tracks the work.

## Usage

Until `softshelldb` has code, you can try this crate on its own. Add it to `Cargo.toml`:

```toml
[dependencies]
softshell-platform = "0.2.0"
```

Writing a file, making it durable, and reading part of it back:

```rust
use std::path::Path;

use softshell_platform::mem::MemVfs;
use softshell_platform::vfs::Vfs;

fn main() -> Result<(), Box<dyn std::error::Error>> {
    let vfs = MemVfs::new();
    let dir = Path::new("db");
    vfs.create_dir_all(dir)?;

    let path = dir.join("000001.wal");
    let mut file = vfs.create_new(&path)?;
    file.append(b"hello, world")?;
    file.sync_data()?; // the bytes are durable
    vfs.sync_dir(dir)?; // and so is the new file's name

    let reader = vfs.open_read(&path)?;
    let mut buf = [0; 5];
    reader.read_exact_at(7, &mut buf)?;
    assert_eq!(&buf, b"world");
    Ok(())
}
```

- Appended bytes are durable only after `WritableFile::sync_data`, and a created or removed file
  only after `Vfs::sync_dir` on its directory.
- Never retry a failed sync. The OS may have dropped the data it was syncing, so a retry can
  succeed without it reaching the disk; stop writing instead.
- A `FileLock` is held until it is dropped, and it also excludes other handles in the same
  process.

"Using it safely" in the API reference lists the rest.

## Features

- `fault-injection`, off by default: compiles `FaultVfs` outside this crate's own tests, for crash
  tests and fuzz targets. Turn it on only in `[dev-dependencies]`, so no release build includes
  it.

## Platforms

In version 0.2.0, `OsVfs` and `OsEntropy` are compiled on Linux only, and the rest of the crate,
`FaultVfs` included, on every supported OS. The design, which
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
