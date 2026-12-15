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

//! The memtable: the newest writes, held in memory in internal-key order,
//! as a persistent copy-on-write B-tree (ADR-0009).
//!
//! A [`MemTable`] keeps every version that the batches applied to it
//! wrote: each put's value and each delete's tombstone, under its
//! [`InternalKey`]. It never overwrites or removes a version. Versions
//! sort by user key, then newest first, so [`MemTable::get`] finds the
//! newest version of a key at or below a snapshot's sequence number, and
//! [`MemTable::range`] walks the versions of a range of user keys in
//! either direction.
//!
//! The tree is a B+tree: a leaf holds up to 32 versions, a branch holds up
//! to 32 children, and every version and every node is shared through an
//! [`Arc`]. Cloning a memtable clones the `Arc` of its root, and the clone
//! is a snapshot that never changes. An insert afterward copies each node
//! on the path from the root to the leaf it changes, and shares every
//! other node with the snapshot. A node that no snapshot shares, such as
//! one that an earlier insert of the same batch copied, is changed in
//! place. So readers on other threads keep a stable view without a lock,
//! and the writer never waits for them.

#![deny(clippy::indexing_slicing, clippy::arithmetic_side_effects)]

#[cfg(test)]
mod tests;

use std::fmt;
use std::iter::FusedIterator;
use std::ops::{Bound, RangeBounds};
use std::sync::Arc;

use crate::batch::{Op, WriteBatch};
use crate::error::{InvalidInput, StorageError};
use crate::key::{InternalKey, Sequence, ValueKind};

/// The most versions a leaf holds, and the most children a branch holds.
const MAX_ENTRIES: usize = 32;

/// The newest writes, in memory and in internal-key order: a persistent
/// B-tree whose clones are snapshots.
///
/// [`apply`](Self::apply) adds the versions a batch writes. A clone costs
/// one [`Arc`] clone and never changes afterward, whatever is applied to
/// either copy, so a reader can keep one while the writer goes on.
///
/// ```
/// use softshell_core::limits::Limits;
/// use softshell_storage::batch::WriteBatch;
/// use softshell_storage::key::{Sequence, ValueKind};
/// use softshell_storage::memtable::MemTable;
///
/// let seq = |n| Sequence::new(n).ok_or("out of range");
/// let limits = Limits::default();
/// let mut memtable = MemTable::new();
/// let mut batch = WriteBatch::new(1024, &limits);
/// batch.put(b"tide", b"low")?;
/// memtable.apply(seq(1)?, &batch)?;
/// let snapshot = memtable.clone();
///
/// let mut batch = WriteBatch::new(1024, &limits);
/// batch.put(b"tide", b"high")?;
/// batch.delete(b"wave")?;
/// assert_eq!(memtable.apply(seq(2)?, &batch)?, seq(3)?);
///
/// let newest = memtable.get(b"tide", Sequence::MAX).ok_or("absent")?;
/// assert_eq!(newest.value(), Some(&b"high"[..]));
/// let older = memtable.get(b"tide", seq(1)?).ok_or("absent")?;
/// assert_eq!(older.value(), Some(&b"low"[..]));
/// let wave = memtable.get(b"wave", seq(3)?).ok_or("absent")?;
/// assert_eq!(wave.kind(), ValueKind::Delete);
///
/// // The snapshot holds the first batch only.
/// assert_eq!(snapshot.len(), 1);
/// let tide = snapshot.get(b"tide", Sequence::MAX).ok_or("absent")?;
/// assert_eq!(tide.value(), Some(&b"low"[..]));
/// # Ok::<(), Box<dyn std::error::Error>>(())
/// ```
#[derive(Clone)]
pub struct MemTable {
    /// The root: a leaf until the first split, then a branch.
    root: Arc<Node>,
    /// The number of versions.
    len: usize,
    /// What [`data_bytes`](Self::data_bytes) returns.
    data_bytes: usize,
    /// The sequence number of the last version applied.
    last_sequence: Sequence,
    /// The nodes inserts created, under the `dev` feature.
    counter: Counter,
}

