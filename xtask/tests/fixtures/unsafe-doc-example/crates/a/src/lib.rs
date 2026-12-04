#![forbid(unsafe_code)]

//! Has `unsafe` code only in a doc example, which `cargo test` compiles
//! as a crate of its own, outside this crate's lints.
//!
//! ```
//! let word = "unsafe"; // a string and a comment: unsafe
//! let zero = unsafe { std::mem::zeroed::<u8>() };
//! assert_eq!((word, zero), ("unsafe", 0));
//! ```
