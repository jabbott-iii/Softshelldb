# Subsystem: `softshell-graph`

`softshell-graph` will store property graphs: graphs whose nodes and edges each carry a label and
an object of named properties. Each graph will live in a keyspace of its own (ADR-0012, one
ordered key space with keyspaces as prefixes). Every edge will be stored as one record plus one
adjacency key in each direction, so a node's neighbors are one prefix scan (ADR-0015). The crate
will answer neighbor queries, breadth-first and depth-first traversals, and shortest paths, each
bounded by `Limits` (ADR-0017, limits on every input), and filter nodes and edges with query
documents from `softshell-expr` (ADR-0014). It will guarantee that every edge's adjacency keys
exist exactly while the edge does, so traversals never see half an edge.

## Why one key per edge direction

A node's adjacency is the set of edges that touch it. Graph queries mostly ask for it: "the nodes
this one links to", often for one edge label and one direction.

- Storing each node's adjacency as one value would make a node with many edges one large value,
  rewritten in full on every edge change, and read in full even when the query wants one label.
- With one key per edge direction (ADR-0015), adding or removing an edge writes three keys
  whatever the node's degree, and a neighbor query for one label reads only that label's keys, in
  order, without reading any edge record.
- Keeping an incoming key as well as an outgoing one costs one more key per edge, but without it,
  "who links to this node" would need a full scan.
- Removing a node must also remove every edge that touches it, which can be many keys. The crate
  bounds that work (see "Operations").

## The model

Planned for M7.1.

- **Node:** an ID, a label, and properties. The ID is a caller-supplied int, string, bytes, or ID,
  or a new `Id` from the facade's `IdGenerator` (`softshell_core::id`) when the caller asks for
  one. The label is UTF-8 text of 1–128 bytes, and the properties are an object. A node's label
  doesn't change after it is added.
- **Edge:** an ID (always a new `Id`), a source node, a target node, a label, and properties.
  Edges are directed, but queries may follow them in either direction. Several edges with the
  same label between the same two nodes are allowed, and so are edges from a node to itself (self
  loops).
- A node's ID may equal a document's `_id`, so an application can join a node to its document.
  The data models never depend on each other (ADR-0005, layered crates), so this crate doesn't
  check that the document exists; the facade joins them (`docs/subsystems/facade.md`, M7.4).
- The facade owns the catalog and hands this crate a `GraphDef` with the graph's keyspace. Tests
  will run graphs against `TxnDb::open_in_memory()` from `softshell-txn`, with no facade.

## Key layout

Planned for M7.1. In the graph's keyspace `ks`:

```text
ks ++ 0x01 ++ keycode(node_id)                                            →  SDOC { label, props }
ks ++ 0x02 ++ keycode(edge_id)                                            →  SDOC { from, to, label, props }
ks ++ 0x03 ++ keycode(from) ++ keycode(label) ++ keycode(to) ++ keycode(edge_id)  →  empty (outgoing)
ks ++ 0x04 ++ keycode(to) ++ keycode(label) ++ keycode(from) ++ keycode(edge_id)  →  empty (incoming)
ks ++ 0x05 ++ keycode(label) ++ keycode(node_id)                          →  empty (label index)
ks ++ 0x06 ++ "counts"                                                    →  a version byte, then node and edge counts as varints
```

- The outgoing edges of a node are the keys under `ks ++ 0x03 ++ keycode(node)`, and those with
  one label are under `ks ++ 0x03 ++ keycode(node) ++ keycode(label)`. Incoming edges work the
  same way under `0x04`.
- Keycode elements are prefix-free, so a prefix ends exactly at an element boundary
  (`docs/subsystems/codec.md`).

## Operations

Planned for M7.1, except where noted.