impl MemTable {
    /// An empty memtable.
    #[must_use]
    pub fn new() -> Self {
        Self {
            root: Arc::new(Node::Leaf(Vec::new())),
            len: 0,
            data_bytes: 0,
            last_sequence: Sequence::ZERO,
            counter: Counter::new(),
        }
    }

    /// Adds the versions that `batch` writes, numbered from `first`, and
    /// returns the last one's sequence number.
    ///
    /// Each put adds a value and each delete a tombstone, so a later
    /// operation on the same key wins, at its higher sequence number. The
    /// batch's numbers must come after every number the memtable holds,
    /// but they need not follow it directly. A refused batch leaves the
    /// memtable as it was.
    ///
    /// # Errors
    ///
    /// - [`InvalidInput::EmptyBatch`] when the batch has no operations.
    /// - [`InvalidInput::SequenceOutOfRange`] when `first` is
    ///   [`Sequence::ZERO`], or the last operation's number would pass
    ///   [`Sequence::MAX`].
    /// - [`InvalidInput::SequenceNotAfter`] when `first` is at or before
    ///   [`last_sequence`](Self::last_sequence).
    pub fn apply(&mut self, first: Sequence, batch: &WriteBatch) -> Result<Sequence, StorageError> {
        let Some(last) = batch.last_sequence(first) else {
            return Err(StorageError::InvalidInput(if batch.is_empty() {
                InvalidInput::EmptyBatch
            } else {
                InvalidInput::SequenceOutOfRange {
                    first,
                    count: batch.len(),
                }
            }));
        };
        if first <= self.last_sequence {
            return Err(StorageError::InvalidInput(InvalidInput::SequenceNotAfter {
                last: self.last_sequence,
                found: first,
            }));
        }
        let sequences = (first.get()..=last.get()).map(|n| {
            Sequence::new(n)
                .expect("`last_sequence` checked that `last` is at most `Sequence::MAX`")
        });
        for (sequence, op) in sequences.zip(batch) {
            let version = Stored::new(sequence, op);
            self.data_bytes = self.data_bytes.saturating_add(version.data_bytes());
            self.insert(Arc::new(version));
        }
        self.len = self.len.saturating_add(batch.len());
        self.last_sequence = last;
        Ok(last)
    }

