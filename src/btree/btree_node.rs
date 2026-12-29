//! A single type for either kind of node, so a page can be read before its kind
//! is known.

use crate::{
    btree::{internal_node::InternalNode, leaf_node::LeafNode, node_type::NodeType},
    errors::{DbError, Result},
};

/// A decoded B+ tree node.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum BTreeNode {
    Internal(InternalNode),
    Leaf(LeafNode),
}

impl BTreeNode {
    /// The kind of this node.
    pub fn node_type(&self) -> NodeType {
        match self {
            BTreeNode::Internal(_) => NodeType::Internal,
            BTreeNode::Leaf(_) => NodeType::Leaf,
        }
    }

    /// Mutably borrows the leaf.
    ///
    /// # Errors
    ///
    /// Returns `UnsupportedOperation` if this is an internal node.
    pub fn leaf_node(&mut self) -> Result<&mut LeafNode> {
        match self {
            BTreeNode::Leaf(node) => Ok(node),
            BTreeNode::Internal(_) => Err(DbError::UnsupportedOperation),
        }
    }

    /// Mutably borrows the internal node.
    ///
    /// # Errors
    ///
    /// Returns `UnsupportedOperation` if this is a leaf.
    pub fn internal_node(&mut self) -> Result<&mut InternalNode> {
        match self {
            BTreeNode::Leaf(_) => Err(DbError::UnsupportedOperation),
            BTreeNode::Internal(node) => Ok(node),
        }
    }
}
