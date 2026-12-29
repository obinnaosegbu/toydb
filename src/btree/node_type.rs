//! The one-byte tag that says what kind of node a page holds.

/// Kind of B+ tree node.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum NodeType {
    Internal,
    Leaf,
}

impl NodeType {
    /// Returns the on-disk tag. Changing these values breaks existing files.
    pub fn to_byte(self) -> u8 {
        match self {
            NodeType::Internal => 0,
            NodeType::Leaf => 1,
        }
    }

    /// Decodes an on-disk tag, or `None` if it is unknown.
    pub fn from_byte(value: u8) -> Option<Self> {
        match value {
            0 => Some(NodeType::Internal),
            1 => Some(NodeType::Leaf),
            _ => None,
        }
    }
}