    /// The newest version of `user_key` whose sequence number is at or
    /// below `at`: a value or a tombstone. `None` when the memtable holds
    /// no such version, so the key's state at `at`, if any, is in an older
    /// source.
    #[must_use]
    pub fn get(&self, user_key: &[u8], at: Sequence) -> Option<Entry<'_>> {
        // The version wanted is the first one that doesn't sort before
        // `user_key` at `at`, if it has that user key.
        let before = |version: &Stored| match version.key.user_key().cmp(user_key) {
            std::cmp::Ordering::Less => true,
            std::cmp::Ordering::Equal => version.key.sequence() > at,
            std::cmp::Ordering::Greater => false,
        };
        let mut node = &*self.root;
        // The first version after the subtree the search is in, which is
        // the version wanted when every version of the leaf sorts before.
        let mut after = None;
        loop {
            match node {
                Node::Branch {
                    separators,
                    children,
                } => {
                    let at = separators.partition_point(|separator| before(separator));
                    if let Some(separator) = separators.get(at) {
                        after = Some(separator);
                    }
                    node = child(children, at);
                }
                Node::Leaf(versions) => {
                    let at = versions.partition_point(|version| before(version));
                    let version = versions.get(at).or(after)?;
                    return (version.key.user_key() == user_key).then_some(Entry { version });
                }
            }
        }
    }

    /// Every version of every user key in `user_keys`, in internal-key
    /// order: by user key, then newest first.
    ///
    /// The iterator is double-ended, so `.rev()` walks the same versions
    /// backward. A range whose start comes after its end holds nothing.
    ///
    /// ```
    /// use std::ops::Bound;
    ///
    /// use softshell_core::limits::Limits;
    /// use softshell_storage::batch::WriteBatch;
    /// use softshell_storage::key::Sequence;
    /// use softshell_storage::memtable::MemTable;
    ///
    /// let mut batch = WriteBatch::new(1024, &Limits::default());
    /// for key in [&b"a"[..], b"b", b"c", b"b"] {
    ///     batch.put(key, b"")?;
    /// }
    /// let mut memtable = MemTable::new();
    /// memtable.apply(Sequence::new(1).ok_or("range")?, &batch)?;
    ///
    /// let range = (Bound::Excluded(&b"a"[..]), Bound::Included(&b"c"[..]));
    /// let versions: Vec<_> = memtable
    ///     .range(range)
    ///     .map(|entry| (entry.user_key(), entry.sequence().get()))
    ///     .collect();
    /// assert_eq!(versions, [(&b"b"[..], 4), (b"b", 2), (b"c", 3)]);
    /// assert_eq!(memtable.range(range).rev().next().map(|e| e.user_key()), Some(&b"c"[..]));
    /// # Ok::<(), Box<dyn std::error::Error>>(())
    /// ```
    #[must_use]
    pub fn range<R: RangeBounds<[u8]>>(&self, user_keys: R) -> Iter<'_> {
        let start = user_keys.start_bound();
        let front = Cursor::first(&self.root, |version| {
            let user_key = version.key.user_key();
            match start {
                Bound::Included(start) => user_key < start,
                Bound::Excluded(start) => user_key <= start,
                Bound::Unbounded => false,
            }
        });
        let end = user_keys.end_bound();
        let back = Cursor::last(&self.root, |version| {
            let user_key = version.key.user_key();
            match end {
                Bound::Included(end) => user_key <= end,
                Bound::Excluded(end) => user_key < end,
                Bound::Unbounded => true,
            }
        });
        Iter::new(front, back)
    }

    /// Every version, in internal-key order: [`range`](Self::range) over
    /// every user key.
    #[must_use]
    pub fn iter(&self) -> Iter<'_> {
        self.range(..)
    }

    /// The number of versions: one for each operation applied.
    #[must_use]
    pub const fn len(&self) -> usize {
        self.len
    }

    /// Whether the memtable holds no version.
    #[must_use]
    pub const fn is_empty(&self) -> bool {
        self.len == 0
    }

    /// The bytes of every version's internal key and value: for each
    /// operation applied, its user key, the 8-byte trailer, and a put's
    /// value.
    ///
    /// The tree's own nodes aren't counted, so the memory the memtable
    /// takes is larger.
    #[must_use]
    pub const fn data_bytes(&self) -> usize {
        self.data_bytes
    }

    /// The sequence number of the last operation applied, or
    /// [`Sequence::ZERO`] when the memtable is empty.
    #[must_use]
    pub const fn last_sequence(&self) -> Sequence {
        self.last_sequence
    }

    /// What the tree's nodes count: the nodes every insert so far created,
    /// the nodes in the tree, and its depth. Available with the `dev`
    /// feature only.
    ///
    /// An insert creates at most one node per level of the tree, plus one
    /// for each node it adds: it copies each node on its path that a
    /// snapshot shares, and a split adds its right half, and a new root
    /// when the root splits.
    ///
    /// ```
    /// use softshell_core::limits::Limits;
    /// use softshell_storage::batch::WriteBatch;
    /// use softshell_storage::key::Sequence;
    /// use softshell_storage::memtable::MemTable;
    ///
    /// let mut memtable = MemTable::new();
    /// let mut batch = WriteBatch::new(1024, &Limits::default());
    /// batch.put(b"tide", b"high")?;
    /// memtable.apply(Sequence::new(1).ok_or("out of range")?, &batch)?;
    /// let before = memtable.node_counts();
    ///
    /// // With a snapshot holding the root, the next insert copies it.
    /// let snapshot = memtable.clone();
    /// memtable.apply(Sequence::new(2).ok_or("out of range")?, &batch)?;
    /// let after = memtable.node_counts();
    /// assert_eq!(after.created - before.created, 1);
    /// assert_eq!((after.nodes, after.depth), (1, 1));
    /// assert_eq!(snapshot.len(), 1);
    /// # Ok::<(), Box<dyn std::error::Error>>(())
    /// ```
    #[cfg(feature = "dev")]
    #[must_use]
    pub fn node_counts(&self) -> NodeCounts {
        let mut depth: usize = 1;
        let mut node = &*self.root;
        while let Node::Branch { children, .. } = node {
            depth = depth.saturating_add(1);
            node = child(children, 0);
        }
        NodeCounts {
            created: self.counter.created,
            nodes: self.counter.nodes,
            depth,
        }
    }

    /// Inserts `version`, making a new root when the old one splits.
    fn insert(&mut self, version: Arc<Stored>) {
        let root = make_mut(&mut self.root, &mut self.counter);
        if let Some(Split { separator, right }) = root.insert(version, &mut self.counter) {
            let left = Arc::clone(&self.root);
            self.root = Arc::new(Node::Branch {
                separators: vec![separator],
                children: vec![left, right],
            });
            self.counter.added();
        }
    }
}

