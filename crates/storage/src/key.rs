// Copyright 2026 Joseph Anthony Abbott III
//
// Licensed under the Apache License, Version 2.0 (the "License");
// you may not use this file except in compliance with the License.
// You may obtain a copy of the License at
//
//     http://www.apache.org/licenses/LICENSE-2.0
//
// Unless required by applicable law or agreed to in writing, software
// distributed under the License is distributed on an "AS IS" BASIS,
// WITHOUT WARRANTIES OR CONDITIONS OF ANY KIND, either express or implied.
// See the License for the specific language governing permissions and
// limitations under the License.

//! Sequence numbers, value kinds, and internal keys: how the engine tells
//! the versions of one user key apart.
//!
//! Every operation that commits gets a [`Sequence`], in commit order. The
//! engine never overwrites a key in place: each put or delete adds a
//! version, an [`InternalKey`] that is the user key followed by an 8-byte
//! trailer holding the sequence number and the [`ValueKind`]. A delete
//! adds a tombstone, a version that says the key is gone as of its
//! sequence number. Internal keys sort by user key, then newest version
//! first, so a read at a snapshot finds the version it needs first.

use std::cmp::Ordering;
use std::fmt;

/// The size of an internal key's trailer.
pub(crate) const TRAILER_BYTES: usize = 8;

/// The trailer of the version numbered `sequence`, of `kind`: the
/// big-endian bitwise NOT of `(sequence << 8) | kind`.
pub(crate) const fn trailer(sequence: Sequence, kind: ValueKind) -> [u8; TRAILER_BYTES] {
    // `Sequence` holds at most 56 bits, so the shift loses none.
    (!((sequence.get() << 8) | kind.to_byte() as u64)).to_be_bytes()
}

/// Compares two encoded internal keys as [`InternalKey`]'s order does: by
/// user key, bytewise, then by trailer, so newer versions come first.
///
/// Bytes shorter than a trailer aren't internal keys; they compare bytewise
/// against each other and before every internal key, which keeps the order
/// total. Callers check keys with [`InternalKey::decode`] first.
pub(crate) fn compare_encoded(a: &[u8], b: &[u8]) -> Ordering {
    match (split_encoded(a), split_encoded(b)) {
        (Some((a_key, a_trailer)), Some((b_key, b_trailer))) => {
            a_key.cmp(b_key).then_with(|| a_trailer.cmp(b_trailer))
        }
        (None, None) => a.cmp(b),
        (None, Some(_)) => Ordering::Less,
        (Some(_), None) => Ordering::Greater,
    }
}

/// The user key and the trailer of an encoded internal key, or `None` when
/// the bytes are shorter than a trailer.
fn split_encoded(bytes: &[u8]) -> Option<(&[u8], &[u8; TRAILER_BYTES])> {
    bytes.split_last_chunk()
}

/// The kind of an encoded internal key, or `None` when the bytes aren't
/// one: shorter than a trailer, or with an unknown kind.
pub(crate) fn kind_of(bytes: &[u8]) -> Option<ValueKind> {
    let (_, &[.., low]) = split_encoded(bytes)?;
    ValueKind::from_byte(!low)
}

/// The user key of an encoded internal key: every byte but the trailer.
/// Bytes shorter than a trailer are returned whole.
pub(crate) fn user_key_of(bytes: &[u8]) -> &[u8] {
    split_encoded(bytes).map_or(bytes, |(user_key, _)| user_key)
}

/// A position in commit order: the number the commit step gives each
/// operation, one after another.
///
/// Sequence numbers have 56 bits, because an internal key's trailer keeps
/// the other 8 for the [`ValueKind`]. [`Sequence::ZERO`] comes before
/// every operation, so a snapshot at it sees nothing; the first operation
/// gets 1.
///
/// ```
/// use softshell_storage::key::Sequence;
///
/// let first = Sequence::new(1).ok_or("out of range")?;
/// assert_eq!(first.checked_add(2).map(Sequence::get), Some(3));
/// assert_eq!(Sequence::MAX.checked_add(1), None);
/// assert_eq!(Sequence::new(1 << 56), None);
/// # Ok::<(), &str>(())
/// ```
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct Sequence(u64);

impl Sequence {
    /// The position before every operation. No operation has it.
    pub const ZERO: Self = Self(0);

    /// The largest sequence number, 2^56 − 1.
    pub const MAX: Self = Self((1 << 56) - 1);

