//! Internal nodes: a first child followed by `(separator, child)` entries.
//! The child after a separator holds keys greater than or equal to it.

use crate::{
    btree::node_type::NodeType,
    errors::{DbError, Result},
    page::{PAGE_HEADER_SIZE, PAGE_SIZE, PageId},
};

/// Bytes used to store a key's length.
const KEY_LEN_SIZE: usize = 1;
const CHILD_ID_SIZE: usize = 8;
const ENTRY_OVERHEAD: usize = KEY_LEN_SIZE + CHILD_ID_SIZE;
const MAX_KEY_LEN: usize = u8::MAX as usize;
/// Node type (1), key count (2) and first child (8).
const INTERNAL_PAGE_HEADER_SIZE: usize = 11;

/// Bytes available for entries.
const USABLE: usize = PAGE_SIZE - PAGE_HEADER_SIZE - INTERNAL_PAGE_HEADER_SIZE;
/// Below this a non-root node is underfull.
const MIN_USED: usize = USABLE / 4;
/// Siblings merge only if the result is no larger than this, which leaves room
/// so the next insert does not immediately split it again.
const MERGE_LIMIT: usize = USABLE * 3 / 4;

/// A routing node of the tree.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct InternalNode {
    pub(super) header: InternalPageHeader,
    pub(super) entries: Vec<InternalEntry>,
}

/// Header fields of an internal node.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct InternalPageHeader {
    node_type: NodeType,
    num_keys: u16,
    first_child: Option<PageId>,
}

/// A separator and the child to its right.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct InternalEntry {
    pub(super) key: Vec<u8>,
    pub(super) child: PageId,
}

/// Outcome of rebalancing two siblings.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum InternalRebalance {
    /// Everything moved into the left node; the right one is now unused.
    Merged,
    /// Both remain; holds the parent's new separator.
    Redistributed(Vec<u8>),
}

fn entry_size(entry: &InternalEntry) -> usize {
    ENTRY_OVERHEAD + entry.key.len()
}

fn total_size(entries: &[InternalEntry]) -> usize {
    entries.iter().map(entry_size).sum()
}

/// Picks the index of the entry to promote so both sides fit in a page and are
/// close in size.
///
/// The right side's size here includes the promoted entry, so the result can
/// lean slightly to one side.
fn balanced_promote(entries: &[InternalEntry]) -> Option<usize> {
    let total = total_size(entries);
    let mut left = 0;
    let mut best: Option<(usize, usize)> = None; // (index, imbalance)

    for i in 0..entries.len().saturating_sub(1) {
        left += entry_size(&entries[i]);
        if left > USABLE {
            break; // The left side only grows from here.
        }
        let right = total - left;
        if right <= USABLE {
            let imbalance = left.abs_diff(right);
            if best.map_or(true, |(_, b)| imbalance < b) {
                best = Some((i + 1, imbalance));
            }
        }
    }

    best.map(|(i, _)| i)
}

impl InternalNode {
    /// Creates a node with no children. Set the first child before use.
    pub fn new() -> Self {
        let header = InternalPageHeader {
            node_type: NodeType::Internal,
            num_keys: 0,
            first_child: None,
        };

        Self {
            header,
            entries: Vec::new(),
        }
    }

    /// Creates a node from parts. `entries` must already be sorted.
    pub fn with_first_child(first_child: PageId, entries: Vec<InternalEntry>) -> Self {
        let mut node = Self::new();
        node.header.first_child = Some(first_child);
        node.entries = entries;
        node.sync_num_keys();
        node
    }

    fn sync_num_keys(&mut self) {
        self.header.num_keys = self.entries.len() as u16;
    }

    /// Number of separators. There is one more child than this.
    pub fn num_keys(&self) -> usize {
        self.entries.len()
    }

    /// The child holding keys below the first separator.
    pub fn first_child(&self) -> Option<PageId> {
        self.header.first_child
    }

    /// Separator entries in key order.
    pub fn entries(&self) -> &[InternalEntry] {
        &self.entries
    }

    /// All child page IDs, left to right.
    pub fn children(&self) -> Vec<PageId> {
        let mut children = Vec::with_capacity(self.entries.len() + 1);
        if let Some(first) = self.header.first_child {
            children.push(first);
        }
        children.extend(self.entries.iter().map(|e| e.child));
        children
    }

    /// Bytes taken by entries, excluding headers.
    pub fn used_bytes(&self) -> usize {
        total_size(&self.entries)
    }