/// What the nodes of a [`MemTable`]'s tree count, from
/// [`MemTable::node_counts`]. Available with the `dev` feature only.
#[cfg(feature = "dev")]
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
#[non_exhaustive]
pub struct NodeCounts {
    /// The nodes that every insert into this memtable, or into the
    /// memtable it was cloned from, created: copies of the nodes a snapshot
    /// shared, the halves that splits added, and new roots.
    pub created: u64,
    /// The nodes in the tree.
    pub nodes: u64,
    /// The levels of the tree: 1 while the root is a leaf.
    pub depth: usize,
}

/// The nodes inserts create, counted under the `dev` feature only. Without
/// it, this holds and counts nothing, so release builds don't pay for it.
#[derive(Clone, Copy)]
struct Counter {
    /// Every node created: copies and added nodes.
    #[cfg(feature = "dev")]
    created: u64,
    /// The nodes in the tree.
    #[cfg(feature = "dev")]
    nodes: u64,
}

impl Counter {
    /// The count of a new memtable, whose tree is one empty leaf.
    const fn new() -> Self {
        Self {
            #[cfg(feature = "dev")]
            created: 0,
            #[cfg(feature = "dev")]
            nodes: 1,
        }
    }

    /// Counts a copy of a node that a snapshot shared.
    fn copied(&mut self) {
        #[cfg(feature = "dev")]
        {
            self.created = self.created.saturating_add(1);
        }
    }

    /// Counts a node the tree gained: the right half of a split, or a new
    /// root.
    fn added(&mut self) {
        #[cfg(feature = "dev")]
        {
            self.created = self.created.saturating_add(1);
            self.nodes = self.nodes.saturating_add(1);
        }
    }
}

/// The node `node` points to, to change it: copied first, which `counter`
/// counts, when a snapshot shares it.
fn make_mut<'a>(node: &'a mut Arc<Node>, counter: &mut Counter) -> &'a mut Node {
    let before = Arc::as_ptr(node);
    let node = Arc::make_mut(node);
    if !std::ptr::eq(before, &*node) {
        counter.copied();
    }
    node
}

impl Default for MemTable {
    fn default() -> Self {
        Self::new()
    }
}

impl fmt::Debug for MemTable {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("MemTable")
            .field("len", &self.len)
            .field("data_bytes", &self.data_bytes)
            .field("last_sequence", &self.last_sequence)
            .finish_non_exhaustive()
    }
}

impl<'a> IntoIterator for &'a MemTable {
    type Item = Entry<'a>;
    type IntoIter = Iter<'a>;

    fn into_iter(self) -> Iter<'a> {
        self.iter()
    }
}

