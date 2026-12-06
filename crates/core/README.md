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

Version 0.2.0 is the first version with code, and its API will change before 1.0. It has every
module the crate's design plans: the checked byte readers and writers, varints, errors, and limits
(roadmap task M0.2); CRC-32C, hashes, and a seeded random number generator (M0.3); and IDs, time,
logging, metrics, the command-line parser, and the property-test harness (M0.4). Version 0.1.0 is an
empty placeholder that held this name on crates.io. The
[changelog](https://github.com/jabbott-iii/softshellDB/blob/main/CHANGELOG.md) lists what each
version contains, and the
[roadmap](https://github.com/jabbott-iii/softshellDB/blob/main/docs/roadmap.md) tracks the work.

## Usage

Until `softshelldb` has code, you can try this crate on its own. Add it to `Cargo.toml`:

```toml
[dependencies]
softshell-core = "0.2.0"
```

Decoding a length-prefixed string under the default limits:

```rust
use softshell_core::bytes::{ByteReader, ByteWriter};
use softshell_core::error::CoreError;
use softshell_core::limits::Limits;
use softshell_core::varint;

fn main() -> Result<(), CoreError> {
    let mut w = ByteWriter::new();
    varint::write_len(&mut w, 5);
    w.write_bytes(b"hello");
    let bytes = w.into_vec();

    let limits = Limits::default();
    let mut r = ByteReader::new(&bytes);
    let len = varint::read_len(&mut r, limits.max_string_bytes)?;
    assert_eq!(r.read_bytes(len)?, b"hello");
    r.finish()?;

    // Truncated input is an error that names the offset, never a panic.
    let mut r = ByteReader::new(&[0x05, b'h', b'i']);
    assert_eq!(
        varint::read_len(&mut r, limits.max_string_bytes),
        Err(CoreError::UnexpectedEnd { offset: 1, needed: 5, available: 2 }),
    );
    Ok(())
}
```

- No `ByteReader` method and no `read_*` function in `varint` panics or allocates, whatever the
  input.
- Check every size read from the input before it sizes an allocation: read it with
  `varint::read_len`, `varint::read_count`, or `varint::read_at_most`.
- `Limits` may gain fields in any release, so start from `Limits::default()` and change the fields
  you need.
- `testing::check` and `testing::check_sized` panic when a property fails, so call them only from
  tests.

"Using it safely" in the API reference lists the rest.

## Documentation

- The API reference: [docs.rs/softshell-core](https://docs.rs/softshell-core)
- The design: [`docs/subsystems/core.md`](https://github.com/jabbott-iii/softshellDB/blob/main/docs/subsystems/core.md)
- The project and its roadmap: [softshellDB on GitHub](https://github.com/jabbott-iii/softshellDB)

## License

Licensed under the Apache License, Version 2.0. See
[`LICENSE`](https://github.com/jabbott-iii/softshellDB/blob/main/crates/core/LICENSE) and
[`NOTICE`](https://github.com/jabbott-iii/softshellDB/blob/main/crates/core/NOTICE).