    /// The sequence number `value`, or `None` past [`Sequence::MAX`].
    #[must_use]
    pub const fn new(value: u64) -> Option<Self> {
        if value <= Self::MAX.0 {
            Some(Self(value))
        } else {
            None
        }
    }

    /// The number.
    #[must_use]
    pub const fn get(self) -> u64 {
        self.0
    }

    /// The sequence number `n` after this one, or `None` past
    /// [`Sequence::MAX`].
    #[must_use]
    pub const fn checked_add(self, n: u64) -> Option<Self> {
        match self.0.checked_add(n) {
            Some(value) => Self::new(value),
            None => None,
        }
    }
}

impl fmt::Display for Sequence {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}", self.0)
    }
}

/// What a version of a key holds: a value, or the tombstone of a delete.
///
/// The discriminant is the byte the WAL and an internal key's trailer
/// store.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum ValueKind {
    /// A tombstone: the key is gone as of this version.
    Delete = 0,
    /// A value.
    Put = 1,
}

impl ValueKind {
    /// The byte that stores this kind.
    #[must_use]
    pub const fn to_byte(self) -> u8 {
        self as u8
    }

    /// The kind that `byte` stores, or `None` for any byte but 0 and 1.
    #[must_use]
    pub const fn from_byte(byte: u8) -> Option<Self> {
        match byte {
            0 => Some(Self::Delete),
            1 => Some(Self::Put),
            _ => None,
        }
    }
}

/// One version of a user key: the key's bytes followed by an 8-byte
/// trailer, the big-endian bitwise NOT of `(sequence << 8) | kind`.
///
/// Internal keys compare by user key first, bytewise, then by trailer,
/// and inverting the trailer puts the newest version of a user key first.
/// Comparing whole internal keys bytewise would not do: the trailer of
/// `"a"` could sort after `"ab"`.
///
/// ```
/// use softshell_storage::key::{InternalKey, Sequence, ValueKind};
///
/// let seq = |n| Sequence::new(n).ok_or("out of range");
/// let old = InternalKey::new(b"a", seq(5)?, ValueKind::Put);
/// let new = InternalKey::new(b"a", seq(9)?, ValueKind::Delete);
/// let next = InternalKey::new(b"ab", seq(1)?, ValueKind::Put);
/// assert!(new < old && old < next);
/// assert_eq!(new.user_key(), b"a");
/// assert_eq!(new.sequence(), seq(9)?);
/// assert_eq!(new.kind(), ValueKind::Delete);
/// assert_eq!(old.as_bytes(), [b'a', 0xFF, 0xFF, 0xFF, 0xFF, 0xFF, 0xFF, 0xFA, 0xFE]);
/// # Ok::<(), &str>(())
/// ```
#[derive(Clone, PartialEq, Eq, Hash)]
pub struct InternalKey {
    /// The user key, then the trailer.
    bytes: Vec<u8>,
}

impl InternalKey {
    /// The version of `user_key` that the operation numbered `sequence`
    /// wrote, of `kind`.
    #[must_use]
    pub fn new(user_key: &[u8], sequence: Sequence, kind: ValueKind) -> Self {
        let mut bytes = Vec::with_capacity(user_key.len().saturating_add(TRAILER_BYTES));
        bytes.extend_from_slice(user_key);
        bytes.extend_from_slice(&trailer(sequence, kind));
        Self { bytes }
    }

    /// Reads an internal key back from its encoding, as
    /// [`as_bytes`](Self::as_bytes) gives it: a user key, then an 8-byte
    /// trailer whose low byte, inverted, is a [`ValueKind`].
    ///
    /// Returns `None` for bytes shorter than the trailer, or a trailer of
    /// any other kind. Every 56-bit sequence number is accepted.
    ///
    /// ```
    /// use softshell_storage::key::{InternalKey, Sequence, ValueKind};
    ///
    /// let key = InternalKey::new(b"tide", Sequence::MAX, ValueKind::Delete);
    /// assert_eq!(InternalKey::decode(key.as_bytes()), Some(key));
    /// assert_eq!(InternalKey::decode(b"short"), None);
    /// // A trailer whose inverted low byte is 2 names no kind.
    /// assert_eq!(InternalKey::decode(&[0xFF, 0xFF, 0xFF, 0xFF, 0xFF, 0xFF, 0xFF, 0xFD]), None);
    /// ```
    #[must_use]
    pub fn decode(bytes: &[u8]) -> Option<Self> {
        kind_of(bytes)?;
        Some(Self {
            bytes: bytes.to_vec(),
        })
    }

