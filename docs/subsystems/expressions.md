# Subsystem: `softshell-expr`

`softshell-expr` will turn query documents into typed filters, projections, sorts, and updates,
and evaluate them over `Value`s. A query document is itself a `Value`, such as
`{ "tags": "ocean", "year": { "$gte": 2020 } }`, that names the fields to test and how to test
them. The crate will parse each one once into an abstract syntax tree (AST): a tree of Rust enums
that the rest of the engine matches on, so no text is read again while a query runs. It will
guarantee that parsing and evaluation never panic on any input, that every query stays within
`Limits`, and that the index bounds it computes never leave out a document the full filter
accepts. ADR-0014 (queries are documents parsed into a typed tree, with a rule-based planner)
chose this design, ADR-0013 (the value model, SDOC, and keycode) defines the values and the order
it compares them in, and ADR-0017 (limits on every input) bounds it. `softshell-documents` will
use all of it (`docs/subsystems/documents.md`); `softshell-graph` will use filters on node and edge
properties (`docs/subsystems/graph.md`).

## Why query documents and a typed tree

- A query language with its own text syntax needs a lexer, a grammar, error messages, and a
  second parser to fuzz. Query documents reuse the JSON parser, `value!`, and `query!` from
  `softshell-codec` (M0.5), so callers build queries the same way they build documents.
- Parsing once into a typed tree rejects an unknown operator or a wrong argument type before any
  data is read, with an error that names the path and the operator. The evaluator then never meets
  a case it doesn't handle.
- There are no regular expressions and no scripting. A crafted regular expression can take
  exponential time on some inputs (catastrophic backtracking), and scripting would need an
  interpreter with a sandbox of its own. `$prefix` covers the common "starts with" case, and an
  index can serve it.
- The trade-off: no joins, no computed fields, and fewer operators than MongoDB's query language,
  which this one resembles. Aggregation, such as grouped counts and sums, is in the backlog of
  `docs/roadmap.md`.

## Paths

Planned for M6.1.

- A path is a dot-separated list of field names, such as `author.name`. A segment written as a
  decimal number with no leading zeros, such as the `0` in `tags.0`, indexes an array.
- A path has 1–32 segments (`MAX_PATH_SEGMENTS`). An empty segment or one that starts with `$` is
  an error. A field whose name contains a dot can't be reached by a path.
- When a path meets an array and the next segment isn't an index, it visits every element
  (array fan-out), as MongoDB does. So `{ "tags": "rust" }` matches `{ "tags": ["go", "rust"] }`.
  A test on an array field also compares the whole array, so `{ "tags": ["go", "rust"] }` matches
  it too.

```rust
pub struct Path {
    segments: Vec<Segment>, // 1..=MAX_PATH_SEGMENTS
}

pub enum Segment {
    Field(String),
    Index(usize),
}

impl Path {
    pub fn parse(text: &str) -> Result<Path, ExprError>;
    /// Every value the path reaches in `doc`, after array fan-out, in document order.
    pub fn resolve<'v>(&self, doc: &'v Value) -> Resolved<'v>;
}
```

## Filters

Planned for M6.1. These are the only operators the parser accepts (ADR-0014):

| Operator | Matches when |
| :- | :- |
| `{ "f": v }` or `{ "f": { "$eq": v } }` | A value at `f` equals `v` in the value order, where `5` equals `5.0`. `{ "f": null }` also matches a missing field |
| `$ne` | No value at `f` equals the operand; a missing field matches |
| `$gt`, `$gte`, `$lt`, `$lte` | A value at `f` compares as asked, within one type class only, so `{ "$gt": 5 }` never matches a string |
| `$in`, `$nin` | A value at `f` is (`$in`) or no value is (`$nin`) in the operand list |
| `$exists` | The field is present (`true`) or absent (`false`) |
| `$type` | A value at `f` has the named type: `"null"`, `"bool"`, `"number"` (an int or a float), `"int"`, `"float"`, `"string"`, `"bytes"`, `"timestamp"`, `"id"`, `"array"`, or `"object"` |
| `$prefix` | A string at `f` starts with the operand's UTF-8 bytes; other types never match |
| `$and`, `$or` | Every filter, or at least one, in a non-empty list matches |
| `$not` | Inside a field, the operator document doesn't match; at the top level, the whole filter doesn't match |