    /// Whether the entries no longer fit in a page.
    pub fn is_overflow(&self) -> bool {
        self.used_bytes() > USABLE
    }

    /// Whether a non-root node should be rebalanced.
    pub fn is_underfull(&self) -> bool {
        self.used_bytes() < MIN_USED
    }

    /// Sets the leftmost child.
    ///
    /// # Panics
    ///
    /// Panics if it is already set.
    pub fn set_first_child(&mut self, page_id: PageId) -> Result<()> {
        if self.header.first_child.is_some() {
            panic!("internal node first child already set")
        }

        self.header.first_child = Some(page_id);
        Ok(())
    }

    /// Inserts a separator with the child to its right. The node may overflow;
    /// the caller then splits it.
    ///
    /// # Errors
    ///
    /// Returns `InvalidKey` for an empty or over-long key and `DuplicateKey` if
    /// the separator exists.
    ///
    /// # Panics
    ///
    /// Panics if there is no first child.
    pub fn insert_separator(&mut self, separator: Vec<u8>, right_child: PageId) -> Result<()> {
        if self.header.first_child.is_none() {
            panic!("internal node has no first child")
        }

        if separator.is_empty() || separator.len() > MAX_KEY_LEN {
            return Err(DbError::InvalidKey);
        }

        // Position of the first separator not smaller than the new one.
        let index = self
            .entries
            .partition_point(|e| e.key.as_slice() < separator.as_slice());

        if index < self.entries.len() && self.entries[index].key == separator {
            return Err(DbError::DuplicateKey(separator));
        }

        self.entries.insert(
            index,
            InternalEntry {
                key: separator,
                child: right_child,
            },
        );
        self.sync_num_keys();

        Ok(())
    }

    /// The child to follow for `key`, or `None` if there is no first child.
    pub fn child_for_key(&self, key: &[u8]) -> Option<PageId> {
        self.header.first_child?;
        self.child_at(self.child_index_for_key(key))
    }

    /// Splits an overflowing node. `self` keeps the left half; returns the key
    /// to move up and the new right node.
    ///
    /// # Panics
    ///
    /// Panics if the node is not overflowing.
    pub fn split(&mut self) -> Result<(Vec<u8>, InternalNode)> {
        if !self.is_overflow() {
            panic!("node is not overflowing")
        }

        // 1. Choose the key to promote.
        let m = balanced_promote(&self.entries).expect("key cap guarantees a valid promote index");

        // 2. Divide the entries.
        // Unlike a leaf split, the middle key moves up and is not kept below.
        // Its child becomes the right node's first child.
        let right_entries = self.entries.split_off(m + 1);
        let promoted = self.entries.pop().expect("promoted entry exists");

        // 3. Build the right node.
        let right = InternalNode::with_first_child(promoted.child, right_entries);

        self.sync_num_keys();
        debug_assert!(!self.is_overflow());
        debug_assert!(!right.is_overflow());

        // 4. Return the promoted key and node.
        Ok((promoted.key, right))
    }

    /// Child position for `key`: 0 is the first child, `i` is the child of
    /// entry `i - 1`.
    pub fn child_index_for_key(&self, key: &[u8]) -> usize {
        self.entries.partition_point(|e| e.key.as_slice() <= key)
    }

    /// The child at a position as defined by `child_index_for_key`.
    pub fn child_at(&self, index: usize) -> Option<PageId> {
        if index == 0 {
            self.header.first_child
        } else {
            self.entries.get(index - 1).map(|e| e.child)
        }
    }

    /// Removes a separator and the child to its right.
    ///
    /// # Panics
    ///
    /// Panics if `index` is out of range.
    pub fn remove_entry_at(&mut self, index: usize) {
        self.entries.remove(index);
        self.sync_num_keys();
    }

    /// Replaces a separator. The caller must keep keys sorted and check for
    /// overflow, since the new key may be longer.
    ///
    /// # Panics
    ///
    /// Panics if `index` is out of range.
    pub fn set_separator_at(&mut self, index: usize, key: Vec<u8>) {
        self.entries[index].key = key;
    }

