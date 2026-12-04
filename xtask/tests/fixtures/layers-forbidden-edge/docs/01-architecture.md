# Architecture

## Dependency matrix

| Package | Directory | May depend on |
| :- | :- | :- |
| `fixture-core` | `crates/core` | — |
| `fixture-codec` | `crates/codec` | `core` |
| `fixture-txn` | `crates/txn` | `core` |
