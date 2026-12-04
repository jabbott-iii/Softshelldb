//! A crate that builds, lints, and tests cleanly, but has no license
//! header and does not forbid `unsafe` code in its root.

/// One more than `n`, or `None` past `u32::MAX`.
pub fn next(n: u32) -> Option<u32> {
    n.checked_add(1)
}