```rust
impl Graph<'_> {
    pub fn add_node(&mut self, id: &Value, label: &str, props: Value) -> Result<(), GraphError>;
    pub fn new_node(&mut self, label: &str, props: Value) -> Result<Value, GraphError>; // a new `Id`
    pub fn node(&self, id: &Value) -> Result<Option<Node>, GraphError>;
    pub fn update_node(&mut self, id: &Value, update: &Value) -> Result<bool, GraphError>;
    pub fn remove_node(&mut self, id: &Value) -> Result<bool, GraphError>;

    pub fn add_edge(&mut self, from: &Value, to: &Value, label: &str, props: Value)
        -> Result<Value, GraphError>; // returns the edge ID
    pub fn edge(&self, id: &Value) -> Result<Option<Edge>, GraphError>;
    pub fn update_edge(&mut self, id: &Value, update: &Value) -> Result<bool, GraphError>;
    pub fn remove_edge(&mut self, id: &Value) -> Result<bool, GraphError>;

    // M7.2
    pub fn neighbors(&self, node: &Value, direction: Direction, label: Option<&str>)
        -> Result<Neighbors<'_>, GraphError>; // yields (edge ID, neighbor ID)
    pub fn nodes_with_label(&self, label: &str) -> Result<NodeIds<'_>, GraphError>;
    pub fn traverse(&self, start: &Value, spec: &Traversal) -> Result<Traversed, GraphError>;
    // M7.3
    pub fn shortest_path(&self, from: &Value, to: &Value, spec: &PathSpec)
        -> Result<PathResult, GraphError>;
}
```

- `add_node` fails with `GraphError::NodeExists` when the ID is taken. `add_edge` fails with
  `GraphError::NoSuchNode` unless both nodes exist.
- `update_node` and `update_edge` apply an update document (`docs/subsystems/expressions.md`) to
  the properties.
- `remove_node` removes the node and every edge that touches it, with their adjacency and label
  keys, in the calling transaction. A node with more incident edges than `Limits::max_entries`
  returns a limit error and changes nothing; the caller removes edges in smaller transactions
  first.
- A failed operation changes nothing in the transaction.
- `neighbors` with `Direction::Out` or `Direction::In` yields edges in keycode order of label,
  neighbor, and edge ID. `Direction::Both` yields the outgoing edges, then the incoming ones, and
  each edge once, so a self loop appears once.

## Traversals

Planned for M7.2. Breadth-first search (BFS) visits every node one edge away from the start, then
every node two edges away, and so on. Depth-first search (DFS) follows one path as far as it can
before going back to try the next.

```rust
let spec = Traversal::bfs()
    .direction(Direction::Out)
    .labels(["links_to"])
    .max_depth(3)
    .max_visited(10_000)
    .node_filter(query!({ "label": "note" }))
    .edge_filter(query!({ "props.weight": { "$gte": 0.5 } }))
    .with_paths();
```

- Filters see a node as `{ "id": …, "label": …, "props": { … } }` and an edge as
  `{ "id": …, "from": …, "to": …, "label": …, "props": { … } }`. The traversal follows only edges
  that pass the edge filter, and yields only nodes that pass the node filter; a node that fails it
  isn't expanded further.
- `max_depth` defaults to 3, and `max_visited` to 10,000. Asking for more than
  `Limits::max_traversal_depth` or `Limits::max_visited_nodes` is a limit error before the
  traversal starts. Reaching the traversal's own `max_depth` or `max_visited` ends it early, with
  `truncated: true` in the result, which isn't an error.
- Each result is a `Visit` with the node ID, its depth, the edge it was reached by, and, with
  `.with_paths()`, the edge IDs from the start.
- The set of visited nodes uses the standard library's `HashSet`, whose hashing is seeded at
  random, because node IDs may come from an attacker. Its size is bounded by `max_visited`, and so
  is the memory for paths, which are kept as one parent pointer per visited node.
- M7.2 also measures the graph 2-hop budget in `docs/00-overview.md`, with a workload in `bench/`.

## Shortest paths

Planned for M7.3. `PathSpec` takes the same direction, labels, edge filter, and `max_visited` as a
traversal.

