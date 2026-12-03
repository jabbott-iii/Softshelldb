# Subsystem: `softshell-documents`

`softshell-documents` will store collections of JSON-like documents, keep their secondary indexes
up to date, and answer queries over them. A collection will live in a keyspace of its own, and so
will each of its secondary indexes, inside the one ordered key space of the engine (ADR-0012, one
ordered key space with keyspaces as prefixes). Documents will be stored as SDOC, the binary
encoding of a `Value`, and index keys as keycode, the encoding whose byte order matches value
order (ADR-0013, the value model, SDOC, and keycode). Queries will be documents parsed by
`softshell-expr` and planned by fixed rules (ADR-0014), and every operation will stay within
`Limits` (ADR-0017). The crate will guarantee that an index never disagrees with its collection,
because every write changes both in the same transaction, and that a query returns the same
documents whichever plan serves it.

## Why collections over keyspaces

- Each document will sit at one key built from its `_id`, so reading a document by `_id` is one
  lookup, and a full scan returns documents in `_id` order.
- A secondary index is a second sorted set of keys, built from chosen fields of each document and
  pointing back to the document, so a query can find matching documents without reading every
  one. Giving each index a keyspace of its own makes dropping it one catalog write; compaction
  removes its keys later.
- Index entries change in the same transaction as their document, so an index is never stale.
  The cost is extra writes: each indexed write also writes or deletes one key per changed index
  entry.
- An index entry holds no copy of the document, so a query through an index also reads each
  matching document. Index entries that carry the fields a query needs (covered queries) aren't
  planned.
- The alternative, storing index entries inside the collection's keyspace under a tag byte, would
  make dropping an index a range delete over live data.

## Collections and IDs

Planned for M6.2.

- The facade owns the catalog (ADR-0012) and will hand this crate a `CollectionDef`: the
  collection's keyspace and the definition and keyspace of each of its indexes. This crate never
  reads the catalog itself; `docs/subsystems/facade.md` describes how M6.6 wires it up.
- Every document will have an `_id`: a caller-supplied int, string, bytes, or ID, or, when the
  caller leaves it out, a new `Id` from the facade's `IdGenerator` (`softshell_core::id`). Any
  other type is `DocError::InvalidId`. An `_id` never changes once the document is stored.
- A document is an object whose SDOC encoding is at most `Limits::max_document_bytes`, and whose
  `_id` encodes to at most `Limits::max_key_bytes` of keycode.
- Tests will run collections against `TxnDb::open_in_memory()` from `softshell-txn`, with no
  facade.

## Key layout

Planned for M6.2 (the collection) and M6.5 (the indexes). In the collection's keyspace `ks`:

```text
ks ++ 0x01 ++ keycode(_id)   →  the document, as SDOC
ks ++ 0x02 ++ "count"        →  a version byte, then the document count and total SDOC bytes as varints
```

In the keyspace `idx_ks` of each secondary index on fields `f1 … fn`:

```text
non-unique:  idx_ks ++ keycode(v1, …, vn) ++ keycode(_id)  →  empty
unique:      idx_ks ++ keycode(v1, …, vn)                  →  keycode(_id)
```

- `v1 … vn` are the values of `f1 … fn` in the document. A missing field counts as null, unless
  the index is sparse. A descending field has its keycode bytes inverted, which reverses its order
  (`docs/subsystems/codec.md`).
- Every keycode element is prefix-free (no encoding is the start of another), so concatenating
  elements keeps tuple order.
- A unique index keeps `_id` in the value instead of the key, so checking for a duplicate is one
  point read of the key.
- The count key changes in every write transaction that changes the collection. With one writer at
  a time (ADR-0010), that never contends.

## Indexes

Planned for M6.5.

```rust
IndexSpec::new("by_author_date")
    .field("author", Order::Asc)
    .field("published", Order::Desc)
    .unique(false)
    .sparse(false)
```