- The type classes for ordered comparisons follow the value order in `docs/subsystems/codec.md`:
  null, bool, number, string, bytes, ID, timestamp, array, and object. Numbers compare by
  mathematical value, and the one canonical NaN equals itself and sorts after every other number
  (ADR-0013).
- Several operators on one field, such as `{ "$gte": 1, "$lt": 5 }`, all have to match.
- The parser sorts and deduplicates each `$in` and `$nin` list, so a membership test is a binary
  search. A list counts against `Limits::max_entries`.
- Nesting counts against `Limits::max_depth`, in the parser and in the evaluator, so a deeply
  nested `$and` returns a limit error instead of overflowing the stack.
- An unknown operator, a `$` key where a field name belongs, a field name where only operators
  belong, or an operand of the wrong type is an `ExprError::Invalid` that names the path and the
  operator.

```rust
pub enum Filter {
    All, // the empty query document `{}`
    And(Vec<Filter>),
    Or(Vec<Filter>),
    Not(Box<Filter>),
    Field { path: Path, test: Test },
}

pub enum Test {
    Eq(Value),
    Ne(Value),
    Cmp(CmpOp, Value), // CmpOp: Gt, Gte, Lt, Lte
    In(SortedValues),
    Nin(SortedValues),
    Exists(bool),
    Type(TypeSet),
    Prefix(String),
    Not(Box<Test>),
    Every(Vec<Test>), // several operators on one field
}

impl Filter {
    pub fn parse(query: &Value, limits: &Limits) -> Result<Filter, ExprError>;
    pub fn matches(&self, doc: &Value) -> bool;
}
```

`matches` will read fields by path without copying the document, and won't allocate to compare
two scalars. Reading fields straight from SDOC bytes, without decoding the whole document, is an
option for M6.5 if the indexed-query budget in `docs/00-overview.md` needs it.

## Index bounds

Planned for M6.5, in this crate. A secondary index is a sorted set of keys built from chosen
fields of each document (`docs/subsystems/documents.md`). The planner asks each index which of its
keys a filter could need:

```rust
pub struct IndexField {
    pub path: Path,
    pub order: Order, // Asc or Desc
}

/// Keycode byte ranges, ascending and disjoint, that contain every key the filter can match.
pub struct Bounds {
    pub ranges: Vec<KeyRange>,
}

impl Filter {
    pub fn index_bounds(&self, fields: &[IndexField], sparse: Sparse) -> Option<Bounds>;
}
```

- The bounds cover the longest prefix of index fields that the filter tests for equality (or
  `$in`, which gives one point range per listed value), plus at most one range on the next field.
- A comparison's range stays inside its type class, because keycode starts each value with its
  type's tag byte. `{ "$gt": 5 }` becomes the range from the first key after 5 to the end of
  the numbers.
- `$ne`, `$nin`, `$not`, and `$exists: false` give no bound on their field. Neither does a test
  that can match a missing field, such as `{ "f": null }`, on a sparse index, which has no entry
  for a document without the field.
- The bounds may include keys the filter rejects, but never leave out one it accepts. The
  documents crate checks every candidate with the full filter, so a plan can be slow but never
  wrong.

## Projections and sorts

Planned for M6.1; `find` uses them from M6.3.

- A projection either includes fields, `{ "title": 1, "author.name": 1 }`, or excludes them,
  `{ "body": 0 }`, but doesn't mix the two. `_id` is the one exception: it's included unless the
  projection says `{ "_id": 0 }`.
- A sort is a list of 1–8 `(path, Order)` pairs. Values compare in the value order, a missing
  field sorts as null, and an array sorts by its whole value.

```rust
impl Projection {
    pub fn parse(spec: &Value, limits: &Limits) -> Result<Projection, ExprError>;
    pub fn apply(&self, doc: &Value) -> Value;
}

impl SortSpec {
    pub fn parse(spec: &Value, limits: &Limits) -> Result<SortSpec, ExprError>;
    pub fn compare(&self, a: &Value, b: &Value) -> std::cmp::Ordering;
}
```

## Updates

Planned for M6.4. An update document lists operators, each with the paths it changes:
`{ "$set": { "title": "Tide pools" }, "$inc": { "views": 1 } }`.