/// One version in a [`MemTable`], borrowed from it: a put's value, or a
/// delete's tombstone.
///
/// Two entries are equal when their internal keys and values are. Its
/// `Debug` shows no byte of the key or the value, so it is safe to log.
#[derive(Clone, Copy, PartialEq, Eq, Hash)]
pub struct Entry<'a> {
    /// The version, in the leaf that holds it.
    version: &'a Stored,
}

impl<'a> Entry<'a> {
    /// The internal key: the user key, the sequence number, and the kind.
    #[must_use]
    pub fn key(&self) -> &'a InternalKey {
        &self.version.key
    }

    /// The user key.
    #[must_use]
    pub fn user_key(&self) -> &'a [u8] {
        self.version.key.user_key()
    }

    /// The sequence number of the operation that wrote the version.
    #[must_use]
    pub fn sequence(&self) -> Sequence {
        self.version.key.sequence()
    }

    /// Whether the version holds a value or is a tombstone.
    #[must_use]
    pub fn kind(&self) -> ValueKind {
        self.version.key.kind()
    }

    /// The value a put wrote, or `None` for a tombstone.
    #[must_use]
    pub fn value(&self) -> Option<&'a [u8]> {
        match self.kind() {
            ValueKind::Put => Some(&self.version.value),
            ValueKind::Delete => None,
        }
    }
}

impl fmt::Debug for Entry<'_> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Entry")
            .field("user_key_bytes", &self.user_key().len())
            .field("sequence", &self.sequence())
            .field("kind", &self.kind())
            .field("value_bytes", &self.version.value.len())
            .finish()
    }
}

/// The versions of a range of user keys in a [`MemTable`], in internal-key
/// order, from [`MemTable::range`] or [`MemTable::iter`].
///
/// [`next`](Iterator::next) walks from the first version and
/// [`next_back`](DoubleEndedIterator::next_back) from the last, and the
/// iterator ends when they meet, so each version comes out once.
#[derive(Clone)]
pub struct Iter<'a> {
    /// The version `next` returns.
    front: Cursor<'a>,
    /// The version `next_back` returns.
    back: Cursor<'a>,
    /// Whether every version in the range has come out.
    done: bool,
}

impl<'a> Iter<'a> {
    /// The versions from `front` to `back`, both included, or none when
    /// either is past an end or `front` comes after `back`.
    fn new(front: Cursor<'a>, back: Cursor<'a>) -> Self {
        let done = match (front.current(), back.current()) {
            (Some(first), Some(last)) => first.key > last.key,
            _ => true,
        };
        Self { front, back, done }
    }
}

impl<'a> Iterator for Iter<'a> {
    type Item = Entry<'a>;

    fn next(&mut self) -> Option<Entry<'a>> {
        if self.done {
            return None;
        }
        let version = self.front.current()?;
        // Each version is in one leaf only, so the cursors have met when
        // they point at the same one.
        if Arc::ptr_eq(version, self.back.current()?) {
            self.done = true;
        } else {
            self.front.advance();
        }
        Some(Entry { version })
    }
}

impl DoubleEndedIterator for Iter<'_> {
    fn next_back(&mut self) -> Option<Self::Item> {
        if self.done {
            return None;
        }
        let version = self.back.current()?;
        if Arc::ptr_eq(version, self.front.current()?) {
            self.done = true;
        } else {
            self.back.retreat();
        }
        Some(Entry { version })
    }
}

impl FusedIterator for Iter<'_> {}

impl fmt::Debug for Iter<'_> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Iter")
            .field("done", &self.done)
            .finish_non_exhaustive()
    }
}

/// One version, as a leaf holds it. Leaves, separators, and snapshots
/// share it through an `Arc`, so copying a node copies no key or value
/// bytes.
#[derive(PartialEq, Eq, Hash)]
struct Stored {
    /// The internal key.
    key: InternalKey,
    /// A put's value; empty for a tombstone.
    value: Box<[u8]>,
}

