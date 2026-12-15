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

#![expect(
    clippy::indexing_slicing,
    clippy::arithmetic_side_effects,
    reason = "test code indexes and computes with known-good values"
)]

use std::collections::BTreeSet;
use std::ops::Bound;
use std::thread;

use softshell_core::limits::Limits;
use softshell_core::rng::Pcg32;
use softshell_core::testing::check_sized;

use super::*;
use crate::batch::MAX_BATCH_BYTES;

fn seq(n: u64) -> Sequence {
    Sequence::new(n).unwrap()
}

/// A put of a key and a value, or a delete of a key with `None`.
type Write<'a> = (&'a [u8], Option<&'a [u8]>);

fn batch(writes: &[Write<'_>]) -> WriteBatch {
    let mut batch = WriteBatch::new(MAX_BATCH_BYTES, &Limits::default());
    for &(key, value) in writes {
        match value {
            Some(value) => batch.put(key, value).unwrap(),
            None => batch.delete(key).unwrap(),
        }
    }
    batch
}

/// Applies `writes` as one batch, numbered right after the memtable's
/// last sequence number, and returns the last number.
fn apply(memtable: &mut MemTable, writes: &[Write<'_>]) -> Sequence {
    let first = memtable.last_sequence().checked_add(1).unwrap();
    memtable.apply(first, &batch(writes)).unwrap()
}

/// An entry's user key, sequence number, and value, or `None` for a
/// tombstone.
type Contents = (Vec<u8>, u64, Option<Vec<u8>>);

fn contents(entry: Entry<'_>) -> Contents {
    (
        entry.user_key().to_vec(),
        entry.sequence().get(),
        entry.value().map(<[u8]>::to_vec),
    )
}

fn version(user_key: &[u8], sequence: u64, value: Option<&[u8]>) -> Contents {
    (user_key.to_vec(), sequence, value.map(<[u8]>::to_vec))
}

fn all(memtable: &MemTable) -> Vec<Contents> {
    memtable.iter().map(contents).collect()
}

fn invalid_input(result: Result<Sequence, StorageError>) -> InvalidInput {
    match result {
        Err(StorageError::InvalidInput(input)) => input,
        other => panic!("expected invalid input, got {other:?}"),
    }
}

/// The depth of a tree, counting the leaves as 1, and its number of
/// nodes.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct Shape {
    depth: usize,
    nodes: usize,
}

/// Checks every invariant of the memtable's tree, and returns its shape.
fn check_tree(memtable: &MemTable) -> Shape {
    let mut versions = Vec::new();
    let mut nodes = 0;
    let depth = check_node(&memtable.root, true, &mut versions, &mut nodes);
    assert_eq!(versions.len(), memtable.len(), "versions in the leaves");
    for pair in versions.windows(2) {
        assert!(
            pair[0].key < pair[1].key,
            "{:?} isn't before {:?}",
            pair[0].key,
            pair[1].key
        );
    }
    let data_bytes: usize = versions.iter().map(|version| version.data_bytes()).sum();
    assert_eq!(data_bytes, memtable.data_bytes());
    Shape { depth, nodes }
}

/// Checks the subtree under `node`, adds its versions to `versions` in
/// order, counts its nodes, and returns its depth.
fn check_node<'a>(
    node: &'a Node,
    is_root: bool,
    versions: &mut Vec<&'a Arc<Stored>>,
    nodes: &mut usize,
) -> usize {
    *nodes += 1;
    match node {
        Node::Leaf(leaf) => {
            assert!(leaf.len() <= MAX_ENTRIES, "a leaf of {}", leaf.len());
            if !is_root {
                assert!(leaf.len() >= MAX_ENTRIES / 2, "a leaf of {}", leaf.len());
            }
            versions.extend(leaf);
            1
        }
        Node::Branch {
            separators,
            children,
        } => {
            let fewest = if is_root { 2 } else { MAX_ENTRIES / 2 };
            assert!(
                (fewest..=MAX_ENTRIES).contains(&children.len()),
                "a branch of {}",
                children.len()
            );
            assert_eq!(separators.len() + 1, children.len());
            let mut depths = BTreeSet::new();
            for (i, child) in children.iter().enumerate() {
                let first = versions.len();
                depths.insert(check_node(child, false, versions, nodes));
                if let Some(separator) = i.checked_sub(1).map(|i| &separators[i]) {
                    assert!(
                        Arc::ptr_eq(separator, versions[first]),
                        "separator {} isn't the first version under its child",
                        i - 1
                    );
                }
            }
            assert_eq!(depths.len(), 1, "leaves at different depths");
            depths.first().unwrap() + 1
        }
    }
}