- **Compound:** 1–8 fields, each ascending or descending.
- **Unique:** a write that would give two documents the same key fails with
  `DocError::DuplicateKey { index, key }`. Because `5` and `5.0` encode to the same keycode, they
  collide in a unique index. Documents missing every indexed field collide too, as nulls, unless
  the index is sparse.
- **Sparse:** a document missing every indexed field gets no entry.
- **Multikey:** when an indexed field holds an array, the document gets one entry per distinct
  element. At most one field of a compound index may hold an array in any one document; a second
  is `DocError::ParallelArrays { index }`, because entries for two arrays would be their cross
  product, and its size would grow with the product of their lengths.
- **Too long:** an entry whose key would pass `Limits::max_key_bytes` fails the write with
  `DocError::KeyTooLong { index }`.
- **Maintenance:** each insert, replace, update, and delete computes the document's old and new
  entries for every index and writes only the difference, in the same transaction.
- **Building:** an index created on a collection that already has documents starts in the state
  `Building { resume_after }`, stored in the catalog. `build_step(tx, def, batch)` adds entries
  for the next `batch` documents in `_id` order and moves `resume_after` forward. The facade's
  maintenance thread calls it in short write transactions (M6.6). Writes to documents at or before
  `resume_after` maintain their entries; later documents get theirs when the build reaches them. A
  crash resumes the build from `resume_after`. The planner ignores an index until it is `Ready`.

## Operations

```rust
impl Collection<'_> {
    // M6.2
    pub fn insert(&mut self, doc: Value) -> Result<Value, DocError>; // returns the `_id`
    pub fn get(&self, id: &Value) -> Result<Option<Value>, DocError>;
    pub fn replace(&mut self, id: &Value, doc: Value) -> Result<bool, DocError>;
    pub fn delete_by_id(&mut self, id: &Value) -> Result<bool, DocError>;
    // M6.3
    pub fn find(&self, filter: &Value) -> Result<Find<'_>, DocError>;
    pub fn count(&self, filter: &Value) -> Result<u64, DocError>;
    pub fn delete(&mut self, filter: &Value, many: Many) -> Result<u64, DocError>;
    // M6.4
    pub fn update(&mut self, filter: &Value, update: &Value, options: UpdateOptions)
        -> Result<UpdateResult, DocError>;
}
```

- A collection opened in a read transaction offers only the reading methods.
- `insert` fails with `DocError::DuplicateId` when the `_id` exists. `replace` keeps the stored
  `_id`, and fails with `DocError::IdChanged` if the new document names another one.
- `update` applies the operators in `docs/subsystems/expressions.md` to the first matching
  document, or to every one with `UpdateOptions { many: Many::All, .. }`. With `upsert: true` and
  no match, it inserts a document built from the filter's equality fields with the update applied.
  An update that touches `_id` is `DocError::IdChanged`.
- A failed operation, whatever the reason, changes nothing in the transaction: every check runs
  before the first key is written.
- `count` with the empty filter `{}` reads the count key; any other filter counts matches.

`find` returns a builder (M6.3), and `hint` and `explain` come with the planner (M6.5):

```rust
collection
    .find(&query!({ "author": "ana" }))?
    .project(&["title", "published"])
    .sort("published", Order::Desc)
    .skip(0)
    .limit(20)
    .hint("by_author_date") // M6.5
    .collect_values()?;
```

- Results stream through an iterator bound to the transaction's snapshot. Nothing is held in
  memory unless a sort needs it.
- A sort that no index provides runs in memory. With `limit(n)`, it keeps only the best `n`
  documents. Without a limit it holds at most `Limits::max_results` documents, and one more is a
  limit error that names the sort fields, so the caller knows which index would help.
- Ties in a sort are broken by `_id`, ascending, so results come in the same order every time.

## The planner

Planned for M6.5. A planner chooses how to run a query: which index to read, and which part of
it. This one follows fixed rules instead of estimating costs (ADR-0014):

1. With `.hint(index)`, use that index. If it can't serve the filter, return
   `DocError::BadHint { index }`.
