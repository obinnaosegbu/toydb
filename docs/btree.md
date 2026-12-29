# B+ Tree

`BPlusTree` is ToyDB’s ordered key-value index, with variable-size byte-string keys and values. It accesses pages through `NodeStorage`.

## Structure

- **Leaf nodes** hold key-value entries in sorted order, plus a `next_leaf` link.
- **Internal nodes** hold a first child and `(key, child)` entries. Each child covers keys `>= key`.
- The tree keeps the current `root_page_id` in memory.

## Operations

| Method | Behaviour |
| --- | --- |
| `new(storage, root, txn)` | Opens at `root`. If `None`, creates an empty leaf root in its own transaction. |
| `search(key)` | Returns `Some(value)` or `None`. |
| `insert(key, value, txn_id)` | Inserts into the target leaf, splitting as needed. |
| `remove(key, txn_id)` | Returns `false` if the key is absent. Rebalances if needed. |
| `root_page_id()` | Returns the current root. It can change after `insert` or `remove`. |
| `validate()` | Checks structural invariants (for tests and debugging). |

`insert` and `remove` do not begin or commit transactions. The caller does.

## Insertion

1. Descend to the leaf and insert.
2. If the leaf fits in a page, write it.
3. Otherwise split it, possibly into more than two leaves. The original page stays leftmost.
4. Allocate the new leaves from right to left, so each `next_leaf` is known when written.
5. Insert each separator into the parent, left to right. The path is recomputed each time because an earlier insert may have split an ancestor.
6. Parent splits propagate upward. Splitting the root creates a new root.

## Deletion

1. Descend, recording each ancestor and child index.
2. Remove the entry and write the leaf. Stop if it is the root or not underfull.
3. Pair it with its left sibling, or its right sibling if it is the first child.
4. **Merge:** write the left node, remove the separator from the parent, then check the parent for underflow.
5. **Redistribute:** write both nodes and replace the separator. A longer separator can split the parent.
6. A root with no keys is replaced by its only child.

## Invariants checked by `validate()`

- Keys are strictly sorted within each node.
- Keys left of a separator are smaller than it. Keys to its right are greater or equal.
- No node overflows, and no page appears twice.
- Internal nodes have a first child and at least one key.
- Only the root leaf may be empty.
- All leaves are at the same depth, and leaf links match key order.

It does **not** check for underfull nodes.

## Guarantees and limitations

- **Concurrency:** none within the tree. All operations, except `search`, take `&mut self`.
- **Atomicity:** one operation may write several pages. Making that atomic depends on the transaction and recovery layers, not this module.
- **Root changes:** this module does not persist or log `root_page_id`. An abort or failed operation does not restore it.
- **Page reclamation:** pages dropped by a merge or root collapse are not freed here.
- **Underflow:** parents are rechecked after merges and redistribution. A greedy leaf split can still produce an underfull leaf.
- **Corruption:** a missing child pointer panics. An unexpected node type returns `UnsupportedOperation`.
- **Range scans:** leaves are linked, but the tree has no scan method yet.

## Node sizes

Nodes split when entries exceed the usable page space and are underfull below a quarter of it. Keys are 1 to 255 bytes. Leaf siblings merge outright at up to three quarters of a page, and otherwise are redistributed; internal siblings do the same.

## Logging

`NodeStorage` logs a full before and after image of each changed page before updating the cached copy.