    /// The encoded key: the user key, then the trailer.
    #[must_use]
    pub fn as_bytes(&self) -> &[u8] {
        &self.bytes
    }

    /// The user key.
    #[must_use]
    pub fn user_key(&self) -> &[u8] {
        self.split().0
    }

    /// The sequence number of the operation that wrote this version.
    #[must_use]
    pub fn sequence(&self) -> Sequence {
        Sequence(!self.trailer() >> 8)
    }

    /// Whether this version holds a value or is a tombstone.
    #[must_use]
    pub fn kind(&self) -> ValueKind {
        // `new` stores only the bytes of `ValueKind`, and `decode` accepts
        // only those, so the low byte of the inverted trailer is 0 or 1.
        if (!self.trailer() & 0xFF) == u64::from(ValueKind::Put.to_byte()) {
            ValueKind::Put
        } else {
            ValueKind::Delete
        }
    }

    /// The trailer as a number.
    fn trailer(&self) -> u64 {
        u64::from_be_bytes(*self.split().1)
    }

    /// The user key and the trailer.
    fn split(&self) -> (&[u8], &[u8; TRAILER_BYTES]) {
        split_encoded(&self.bytes)
            .expect("`InternalKey::new` and `decode` always hold the 8-byte trailer")
    }
}

impl Ord for InternalKey {
    fn cmp(&self, other: &Self) -> Ordering {
        compare_encoded(&self.bytes, &other.bytes)
    }
}

impl PartialOrd for InternalKey {
    fn partial_cmp(&self, other: &Self) -> Option<Ordering> {
        Some(self.cmp(other))
    }
}

impl fmt::Debug for InternalKey {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("InternalKey")
            .field("user_key", &self.user_key().escape_ascii().to_string())
            .field("sequence", &self.sequence())
            .field("kind", &self.kind())
            .finish()
    }
}

#[cfg(test)]
mod tests {
    use softshell_core::rng::Pcg32;
    use softshell_core::testing::check;

    use super::*;

    fn seq(n: u64) -> Sequence {
        Sequence::new(n).unwrap()
    }

    #[test]
    fn sequence_numbers_have_56_bits() {
        assert_eq!(Sequence::MAX.get(), 72_057_594_037_927_935);
        assert_eq!(Sequence::new(0), Some(Sequence::ZERO));
        assert_eq!(Sequence::new((1 << 56) - 1), Some(Sequence::MAX));
        assert_eq!(Sequence::new(1 << 56), None);
        assert_eq!(Sequence::new(u64::MAX), None);
        assert_eq!(Sequence::default(), Sequence::ZERO);
    }

    #[test]
    fn checked_add_stops_at_the_largest_sequence_number() {
        assert_eq!(seq(1).checked_add(0), Some(seq(1)));
        assert_eq!(seq(1).checked_add(41), Some(seq(42)));
        assert_eq!(seq(1).checked_add((1 << 56) - 2), Some(Sequence::MAX));
        assert_eq!(seq(1).checked_add((1 << 56) - 1), None);
        assert_eq!(Sequence::MAX.checked_add(1), None);
        assert_eq!(seq(5).checked_add(u64::MAX), None);
    }

    #[test]
    fn sequence_numbers_display_as_numbers() {
        assert_eq!(Sequence::MAX.to_string(), "72057594037927935");
        assert_eq!(Sequence::ZERO.to_string(), "0");
    }

    #[test]
    fn value_kinds_are_the_bytes_0_and_1() {
        assert_eq!(ValueKind::Delete.to_byte(), 0);
        assert_eq!(ValueKind::Put.to_byte(), 1);
        for byte in 0..=u8::MAX {
            let expected = match byte {
                0 => Some(ValueKind::Delete),
                1 => Some(ValueKind::Put),
                _ => None,
            };
            assert_eq!(ValueKind::from_byte(byte), expected, "{byte}");
        }
    }

    #[test]
    fn the_trailer_is_the_inverted_sequence_and_kind() {
        let key = InternalKey::new(b"key", seq(0x0001_0203_0405_0607), ValueKind::Put);
        assert_eq!(
            key.as_bytes(),
            [
                b'k', b'e', b'y', 0xFE, 0xFD, 0xFC, 0xFB, 0xFA, 0xF9, 0xF8, 0xFE
            ]
        );
        let key = InternalKey::new(b"", Sequence::MAX, ValueKind::Delete);
        assert_eq!(key.as_bytes(), [0, 0, 0, 0, 0, 0, 0, 0xFF]);
        let key = InternalKey::new(b"", Sequence::ZERO, ValueKind::Put);
        assert_eq!(
            key.as_bytes(),
            [0xFF, 0xFF, 0xFF, 0xFF, 0xFF, 0xFF, 0xFF, 0xFE]
        );
    }