/// The address of every node of the memtable's tree.
fn node_addresses(memtable: &MemTable) -> BTreeSet<usize> {
    fn walk(node: &Arc<Node>, addresses: &mut BTreeSet<usize>) {
        addresses.insert(Arc::as_ptr(node).addr());
        if let Node::Branch { children, .. } = &**node {
            for child in children {
                walk(child, addresses);
            }
        }
    }
    let mut addresses = BTreeSet::new();
    walk(&memtable.root, &mut addresses);
    addresses
}

/// A user key of up to 3 bytes from 4, so that equal keys and keys that
/// are prefixes of each other are common.
fn random_key(rng: &mut Pcg32) -> Vec<u8> {
    const BYTES: [u8; 4] = [0x00, b'a', b'b', 0xFF];
    let len = rng.range(0..4);
    (0..len)
        .map(|_| BYTES[usize::try_from(rng.range(0..4)).unwrap()])
        .collect()
}

#[test]
fn a_new_memtable_is_empty() {
    for memtable in [MemTable::new(), MemTable::default()] {
        assert!(memtable.is_empty());
        assert_eq!(memtable.len(), 0);
        assert_eq!(memtable.data_bytes(), 0);
        assert_eq!(memtable.last_sequence(), Sequence::ZERO);
        assert_eq!(memtable.iter().next(), None);
        assert_eq!(memtable.iter().next_back(), None);
        assert_eq!(memtable.get(b"", Sequence::MAX), None);
        assert_eq!(check_tree(&memtable), Shape { depth: 1, nodes: 1 });
    }
}

