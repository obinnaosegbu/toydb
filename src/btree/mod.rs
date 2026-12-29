#![doc = include_str!("../../docs/btree.md")]

/// The tree: search, insert, remove and validation.
pub mod bplus_tree;
/// A node that is either a leaf or internal.
pub mod btree_node;
/// Separator keys and child pointers.
pub mod internal_node;
/// Key-value entries and the leaf chain.
pub mod leaf_node;
/// Reading, writing and logging nodes as pages.
pub mod node_storage;
/// The one-byte node tag.
pub mod node_type;
/// On-page byte layout.
pub mod serialization;