    #[test]
    fn an_internal_key_gives_back_its_parts() {
        for (user_key, sequence, kind) in [
            (&b""[..], Sequence::ZERO, ValueKind::Delete),
            (b"a", seq(1), ValueKind::Put),
            (b"\x00\xFF", Sequence::MAX, ValueKind::Put),
            (b"longer user key", seq(0xFF), ValueKind::Delete),
            (b"x", seq(0x100), ValueKind::Put),
        ] {
            let key = InternalKey::new(user_key, sequence, kind);
            assert_eq!(key.user_key(), user_key);
            assert_eq!(key.sequence(), sequence);
            assert_eq!(key.kind(), kind);
            assert_eq!(key.as_bytes().len(), user_key.len() + 8);
        }
    }

    #[test]
    fn newer_versions_of_a_key_sort_first() {
        let put = |n| InternalKey::new(b"k", seq(n), ValueKind::Put);
        let delete = |n| InternalKey::new(b"k", seq(n), ValueKind::Delete);
        assert!(put(9) < put(5));
        assert!(delete(9) < put(5));
        assert!(put(9) < delete(5));
        // The same sequence number with both kinds never happens, but the
        // order is still total: the put sorts first.
        assert!(put(7) < delete(7));
        assert!(InternalKey::new(b"k", Sequence::MAX, ValueKind::Put) < put(1));
        assert_eq!(put(3).cmp(&put(3)), Ordering::Equal);
    }

    #[test]
    fn user_keys_sort_bytewise_whatever_their_versions() {
        // The trailer of "a" begins with 0xFF, which would sort after "ab"
        // if the whole keys were compared bytewise.
        let a = InternalKey::new(b"a", seq(1), ValueKind::Put);
        let ab = InternalKey::new(b"ab", Sequence::MAX, ValueKind::Put);
        assert!(a.as_bytes() > ab.as_bytes());
        assert!(a < ab);
        let empty = InternalKey::new(b"", seq(1), ValueKind::Put);
        assert!(empty < a);
        let high = InternalKey::new(b"\xFF", seq(1), ValueKind::Put);
        assert!(ab < high);
    }

    /// A version with a short user key of the bytes 0–2, so that equal
    /// keys and keys that are prefixes of each other are common, and a
    /// sequence number of any magnitude.
    fn random_version(rng: &mut Pcg32) -> (Vec<u8>, Sequence, ValueKind) {
        let len = rng.range(0..3);
        let user_key = (0..len)
            .map(|_| u8::try_from(rng.range(0..3)).unwrap())
            .collect();
        let sequence = match rng.range(0..4) {
            0 => Sequence::ZERO,
            1 => Sequence::MAX,
            2 => seq(rng.range(1..4)),
            _ => seq(rng.next_u64() >> 8),
        };
        let kind = if rng.range(0..2) == 0 {
            ValueKind::Put
        } else {
            ValueKind::Delete
        };
        (user_key, sequence, kind)
    }

    #[test]
    fn order_is_user_key_then_newest_first() {
        check(
            "internal keys sort by user key, then by sequence and kind, newest first",
            2_000,
            |rng| (random_version(rng), random_version(rng)),
            |((a_key, a_seq, a_kind), (b_key, b_seq, b_kind))| {
                let a = InternalKey::new(a_key, *a_seq, *a_kind);
                let b = InternalKey::new(b_key, *b_seq, *b_kind);
                let expected = a_key
                    .cmp(b_key)
                    .then(b_seq.cmp(a_seq))
                    .then(b_kind.to_byte().cmp(&a_kind.to_byte()));
                if a.cmp(&b) != expected {
                    return Err(format!("{a:?} vs {b:?}: {:?}", a.cmp(&b)));
                }
                if (a == b) != (expected == Ordering::Equal) {
                    return Err(format!("{a:?} == {b:?} disagrees with the order"));
                }
                Ok(())
            },
        );
    }

    #[test]
    fn decode_reads_back_what_new_encodes() {
        check(
            "an internal key decodes from its bytes to itself",
            2_000,
            random_version,
            |(user_key, sequence, kind)| {
                let key = InternalKey::new(user_key, *sequence, *kind);
                match InternalKey::decode(key.as_bytes()) {
                    Some(decoded) if decoded == key && decoded.as_bytes() == key.as_bytes() => {
                        Ok(())
                    }
                    other => Err(format!("{key:?} decodes as {other:?}")),
                }
            },
        );
    }