#[test]
fn apply_numbers_the_operations_from_first() {
    let mut memtable = MemTable::new();
    let writes: [Write<'_>; 3] = [(b"a", Some(b"1")), (b"b", None), (b"a", Some(b"2"))];
    assert_eq!(memtable.apply(seq(10), &batch(&writes)).unwrap(), seq(12));
    assert_eq!(
        all(&memtable),
        [
            version(b"a", 12, Some(b"2")),
            version(b"a", 10, Some(b"1")),
            version(b"b", 11, None),
        ]
    );
    assert_eq!(memtable.len(), 3);
    assert!(!memtable.is_empty());
    assert_eq!(memtable.last_sequence(), seq(12));
}

#[test]
fn data_bytes_counts_each_internal_key_and_value() {
    let mut memtable = MemTable::new();
    apply(&mut memtable, &[(b"key", Some(b"value"))]);
    assert_eq!(memtable.data_bytes(), 3 + 8 + 5);
    // A tombstone of the empty key still counts its trailer.
    apply(&mut memtable, &[(b"", None), (b"k", Some(b""))]);
    assert_eq!(memtable.data_bytes(), 16 + 8 + 9);
}

#[test]
fn a_later_operation_in_a_batch_wins() {
    let mut memtable = MemTable::new();
    let writes: [Write<'_>; 3] = [(b"k", Some(b"1")), (b"k", Some(b"2")), (b"k", None)];
    assert_eq!(memtable.apply(seq(5), &batch(&writes)).unwrap(), seq(7));
    let get = |at| memtable.get(b"k", seq(at)).map(contents);
    assert_eq!(get(7), Some(version(b"k", 7, None)));
    assert_eq!(get(6), Some(version(b"k", 6, Some(b"2"))));
    assert_eq!(get(5), Some(version(b"k", 5, Some(b"1"))));
    assert_eq!(get(4), None);
}

#[test]
fn get_finds_the_newest_version_at_or_below_the_snapshot() {
    let mut memtable = MemTable::new();
    apply(&mut memtable, &[(b"a", Some(b"1"))]);
    apply(&mut memtable, &[(b"b", Some(b"x"))]);
    apply(&mut memtable, &[(b"a", Some(b"3"))]);
    apply(&mut memtable, &[(b"a", None)]);
    let get = |key: &[u8], at| memtable.get(key, at).map(contents);
    assert_eq!(get(b"a", Sequence::ZERO), None);
    assert_eq!(get(b"a", seq(1)), Some(version(b"a", 1, Some(b"1"))));
    assert_eq!(get(b"a", seq(2)), Some(version(b"a", 1, Some(b"1"))));
    assert_eq!(get(b"a", seq(3)), Some(version(b"a", 3, Some(b"3"))));
    assert_eq!(get(b"a", seq(4)), Some(version(b"a", 4, None)));
    assert_eq!(get(b"a", Sequence::MAX), Some(version(b"a", 4, None)));
    assert_eq!(get(b"b", seq(1)), None);
    assert_eq!(get(b"b", seq(2)), Some(version(b"b", 2, Some(b"x"))));
    assert_eq!(get(b"b", Sequence::MAX), Some(version(b"b", 2, Some(b"x"))));
}

#[test]
fn get_tells_a_key_from_its_neighbors_and_prefixes() {
    let mut memtable = MemTable::new();
    apply(&mut memtable, &[(b"ab", Some(b"1")), (b"b", Some(b"2"))]);
    for key in [
        &b""[..],
        b"a",
        b"a\x00",
        b"aa",
        b"abc",
        b"ac",
        b"b\x00",
        b"\xFF",
    ] {
        assert_eq!(
            memtable.get(key, Sequence::MAX),
            None,
            "{}",
            key.escape_ascii()
        );
    }
    assert_eq!(
        memtable.get(b"ab", Sequence::MAX).map(contents),
        Some(version(b"ab", 1, Some(b"1")))
    );
}

#[test]
fn get_finds_versions_across_leaves() {
    // 200 versions of one key fill several leaves, so the version a read
    // wants is sometimes the first of the leaf after the one the search
    // reaches.
    let mut memtable = MemTable::new();
    apply(&mut memtable, &[(b"j", Some(b"before"))]);
    for n in 2..=201_u64 {
        apply(&mut memtable, &[(b"k", Some(&n.to_be_bytes()))]);
    }
    apply(&mut memtable, &[(b"l", Some(b"after"))]);
    assert!(check_tree(&memtable).depth >= 2);
    for at in 0..=203 {
        let expected = (at >= 2).then(|| {
            let n = at.min(201);
            version(b"k", n, Some(&n.to_be_bytes()))
        });
        assert_eq!(
            memtable.get(b"k", seq(at)).map(contents),
            expected,
            "at {at}"
        );
    }
    assert_eq!(
        memtable.get(b"j", Sequence::MAX).map(contents),
        Some(version(b"j", 1, Some(b"before")))
    );
    assert_eq!(memtable.get(b"l", seq(201)), None);
    assert_eq!(
        memtable.get(b"l", seq(202)).map(contents),
        Some(version(b"l", 202, Some(b"after")))
    );
}

#[test]
fn apply_refuses_an_empty_batch() {
    let mut memtable = MemTable::new();
    assert_eq!(
        invalid_input(memtable.apply(seq(1), &batch(&[]))),
        InvalidInput::EmptyBatch
    );
    // Before it checks the sequence numbers, as `WriteBatch::encode` does.
    assert_eq!(
        invalid_input(memtable.apply(Sequence::ZERO, &batch(&[]))),
        InvalidInput::EmptyBatch
    );
    assert!(memtable.is_empty());
}

#[test]
fn apply_refuses_sequence_numbers_out_of_range() {
    let mut memtable = MemTable::new();
    let one: [Write<'_>; 1] = [(b"k", Some(b"v"))];
    assert_eq!(
        invalid_input(memtable.apply(Sequence::ZERO, &batch(&one))),
        InvalidInput::SequenceOutOfRange {
            first: Sequence::ZERO,
            count: 1
        }
    );
    let two: [Write<'_>; 2] = [(b"k", Some(b"v")), (b"k", None)];
    assert_eq!(
        invalid_input(memtable.apply(Sequence::MAX, &batch(&two))),
        InvalidInput::SequenceOutOfRange {
            first: Sequence::MAX,
            count: 2
        }
    );
    assert!(memtable.is_empty());
    assert_eq!(check_tree(&memtable), Shape { depth: 1, nodes: 1 });
}

#[test]
fn apply_takes_a_gap_and_the_largest_sequence_number() {
    let mut memtable = MemTable::new();
    let one: [Write<'_>; 1] = [(b"k", Some(b"v"))];
    assert_eq!(memtable.apply(seq(5), &batch(&one)).unwrap(), seq(5));
    assert_eq!(memtable.apply(seq(9), &batch(&one)).unwrap(), seq(9));
    let max_minus_one = seq(Sequence::MAX.get() - 1);
    let two: [Write<'_>; 2] = [(b"k", Some(b"w")), (b"j", None)];
    assert_eq!(
        memtable.apply(max_minus_one, &batch(&two)).unwrap(),
        Sequence::MAX
    );
    assert_eq!(memtable.last_sequence(), Sequence::MAX);
    assert_eq!(
        all(&memtable),
        [
            version(b"j", Sequence::MAX.get(), None),
            version(b"k", max_minus_one.get(), Some(b"w")),
            version(b"k", 9, Some(b"v")),
            version(b"k", 5, Some(b"v")),
        ]
    );
}

#[test]
fn apply_refuses_a_batch_that_isnt_after_the_last() {
    let mut memtable = MemTable::new();
    let one: [Write<'_>; 1] = [(b"k", Some(b"v"))];
    memtable.apply(seq(5), &batch(&one)).unwrap();
    memtable.apply(seq(6), &batch(&one)).unwrap();
    let before = all(&memtable);
    for first in [1, 5, 6] {
        assert_eq!(
            invalid_input(memtable.apply(seq(first), &batch(&one))),
            InvalidInput::SequenceNotAfter {
                last: seq(6),
                found: seq(first)
            }
        );
    }
    assert_eq!(all(&memtable), before);
    assert_eq!(memtable.len(), 2);
    assert_eq!(memtable.data_bytes(), 2 * (1 + 8 + 1));
    assert_eq!(memtable.last_sequence(), seq(6));

    // After `Sequence::MAX`, nothing more can be applied.
    memtable.apply(Sequence::MAX, &batch(&one)).unwrap();
    assert_eq!(
        invalid_input(memtable.apply(Sequence::MAX, &batch(&one))),
        InvalidInput::SequenceNotAfter {
            last: Sequence::MAX,
            found: Sequence::MAX
        }
    );
}

#[test]
fn versions_sort_by_user_key_then_newest_first() {
    let mut memtable = MemTable::new();
    apply(
        &mut memtable,
        &[
            (b"b", Some(b"1")),
            (b"a", Some(b"2")),
            (b"ab", Some(b"3")),
            (b"a", Some(b"4")),
            (b"", Some(b"5")),
            (b"b", None),
        ],
    );
    let expected = [
        version(b"", 5, Some(b"5")),
        version(b"a", 4, Some(b"4")),
        version(b"a", 2, Some(b"2")),
        version(b"ab", 3, Some(b"3")),
        version(b"b", 6, None),
        version(b"b", 1, Some(b"1")),
    ];
    assert_eq!(all(&memtable), expected);
    let backward: Vec<_> = memtable.iter().rev().map(contents).collect();
    assert!(backward.iter().eq(expected.iter().rev()));
    let by_reference: Vec<_> = (&memtable).into_iter().map(contents).collect();
    assert_eq!(by_reference, expected);
}

#[test]
fn range_bounds_select_user_keys() {
    let keys: [&[u8]; 6] = [b"", b"a", b"a\x00", b"ab", b"b", b"\xFF"];
    let mut memtable = MemTable::new();
    let writes: Vec<Write<'_>> = keys.iter().map(|&key| (key, Some(&b"old"[..]))).collect();
    apply(&mut memtable, &writes);
    let writes: Vec<Write<'_>> = keys.iter().rev().map(|&key| (key, None)).collect();
    apply(&mut memtable, &writes);
    assert_eq!(memtable.len(), 12);

    use Bound::{Excluded, Included, Unbounded};
    // The start, the end, and the user keys between them.
    type Case<'a> = (Bound<&'a [u8]>, Bound<&'a [u8]>, &'a [&'a [u8]]);
    let cases: [Case<'_>; 16] = [
        (Unbounded, Unbounded, &keys),
        (Included(b""), Unbounded, &keys),
        (Excluded(b""), Unbounded, &keys[1..]),
        (Included(b"a"), Excluded(b"b"), &keys[1..4]),
        (Excluded(b"a"), Included(b"b"), &keys[2..5]),
        (Included(b"a"), Included(b"a"), &keys[1..2]),
        (Included(b"aa"), Excluded(b"ab"), &[]),
        (Included(b"aa"), Included(b"ab"), &keys[3..4]),
        (Unbounded, Excluded(b"a"), &keys[..1]),
        (Unbounded, Included(b""), &keys[..1]),
        (Unbounded, Excluded(b""), &[]),
        (Included(b"\xFF"), Unbounded, &keys[5..]),
        (Excluded(b"\xFF"), Unbounded, &[]),
        (Included(b"c"), Excluded(b"d"), &[]),
        (Included(b"b"), Included(b"a"), &[]),
        (Excluded(b"a"), Excluded(b"a"), &[]),
    ];
    for (start, end, wanted) in cases {
        let expected: Vec<_> = all(&memtable)
            .into_iter()
            .filter(|(key, _, _)| wanted.contains(&key.as_slice()))
            .collect();
        assert_eq!(expected.len(), 2 * wanted.len());
        let forward: Vec<_> = memtable.range((start, end)).map(contents).collect();
        assert_eq!(forward, expected, "{start:?}..{end:?}");
        let backward: Vec<_> = memtable.range((start, end)).rev().map(contents).collect();
        assert!(
            backward.iter().eq(expected.iter().rev()),
            "{start:?}..{end:?} reversed"
        );
    }
}

#[test]
fn an_iterator_ends_once_and_stays_ended() {
    let mut memtable = MemTable::new();
    apply(&mut memtable, &[(b"a", Some(b"1")), (b"b", Some(b"2"))]);
    let mut iter = memtable.range((Bound::Included(&b"a"[..]), Bound::Included(&b"a"[..])));
    assert_eq!(
        iter.next().map(contents),
        Some(version(b"a", 1, Some(b"1")))
    );
    assert_eq!(iter.next_back(), None);
    assert_eq!(iter.next(), None);

    let mut iter = memtable.iter();
    assert_eq!(
        iter.next_back().map(contents),
        Some(version(b"b", 2, Some(b"2")))
    );
    assert_eq!(
        iter.next().map(contents),
        Some(version(b"a", 1, Some(b"1")))
    );
    for _ in 0..3 {
        assert_eq!(iter.next(), None);
        assert_eq!(iter.next_back(), None);
    }
}

#[test]
fn the_tree_stays_balanced_in_any_insert_order() {
    let mut shuffled: Vec<u32> = (0..20_000).collect();
    Pcg32::new(0x5EED, 1).shuffle(&mut shuffled);
    let orders: [(&str, Vec<u32>); 3] = [
        ("ascending", (0..20_000).collect()),
        ("descending", (0..20_000).rev().collect()),
        ("shuffled", shuffled),
    ];
    for (name, order) in orders {
        let mut memtable = MemTable::new();
        for &n in &order {
            apply(&mut memtable, &[(&n.to_be_bytes(), Some(b"v"))]);
        }
        let shape = check_tree(&memtable);
        // Four levels, so branches split below the root too.
        assert!(shape.depth >= 4, "{name}: {shape:?}");
        let keys: Vec<_> = memtable
            .iter()
            .map(|entry| entry.user_key().to_vec())
            .collect();
        let expected: Vec<_> = (0..20_000_u32).map(|n| n.to_be_bytes().to_vec()).collect();
        assert_eq!(keys, expected, "{name}");
        for &n in order.iter().step_by(97) {
            let entry = memtable.get(&n.to_be_bytes(), Sequence::MAX).unwrap();
            assert_eq!(entry.user_key(), n.to_be_bytes(), "{name}");
        }
    }
}

#[test]
fn a_node_splits_when_it_passes_32_entries() {
    // Ascending keys go to the last leaf. The root leaf splits into 16
    // and 17 versions on the 33rd, and then the last leaf splits again
    // every 16 inserts, adding a child to the root. The root's 33rd child
    // comes with insert 33 + 31 × 16 = 529.
    let mut memtable = MemTable::new();
    let mut shapes = Vec::new();
    for n in 1..=529_u32 {
        apply(&mut memtable, &[(&n.to_be_bytes(), Some(b"v"))]);
        shapes.push(check_tree(&memtable));
    }
    assert_eq!(shapes[31], Shape { depth: 1, nodes: 1 });
    assert_eq!(shapes[32], Shape { depth: 2, nodes: 3 });
    assert_eq!(shapes[48], Shape { depth: 2, nodes: 4 });
    assert_eq!(
        shapes[527],
        Shape {
            depth: 2,
            nodes: 33
        }
    );
    assert_eq!(
        shapes[528],
        Shape {
            depth: 3,
            nodes: 36
        }
    );
}

#[test]
fn random_batches_keep_the_tree_balanced_and_in_order() {
    check_sized(
        "random batches keep the tree balanced and in order",
        60,
        |rng, size| {
            (0..size * 20)
                .map(|_| {
                    (0..rng.range(1..9))
                        .map(|_| {
                            let value = (rng.range(0..4) != 0).then(|| random_key(rng));
                            (random_key(rng), value)
                        })
                        .collect::<Vec<_>>()
                })
                .collect::<Vec<_>>()
        },
        |batches| {
            let mut memtable = MemTable::new();
            for writes in batches {
                let writes: Vec<Write<'_>> = writes
                    .iter()
                    .map(|(key, value)| (key.as_slice(), value.as_deref()))
                    .collect();
                apply(&mut memtable, &writes);
            }
            let ops: usize = batches.iter().map(Vec::len).sum();
            if memtable.len() != ops {
                return Err(format!("{} versions for {ops} operations", memtable.len()));
            }
            check_tree(&memtable);
            Ok(())
        },
    );
}

#[test]
fn an_insert_copies_only_the_path_that_a_snapshot_shares() {
    let mut memtable = MemTable::new();
    let mut root_splits = 0;
    let mut branch_splits = 0;
    for n in 0..3_000_u32 {
        let snapshot = memtable.clone();
        let before = check_tree(&snapshot);
        let old = node_addresses(&snapshot);
        apply(&mut memtable, &[(&n.to_be_bytes(), Some(b"v"))]);
        let after = check_tree(&memtable);
        let new = node_addresses(&memtable);
        // Each node on the path is copied once. Each split adds a node to
        // the tree, and so does a new root.
        let created = new.difference(&old).count();
        let added = after.nodes - before.nodes;
        assert_eq!(created, before.depth + added, "insert {n}");
        assert_eq!(node_addresses(&snapshot), old, "insert {n}");
        assert_eq!(check_tree(&snapshot), before, "insert {n}");
        if after.depth > before.depth {
            root_splits += 1;
        } else if added >= 2 {
            branch_splits += 1;
        }
    }
    // The ascending keys grow the tree to three levels, and split branches
    // below the root.
    assert_eq!(root_splits, 2);
    assert!(branch_splits > 0);
}

#[cfg(feature = "dev")]
#[test]
fn the_node_counts_match_the_tree() {
    let mut memtable = MemTable::new();
    let mut created = 0;
    for n in 0..3_000_u32 {
        // Every other insert has a snapshot to copy its path from.
        let snapshot = (n % 2 == 0).then(|| memtable.clone());
        let old = node_addresses(&memtable);
        let before = memtable.node_counts();
        // Keys in a scrambled order, so inserts land all over the tree.
        apply(
            &mut memtable,
            &[(&n.wrapping_mul(2_654_435_761).to_be_bytes(), Some(b"v"))],
        );
        let after = memtable.node_counts();
        let shape = check_tree(&memtable);
        assert_eq!(
            (usize::try_from(after.nodes).unwrap(), after.depth),
            (shape.nodes, shape.depth),
            "insert {n}"
        );
        let new = node_addresses(&memtable).difference(&old).count();
        assert_eq!(
            usize::try_from(after.created - before.created).unwrap(),
            new,
            "insert {n}"
        );
        created += new;
        drop(snapshot);
    }
    assert_eq!(
        memtable.node_counts().created,
        u64::try_from(created).unwrap()
    );
    assert_eq!(memtable.node_counts().depth, 3);
}

#[test]
fn an_insert_with_no_snapshot_changes_nodes_in_place() {
    let mut memtable = MemTable::new();
    let mut splits = 0;
    for n in 0..3_000_u32 {
        let before = check_tree(&memtable);
        let old = node_addresses(&memtable);
        apply(&mut memtable, &[(&n.to_be_bytes(), Some(b"v"))]);
        let after = check_tree(&memtable);
        let new = node_addresses(&memtable);
        assert!(old.is_subset(&new), "insert {n} replaced a node");
        assert_eq!(
            new.len() - old.len(),
            after.nodes - before.nodes,
            "insert {n}"
        );
        splits += after.nodes - before.nodes;
    }
    assert!(splits > 0);
}

#[test]
fn a_snapshot_never_changes() {
    let mut memtable = MemTable::new();
    for n in 0..500_u32 {
        apply(&mut memtable, &[(&(n * 2).to_be_bytes(), Some(b"old"))]);
    }
    let snapshot = memtable.clone();
    let expected = all(&snapshot);
    for n in 0..500_u32 {
        apply(
            &mut memtable,
            &[
                (&(n * 2 + 1).to_be_bytes(), Some(b"new")),
                (&(n * 2).to_be_bytes(), None),
            ],
        );
    }
    assert_eq!(all(&snapshot), expected);
    assert_eq!(snapshot.len(), 500);
    assert_eq!(snapshot.last_sequence(), seq(500));
    assert_eq!(
        snapshot
            .get(&0_u32.to_be_bytes(), Sequence::MAX)
            .map(contents),
        Some(version(&0_u32.to_be_bytes(), 1, Some(b"old")))
    );
    assert_eq!(memtable.len(), 1_500);
    check_tree(&snapshot);
    check_tree(&memtable);
}

#[test]
fn snapshots_read_on_other_threads_while_the_writer_applies() {
    let mut memtable = MemTable::new();
    for n in 0..1_000_u32 {
        apply(&mut memtable, &[(&n.to_be_bytes(), Some(b"first"))]);
    }
    let snapshot = memtable.clone();
    let expected = all(&snapshot);
    thread::scope(|scope| {
        let readers: Vec<_> = (0..4)
            .map(|_| {
                scope.spawn(|| {
                    for _ in 0..20 {
                        assert_eq!(all(&snapshot), expected);
                    }
                })
            })
            .collect();
        for n in 0..2_000_u32 {
            apply(&mut memtable, &[(&n.to_be_bytes(), Some(b"second"))]);
        }
        for reader in readers {
            reader.join().unwrap();
        }
    });
    assert_eq!(memtable.len(), 3_000);
    assert_eq!(all(&snapshot), expected);
}

#[test]
fn memtables_and_their_iterators_cross_threads() {
    fn assert_send_sync<T: Send + Sync>() {}
    assert_send_sync::<MemTable>();
    assert_send_sync::<Entry<'_>>();
    assert_send_sync::<Iter<'_>>();
}

#[test]
fn an_entry_gives_back_its_parts() {
    let mut memtable = MemTable::new();
    apply(&mut memtable, &[(b"put", Some(b"value")), (b"gone", None)]);
    let put = memtable.get(b"put", Sequence::MAX).unwrap();
    assert_eq!(put.key(), &InternalKey::new(b"put", seq(1), ValueKind::Put));
    assert_eq!(put.user_key(), b"put");
    assert_eq!(put.sequence(), seq(1));
    assert_eq!(put.kind(), ValueKind::Put);
    assert_eq!(put.value(), Some(&b"value"[..]));
    let gone = memtable.get(b"gone", Sequence::MAX).unwrap();
    assert_eq!(
        gone.key(),
        &InternalKey::new(b"gone", seq(2), ValueKind::Delete)
    );
    assert_eq!(gone.kind(), ValueKind::Delete);
    assert_eq!(gone.value(), None);
    assert_ne!(put, gone);
    assert_eq!(put, memtable.iter().nth(1).unwrap());
}

#[test]
fn debug_shows_sizes_but_no_key_or_value_bytes() {
    let mut memtable = MemTable::new();
    assert_eq!(format!("{:?}", memtable.iter()), "Iter { done: true, .. }");
    apply(&mut memtable, &[(b"key", Some(b"value"))]);
    assert_eq!(
        format!("{memtable:?}"),
        "MemTable { len: 1, data_bytes: 16, last_sequence: Sequence(1), .. }"
    );
    let entry = memtable.get(b"key", Sequence::MAX).unwrap();
    assert_eq!(
        format!("{entry:?}"),
        "Entry { user_key_bytes: 3, sequence: Sequence(1), kind: Put, value_bytes: 5 }"
    );
    assert_eq!(format!("{:?}", memtable.iter()), "Iter { done: false, .. }");
}