    /// Merges with, or shares entries with, the sibling to the right.
    /// `separator` is the parent key between the two.
    pub(super) fn rebalance_with_right(
        &mut self,
        separator: Vec<u8>,
        right: &mut InternalNode,
    ) -> InternalRebalance {
        // 1. Bring the parent separator down.
        let right_first = right
            .header
            .first_child
            .expect("an internal node always has a first child");

        // The parent's key comes down to sit above the right node's first child.
        let separator_entry = InternalEntry {
            key: separator,
            child: right_first,
        };
        let total = self.used_bytes() + entry_size(&separator_entry) + right.used_bytes();

        // 2. Pool the entries.
        // Pool all entries, then decide whether to cut them again.
        let mut all = std::mem::take(&mut self.entries);
        all.push(separator_entry);
        all.append(&mut right.entries);

        // 3. Decide whether to cut again.
        let cut = if total <= MERGE_LIMIT {
            None
        } else {
            balanced_promote(&all)
        };

        // 4. Redistribute or merge.
        match cut {
            Some(m) => {
                let right_entries = all.split_off(m + 1);
                let promoted = all.pop().expect("promoted entry exists");

                self.entries = all;
                right.header.first_child = Some(promoted.child);
                right.entries = right_entries;

                self.sync_num_keys();
                right.sync_num_keys();

                InternalRebalance::Redistributed(promoted.key)
            }
            None => {
                self.entries = all;
                self.sync_num_keys();
                right.sync_num_keys();

                debug_assert!(!self.is_overflow());
                InternalRebalance::Merged
            }
        }
    }
}

#[cfg(test)]
mod tests {

    use crate::btree::serialization::{deserialize_internal, serialize_internal};

    use super::*;

    #[test]
    fn test_key_order() {
        let mut node = InternalNode::new();

        node.set_first_child(PageId(1)).unwrap();

        for i in (0..40).rev() {
            node.insert_separator(format!("key{i:03}").into_bytes(), PageId(i))
                .unwrap();
        }

        let expected: Vec<Vec<u8>> = (0..40)
            .map(|i| format!("key{i:03}").as_bytes().to_vec())
            .collect();

        let actual: Vec<Vec<u8>> = node.entries.iter().map(|e| e.key.to_vec()).collect();

        assert_eq!(actual, expected);
    }

    #[test]
    fn test_duplicate_keys() {
        let mut node = InternalNode::new();

        node.set_first_child(PageId(1)).unwrap();

        for i in (0..40).rev() {
            node.insert_separator(format!("key{i:03}").into_bytes(), PageId(i))
                .unwrap();
        }

        let expected: Vec<Vec<u8>> = (0..40)
            .map(|i| format!("key{i:03}").as_bytes().to_vec())
            .collect();

        let actual: Vec<Vec<u8>> = node.entries.iter().map(|e| e.key.to_vec()).collect();

        assert_eq!(actual, expected);

        let result = node.insert_separator(b"key000".to_vec(), PageId(0));

        assert_eq!(result, Err(DbError::DuplicateKey(b"key000".to_vec())));
    }

    #[test]
    fn test_empty_key() {
        let mut node = InternalNode::new();
        node.set_first_child(PageId(1)).unwrap();

        let result = node.insert_separator(b"".to_vec(), PageId(1));
        assert_eq!(result, Err(DbError::InvalidKey));
    }

    #[test]
    fn test_overflow_key() {
        let mut node = InternalNode::new();
        node.set_first_child(PageId(1)).unwrap();

        let result = node.insert_separator(vec![b'x'; 300], PageId(1));
        assert_eq!(result, Err(DbError::InvalidKey));
    }

    #[test]
    fn test_remove_key() {
        let mut node = InternalNode::new();

        node.set_first_child(PageId(1)).unwrap();

        for i in (0..40).rev() {
            node.insert_separator(format!("key{i:03}").into_bytes(), PageId(i))
                .unwrap();
        }

        node.remove_entry_at(19);

        let expected: Vec<Vec<u8>> = (0..40)
            .filter(|&f| f != 19)
            .map(|i| format!("key{i:03}").as_bytes().to_vec())
            .collect();

        let actual: Vec<Vec<u8>> = node.entries.iter().map(|e| e.key.to_vec()).collect();

        assert_eq!(actual, expected);
    }

    #[test]
    fn test_is_underfil() {
        let mut node = InternalNode::new();

        node.set_first_child(PageId(1)).unwrap();

        for i in (0..67).rev() {
            node.insert_separator(format!("key{i:03}").into_bytes(), PageId(i))
                .unwrap();
        }

        assert_eq!(node.is_underfull(), true);

        node.insert_separator(b"key108".to_vec(), PageId(108))
            .unwrap();

        assert_eq!(node.is_underfull(), false);
    }