    #[test]
    fn decode_refuses_bytes_shorter_than_a_trailer() {
        for len in 0..8 {
            assert_eq!(InternalKey::decode(&vec![0xFE; len]), None, "{len}");
        }
        // Eight bytes are a trailer with an empty user key.
        let key = InternalKey::decode(&[0xFF; 7].into_iter().chain([0xFE]).collect::<Vec<_>>());
        assert_eq!(
            key,
            Some(InternalKey::new(b"", Sequence::ZERO, ValueKind::Put))
        );
    }

    #[test]
    fn decode_refuses_every_kind_but_put_and_delete() {
        for low in 0..=u8::MAX {
            let mut bytes = b"k".to_vec();
            bytes.extend_from_slice(&[0xFF, 0xFF, 0xFF, 0xFF, 0xFF, 0xFF, 0xF8, low]);
            let decoded = InternalKey::decode(&bytes);
            match !low {
                0 => assert_eq!(
                    decoded,
                    Some(InternalKey::new(b"k", seq(7), ValueKind::Delete))
                ),
                1 => assert_eq!(
                    decoded,
                    Some(InternalKey::new(b"k", seq(7), ValueKind::Put))
                ),
                _ => assert_eq!(decoded, None, "{low:#04x}"),
            }
        }
    }

    #[test]
    fn encoded_keys_compare_as_internal_keys_do() {
        check(
            "compare_encoded agrees with InternalKey's order",
            2_000,
            |rng| (random_version(rng), random_version(rng)),
            |((a_key, a_seq, a_kind), (b_key, b_seq, b_kind))| {
                let a = InternalKey::new(a_key, *a_seq, *a_kind);
                let b = InternalKey::new(b_key, *b_seq, *b_kind);
                let encoded = compare_encoded(a.as_bytes(), b.as_bytes());
                if encoded == a.cmp(&b) {
                    Ok(())
                } else {
                    Err(format!("{a:?} vs {b:?}: {encoded:?}"))
                }
            },
        );
    }

    #[test]
    fn bytes_shorter_than_a_trailer_sort_first_and_bytewise() {
        let key = InternalKey::new(b"", Sequence::MAX, ValueKind::Put);
        assert_eq!(compare_encoded(b"zzzzzzz", key.as_bytes()), Ordering::Less);
        assert_eq!(compare_encoded(key.as_bytes(), b""), Ordering::Greater);
        assert_eq!(compare_encoded(b"a", b"b"), Ordering::Less);
        assert_eq!(compare_encoded(b"b", b"a"), Ordering::Greater);
        assert_eq!(compare_encoded(b"ab", b"ab"), Ordering::Equal);
    }

    #[test]
    fn kind_of_and_user_key_of_read_encoded_keys() {
        let put = InternalKey::new(b"ab", seq(3), ValueKind::Put);
        let delete = InternalKey::new(b"", seq(3), ValueKind::Delete);
        assert_eq!(kind_of(put.as_bytes()), Some(ValueKind::Put));
        assert_eq!(kind_of(delete.as_bytes()), Some(ValueKind::Delete));
        assert_eq!(kind_of(b"seven.."), None);
        // The trailer's last byte holds the complement of the kind.
        assert_eq!(
            kind_of(&[0xFF, 0xFF, 0xFF, 0xFF, 0xFF, 0xFF, 0xFF, !2]),
            None
        );
        // Eight `0xFF` bytes are the empty key's tombstone at sequence 0.
        assert_eq!(kind_of(&[0xFF; 8]), Some(ValueKind::Delete));
        assert_eq!(user_key_of(put.as_bytes()), b"ab");
        assert_eq!(user_key_of(delete.as_bytes()), b"");
        assert_eq!(user_key_of(b"short"), b"short");
    }

    #[test]
    fn the_trailer_function_matches_new() {
        let key = InternalKey::new(b"x", seq(0x0102), ValueKind::Delete);
        assert_eq!(
            &key.as_bytes()[1..],
            trailer(seq(0x0102), ValueKind::Delete)
        );
    }

    #[test]
    fn debug_shows_the_parts() {
        let key = InternalKey::new(b"a\x00", seq(3), ValueKind::Put);
        assert_eq!(
            format!("{key:?}"),
            r#"InternalKey { user_key: "a\\x00", sequence: Sequence(3), kind: Put }"#
        );
    }
}