2. Otherwise, compute `Filter::index_bounds` for each ready index, and prefer, in order:
   1. the index with the most fields bounded by equality;
   2. then one with a range on the next field;
   3. then one whose order also gives the requested sort;
   4. then the one with fewer fields, and then the first by name.
3. If no index bounds the filter but one gives the requested sort, scan that index in order.
   Otherwise, scan the collection.
4. An `$or` whose every branch has bounds on some index runs one index scan per branch and drops
   repeated `_id`s, holding at most `Limits::max_results` of them.
5. Every candidate document is checked against the full filter, so a plan can be slow but never
   wrong.

`explain()` returns a `Plan`: the chosen index or the collection scan, its bounds, and every
candidate index with the reason it lost. M6.5 also measures the indexed-equality budget in
`docs/00-overview.md`, with a workload in `bench/`.

## Errors

`DocError` will keep the kinds in "Errors" in `docs/01-architecture.md` apart:

- invalid input: `InvalidId`, `NotAnObject`, `DuplicateId`, `DuplicateKey { index, key }`,
  `ParallelArrays { index }`, `IdChanged`, `BadHint { index }`, and `Expr(ExprError)` for a query
  or update that doesn't parse;
- limit: `KeyTooLong { index }` and `Limit(LimitError)`;
- corruption, I/O, and halted: passed through from `softshell-txn` unchanged.

## Invariants

1. Index consistency: for every document and every ready index, exactly the entries derived from
   the document exist, and every entry points to a document that derives it.
2. No two documents derive the same key in a unique index.
3. For any filter, sort, skip, and limit, `find` returns the same documents in the same order
   under every plan the planner can choose, and the same as a full scan with the filter.
4. A failed operation changes nothing in the transaction.
5. A stored `_id` never changes.
6. `get` returns a document identical to the one inserted, with the generated `_id` added when the
   caller left it out.
7. The count key equals the number of documents and their total SDOC bytes.
8. No operation holds more than `Limits::max_results` documents in memory.
9. An index build interrupted by a crash resumes, and ends consistent (invariant 1).

## Tests

Unit tests will sit in `crates/documents/src/`, and model, table, and crash tests in
`crates/documents/tests/`. A model test runs random operations against the crate and against a
plain `Vec<Value>`, and compares every result.

| Invariant | Test | Added by |
| :- | :- | :- |
| 4, 5, 6 | `failed_insert_changes_nothing`, `replace_cannot_change_id`, and `get_returns_inserted_document` | M6.2 |
| 3, 7 | Model test `collection_matches_model`: inserts, replaces, and deletes, then `find` and `count` against a naive filter and sort, before and after reopening the same `MemVfs` | M6.3, extended in M6.4 and M6.5 |
| 8 | `sort_without_index_respects_max_results` | M6.3 |
| 4, 5 | `update_cannot_change_id` and `failed_update_changes_nothing` | M6.4 |
| 1 | `check_collection`, which `softshell check` will also run (M6.6), called after every step of the model test | M6.5 |
| 2 | `unique_index_rejects_int_and_float_equal`, `unique_index_missing_fields_collide_unless_sparse`, and `multikey_unique_dedups_within_a_document` | M6.5 |
| 1 | `parallel_arrays_rejected` and `key_too_long_rejected` | M6.5 |
| 3 | `planner_picks_expected_index`: a table of filter, sort, and index set against the expected plan; the model test runs with and without each index | M6.5 |
| 9 | `index_build_resumes_after_crash`, which crashes the build at every sync point with `FaultVfs` | M6.5 |
| 3 | `op_counts::indexed_find_reads_only_matching_entries`: over a counting `MemVfs` and 100,000 documents, an equality `find` on an indexed field reads only the matching index entries and their documents, never a collection scan | M6.5 |

This crate adds no decoder of its own. The SDOC and keycode decoders that read its keys are fuzzed
in `softshell-codec` (`docs/subsystems/codec.md`), and query and update documents in
`softshell-expr` (`docs/subsystems/expressions.md`).