    #[test]
    fn test_split_balanced_cut() {
        let mut node = InternalNode::new();

        node.set_first_child(PageId(1)).unwrap();

        for i in (0..272).rev() {
            node.insert_separator(format!("key{i:03}").into_bytes(), PageId(i))
                .unwrap();
        }

        let split = node.split().unwrap();

        let expected_left_keys: Vec<Vec<u8>> = (0..136)
            .map(|i| format!("key{i:03}").into_bytes())
            .collect();

        let actual_left_keys: Vec<Vec<u8>> = node.entries.iter().map(|e| e.key.to_vec()).collect();

        let actual_right_keys: Vec<Vec<u8>> =
            split.1.entries.iter().map(|e| e.key.to_vec()).collect();

        let expected_right_keys: Vec<Vec<u8>> = (137..272)
            .map(|i| format!("key{i:03}").into_bytes())
            .collect();

        assert_eq!(actual_right_keys, expected_right_keys);
        assert_eq!(actual_left_keys, expected_left_keys);
    }

    #[test]
    fn test_rebalance_with_right_merge() {
        let mut left_node = InternalNode::new();
        let mut right_node = InternalNode::new();

        left_node.set_first_child(PageId(1)).unwrap();
        for i in (0..133).rev() {
            left_node
                .insert_separator(format!("key{i:03}").into_bytes(), PageId(i))
                .unwrap();
        }

        right_node.set_first_child(PageId(1)).unwrap();
        for i in (134..200).rev() {
            right_node
                .insert_separator(format!("key{i:03}").into_bytes(), PageId(i))
                .unwrap();
        }

        let merge = left_node.rebalance_with_right(b"key133".to_vec(), &mut right_node);

        let expected: Vec<Vec<u8>> = (0..200)
            .map(|i| format!("key{i:03}").as_bytes().to_vec())
            .collect();

        let actual: Vec<Vec<u8>> = left_node.entries.iter().map(|e| e.key.to_vec()).collect();

        assert_eq!(merge, InternalRebalance::Merged);
        assert_eq!(actual, expected);
    }

    #[test]
    fn test_rebalance_with_right_redistribute() {
        let mut left_node = InternalNode::new();
        let mut right_node = InternalNode::new();

        left_node.set_first_child(PageId(1)).unwrap();
        for i in (0..200).rev() {
            left_node
                .insert_separator(format!("key{i:03}").into_bytes(), PageId(i))
                .unwrap();
        }

        right_node.set_first_child(PageId(1)).unwrap();
        for i in (201..300).rev() {
            right_node
                .insert_separator(format!("key{i:03}").into_bytes(), PageId(i))
                .unwrap();
        }

        let distributed = left_node.rebalance_with_right(b"key200".to_vec(), &mut right_node);

        let expected: Vec<Vec<u8>> = (0..150)
            .map(|i| format!("key{i:03}").as_bytes().to_vec())
            .collect();

        let actual: Vec<Vec<u8>> = left_node.entries.iter().map(|e| e.key.to_vec()).collect();

        assert_eq!(
            distributed,
            InternalRebalance::Redistributed(b"key150".to_vec())
        );
        assert_eq!(actual, expected);
    }

    #[test]
    fn test_serialize_round_trip() {
        let mut node = InternalNode::new();

        node.set_first_child(PageId(1)).unwrap();
        for i in (0..271).rev() {
            node.insert_separator(format!("key{i:03}").into_bytes(), PageId(i + 1))
                .unwrap();
        }

        let bytes = serialize_internal(&node).unwrap();
        let deserialize = deserialize_internal(bytes).unwrap();

        // Overflowed node.
        let mut overflow_node = node.clone();
        overflow_node
            .insert_separator(b"key271".to_vec(), PageId(1))
            .unwrap();
        let serialize = serialize_internal(&overflow_node);

        // No first child node.
        let no_first_child = serialize_internal(&InternalNode::new());

        // Empty node.
        let mut empty_node = InternalNode::new();
        empty_node.set_first_child(PageId(1)).unwrap();
        let bytes = serialize_internal(&empty_node).unwrap();
        let empty_deserialize = deserialize_internal(bytes).unwrap();

        assert_eq!(node, deserialize);
        assert_eq!(serialize, Err(DbError::PageOverflow));
        assert_eq!(
            no_first_child,
            Err(DbError::InvalidPageData("internal: missing first child"))
        );
        assert_eq!(empty_node, empty_deserialize);
    }
}