- **Unweighted:** a BFS from `from` that stops at `to`, giving a path with the fewest edges.
- **Weighted:** with `PathSpec::weight("cost")`, Dijkstra's algorithm, which repeatedly settles the
  unsettled node with the smallest known distance from the start, using a priority queue. It gives
  the path with the smallest total weight, and is correct only when every weight is non-negative.
  So the named property must be a finite, non-negative int or float on every edge followed; a
  missing, negative, NaN, or infinite weight, or a total that overflows to infinity, is
  `GraphError::InvalidWeight { edge }`.
- Ties between equal paths are broken by the keycode order of node IDs, so the same graph gives
  the same path every time.
- Settling more than `max_visited` nodes ends the search with
  `PathResult::NotFound { truncated: true }`. A search that runs out of nodes gives
  `PathResult::NotFound { truncated: false }`.

## Errors

`GraphError` will keep the kinds in "Errors" in `docs/01-architecture.md` apart:

- invalid input: `InvalidId`, `InvalidLabel`, `NodeExists`, `NoSuchNode`, `NoSuchEdge`,
  `InvalidWeight { edge }`, and `Expr(ExprError)` for a filter or update that doesn't parse;
- limit: `Limit(LimitError)`;
- corruption, I/O, and halted: passed through from `softshell-txn` unchanged.

## Invariants

1. Every edge record has exactly one outgoing and one incoming adjacency key, every adjacency key
   has its edge record, and both ends of every edge exist.
2. Every node has exactly one label-index key, and every label-index key has its node.
3. The counts key equals the number of nodes and edges.
4. After `remove_node`, no edge record, adjacency key, or label-index key mentions the node.
5. A failed operation changes nothing in the transaction.
6. `neighbors` returns exactly the matching edges, in keycode order of label, neighbor, and edge
   ID.
7. A traversal yields each node at most once, never more than `max_visited` nodes, and none deeper
   than `max_depth`. A BFS yields nodes in order of depth.
8. A shortest path connects its ends edge by edge, and no path with fewer edges, or with a smaller
   total weight, exists within the same direction, labels, and filter.
9. The same graph and the same query give the same results in the same order.

## Tests

Unit tests will sit in `crates/graph/src/`, and model, property, and limit tests in
`crates/graph/tests/`. A model test runs random operations against the crate and against plain
`BTreeMap` adjacency maps, and compares every result.

| Invariant | Test | Added by |
| :- | :- | :- |
| 1, 2, 3, 5 | Model test `graph_matches_model`: random node and edge adds, updates, and removes, before and after reopening the same `MemVfs`; `check_graph` runs after every step | M7.1 |
| 1, 2, 3 | `check_graph`, which `softshell check` will also run (M7.4) | M7.1 |
| 4 | `remove_node_with_10000_edges_leaves_no_keys` | M7.1 |
| 5 | `remove_node_over_entry_limit_changes_nothing` | M7.1 |
| 6 | The model test extended with `neighbors` in each direction, with and without a label | M7.2 |
| 7 | `traversal_stops_at_max_visited` on a complete graph of 1,000 nodes; property `bfs_yields_nodes_by_depth` | M7.2 |
| 6 | `op_counts::neighbors_read_only_adjacent_keys`: a neighbor query with a label reads only that node's adjacency keys for that label and direction, whatever the graph's size | M7.2 |
| 8 | Property `shortest_path_matches_brute_force`, unweighted and weighted, on random graphs of up to 12 nodes | M7.3 |
| 8 | `invalid_weight_is_an_error`, for a missing, negative, NaN, and infinite weight | M7.3 |
| 9 | Property `queries_are_deterministic`: each query runs twice, and again after reopening the same `MemVfs`, and gives the same results in the same order | M7.3 |

This crate adds no decoder of its own. The SDOC and keycode decoders that read its keys are fuzzed
in `softshell-codec` (`docs/subsystems/codec.md`), and filter and update documents in
`softshell-expr` (`docs/subsystems/expressions.md`).