impl Stored {
    /// The version that `op` writes at `sequence`.
    fn new(sequence: Sequence, op: Op<'_>) -> Self {
        Self {
            key: InternalKey::new(op.key(), sequence, op.kind()),
            value: op.value().unwrap_or_default().into(),
        }
    }

    /// The bytes it adds to [`MemTable::data_bytes`].
    fn data_bytes(&self) -> usize {
        self.key.as_bytes().len().saturating_add(self.value.len())
    }
}

/// A node of the tree. Every node but the root holds at least 16 entries,
/// because a node splits in two only when it passes [`MAX_ENTRIES`], and
/// a memtable never removes a version.
#[derive(Clone)]
enum Node {
    /// Versions, in internal-key order.
    Leaf(Vec<Arc<Stored>>),
    /// Children in key order, and the first version under each child but
    /// the first: every version under `children[i]` sorts before
    /// `separators[i]`, and every version under `children[i + 1]` is
    /// `separators[i]` or sorts after it.
    Branch {
        /// One fewer than the children.
        separators: Vec<Arc<Stored>>,
        /// Two or more.
        children: Vec<Arc<Node>>,
    },
}

/// What a node that split leaves for its parent to add: its new right
/// half, and the first version under it.
struct Split {
    /// The first version under `right`.
    separator: Arc<Stored>,
    /// The right half.
    right: Arc<Node>,
}

impl Node {
    /// Inserts `version` under this node, copying each node on the way
    /// down that a snapshot shares, and returns the split this node made
    /// when it passed [`MAX_ENTRIES`]. `counter` counts the nodes it
    /// creates.
    fn insert(&mut self, version: Arc<Stored>, counter: &mut Counter) -> Option<Split> {
        match self {
            Self::Leaf(versions) => {
                let at = versions.partition_point(|old| old.key < version.key);
                versions.insert(at, version);
                if versions.len() <= MAX_ENTRIES {
                    return None;
                }
                let right = versions.split_off(versions.len() / 2);
                let separator = Arc::clone(
                    right
                        .first()
                        .expect("the right half of a leaf that split holds 17 versions"),
                );
                counter.added();
                Some(Split {
                    separator,
                    right: Arc::new(Self::Leaf(right)),
                })
            }
            Self::Branch {
                separators,
                children,
            } => {
                let at = separators.partition_point(|separator| separator.key < version.key);
                let child = children.get_mut(at).expect(ONE_MORE_CHILD);
                let Split { separator, right } =
                    make_mut(child, counter).insert(version, counter)?;
                separators.insert(at, separator);
                children.insert(at.saturating_add(1), right);
                if children.len() <= MAX_ENTRIES {
                    return None;
                }
                // 33 children and 32 separators split into 16 children and
                // 15 separators, the separator between the halves, and 17
                // children and 16 separators.
                let half = children.len() / 2;
                let right_children = children.split_off(half);
                let right_separators = separators.split_off(half);
                let separator = separators
                    .pop()
                    .expect("the left half of a branch that split holds 16 separators");
                counter.added();
                Some(Split {
                    separator,
                    right: Arc::new(Self::Branch {
                        separators: right_separators,
                        children: right_children,
                    }),
                })
            }
        }
    }
}

/// Why a branch has a child at every index that `partition_point` over its
/// separators returns.
const ONE_MORE_CHILD: &str = "a branch has one more child than separators";

/// The child of a branch at index `at`, which `partition_point` over its
/// separators gave, or which is the first or the last.
fn child(children: &[Arc<Node>], at: usize) -> &Node {
    children.get(at).expect(ONE_MORE_CHILD)
}

/// A position at one version of a tree, which moves to the next or the
/// previous version. It is past an end when its leaf is empty.
#[derive(Clone)]
struct Cursor<'a> {
    /// Each branch from the root down to the leaf: its children, and the
    /// index of the child the position is under.
    branches: Vec<(&'a [Arc<Node>], usize)>,
    /// The versions of the leaf the position is in.
    leaf: &'a [Arc<Stored>],
    /// The index of the version in the leaf.
    index: usize,
}