| Operator | Effect |
| :- | :- |
| `$set` | Sets the value at the path, creating missing objects along it. An array index past the end is an error |
| `$unset` | Removes the field; a missing field is no change |
| `$inc` | Adds a number. Int plus int that overflows is `ExprError::Overflow`, never a wraparound; int plus float gives a float; a missing field is set to the operand; any other type is `ExprError::TypeMismatch` |
| `$push` | Appends one value to an array (an array operand is appended as one element); a missing field becomes a one-element array |
| `$pull` | Removes every array element equal to the operand, or, when the operand is an operator document such as `{ "$gte": 5 }`, every element that matches it |

- Two operators may not touch the same path, or a path and one of its prefixes, such as `a` and
  `a.b`. The parser rejects that, because the result would depend on the order they run in.
- `apply` either applies every operator or returns an error and leaves the document as it was.
- An array that grows past `Limits::max_entries` is a limit error. The documents crate checks the
  encoded size against `Limits::max_document_bytes` and rejects any update that touches `_id`,
  using `Update::paths`.

```rust
pub struct Update {
    ops: Vec<(Path, UpdateOp)>,
}

pub enum UpdateOp {
    Set(Value),
    Unset,
    Inc(Number),
    Push(Value),
    Pull(PullMatch), // a value, or a Test
}

impl Update {
    pub fn parse(update: &Value, limits: &Limits) -> Result<Update, ExprError>;
    pub fn apply(&self, doc: &mut Value) -> Result<Changed, ExprError>;
    pub fn paths(&self) -> impl Iterator<Item = &Path>;
}
```

## Errors

`ExprError` will have the kinds listed in "Errors" in `docs/01-architecture.md`:

- invalid input: `Invalid { path, operator, reason }`, `TypeMismatch { path, expected, found }`,
  and `Overflow { path }`;
- limit: `Limit(LimitError)`, naming the limit and its value.

The crate reads no files, so it has no corruption or I/O errors.

## Invariants

1. Parsing never panics and never overflows the stack. Any query document past `Limits` returns a
   limit error.
2. Only the operators in "Filters" and "Updates" parse. Every other form returns an error that
   names the path and the operator.
3. `matches` never panics, and gives the same answer for the same filter and document.
4. Equality follows the value order: `5` equals `5.0`, and the canonical NaN equals itself.
5. Ordered comparisons never match a value of another type class.
6. A top-level `$not` matches exactly the documents its filter doesn't.
7. Index bounds are sound: when `f.matches(d)`, some index key derived from `d` lies inside
   `f.index_bounds(fields, sparse)`.
8. `apply` applies every operator or changes nothing.
9. `$inc` never wraps around.
10. An include projection keeps only the named paths and `_id`. An exclude projection keeps
    everything except the named paths.

## Tests

Unit tests will sit beside the code in `crates/expr/src/`, and table and property tests in
`crates/expr/tests/`. Property tests use `softshell_core::testing::check`.

| Invariant | Test | Added by |
| :- | :- | :- |
| 1 | `deep_nesting_returns_limit_error` (an `$and` nested 10,000 levels deep); the fuzz target `query_doc` | M6.1 |
| 2 | `parse_accepts_every_operator` and `parse_rejects_each_invalid_form`, two tables | M6.1 |
| 3, 4, 5 | `evaluate_table`: documents × filters with expected results, covering arrays, missing fields, mixed types, `5` and `5.0`, and NaN | M6.1 |
| 5 | Property `cmp_never_crosses_type_classes` | M6.1 |
| 6 | Property `not_is_the_complement` | M6.1 |
| 7 | Property `index_bounds_are_sound`, over generated documents, filters, and index definitions, sparse and not | M6.5 |
| 8 | Property `failed_update_leaves_document_unchanged` | M6.4 |
| 9 | `inc_overflow_is_an_error` | M6.4 |
| 2, 8 | `update_table`: each operator's effects and errors; the fuzz target `update_doc` | M6.4 |
| 10 | `projection_table` | M6.1 |

The fuzz targets will live in `fuzz/` (`softshell-fuzz`), with seeds in
`fuzz/corpus/query_doc/` and `fuzz/corpus/update_doc/`, and run under `cargo xtask fuzz-smoke`
(M0.7). Each target turns arbitrary bytes into a `Value`, parses it, and evaluates or applies the
result against a fixed document. It fails if anything panics.