/// Which end of a subtree [`Cursor::descend`] goes to.
#[derive(Clone, Copy)]
enum Edge {
    /// The first version.
    First,
    /// The last version.
    Last,
}

impl<'a> Cursor<'a> {
    /// At the first version for which `before` is false. `before` must be
    /// true for every version up to some point in internal-key order and
    /// false for every one after it.
    fn first(root: &'a Node, before: impl Fn(&Stored) -> bool) -> Self {
        let mut cursor = Self::down(root, &before);
        if cursor.current().is_none() {
            // `before` holds for every version of the leaf, so the version
            // wanted is the first of the next leaf.
            cursor.next_leaf();
        }
        cursor
    }

    /// At the last version for which `upto` is true. `upto` must be true
    /// for every version up to some point in internal-key order and false
    /// for every one after it.
    fn last(root: &'a Node, upto: impl Fn(&Stored) -> bool) -> Self {
        // `down` stops at the first version for which `upto` is false, and
        // the version wanted is the one before it.
        let mut cursor = Self::down(root, &upto);
        cursor.retreat();
        cursor
    }

    /// Down from `root` to the leaf and the index of the first version for
    /// which `before` is false. The index is the leaf's length when that
    /// version is in a later leaf, or there is none.
    fn down(root: &'a Node, before: &impl Fn(&Stored) -> bool) -> Self {
        let mut branches = Vec::new();
        let mut node = root;
        loop {
            match node {
                Node::Branch {
                    separators,
                    children,
                } => {
                    let at = separators.partition_point(|separator| before(separator));
                    branches.push((children.as_slice(), at));
                    node = child(children, at);
                }
                Node::Leaf(versions) => {
                    let index = versions.partition_point(|version| before(version));
                    return Self {
                        branches,
                        leaf: versions,
                        index,
                    };
                }
            }
        }
    }

    /// The version at the position, or `None` past an end.
    fn current(&self) -> Option<&'a Arc<Stored>> {
        self.leaf.get(self.index)
    }

    /// To the next version, or past the end.
    fn advance(&mut self) {
        self.index = self.index.saturating_add(1);
        if self.index >= self.leaf.len() {
            self.next_leaf();
        }
    }

    /// To the previous version, or past the start.
    fn retreat(&mut self) {
        match self.index.checked_sub(1) {
            Some(index) => self.index = index,
            None => self.previous_leaf(),
        }
    }

    /// To the first version of the next leaf, or past the end.
    fn next_leaf(&mut self) {
        while let Some((children, at)) = self.branches.pop() {
            let next = at.saturating_add(1);
            if let Some(node) = children.get(next) {
                self.branches.push((children, next));
                self.descend(node, Edge::First);
                return;
            }
        }
        self.pass_end();
    }

    /// To the last version of the previous leaf, or past the start.
    fn previous_leaf(&mut self) {
        while let Some((children, at)) = self.branches.pop() {
            if let Some(previous) = at.checked_sub(1) {
                self.branches.push((children, previous));
                self.descend(child(children, previous), Edge::Last);
                return;
            }
        }
        self.pass_end();
    }

    /// Down from `node` along its first or last children to its first or
    /// last version.
    fn descend(&mut self, mut node: &'a Node, edge: Edge) {
        loop {
            match node {
                Node::Branch { children, .. } => {
                    let at = match edge {
                        Edge::First => 0,
                        Edge::Last => children.len().saturating_sub(1),
                    };
                    self.branches.push((children, at));
                    node = child(children, at);
                }
                Node::Leaf(versions) => {
                    self.leaf = versions;
                    self.index = match edge {
                        Edge::First => 0,
                        Edge::Last => versions.len().saturating_sub(1),
                    };
                    return;
                }
            }
        }
    }

    /// Past an end, where it stays.
    fn pass_end(&mut self) {
        self.branches.clear();
        self.leaf = &[];
        self.index = 0;
    }
}
