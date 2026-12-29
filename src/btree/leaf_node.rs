//! Leaf nodes: sorted key-value entries plus a link to the next leaf.

use crate::{
    btree::node_type::NodeType,
    errors::{DbError, Result},
    page::{PAGE_HEADER_SIZE, PAGE_SIZE, PageId},
};

/// Node type (1), key count (2) and next leaf (8).
const LEAF_PAGE_HEADER_SIZE: usize = 11;
/// Bytes used to store a key's length.
const KEY_LEN_SIZE: usize = 1;
/// Bytes used to store a value's length.
const VALUE_LEN_SIZE: usize = 2;
const ENTRY_OVERHEAD: usize = KEY_LEN_SIZE + VALUE_LEN_SIZE;
const MAX_KEY_LEN: usize = u8::MAX as usize;

/// Bytes available for entries.
const USABLE: usize = PAGE_SIZE - PAGE_HEADER_SIZE - LEAF_PAGE_HEADER_SIZE;
/// Largest key plus value: one entry must fit in an empty page.
const MAX_ENTRY_LEN: usize = USABLE - ENTRY_OVERHEAD;
/// A greedy split closes a piece once it is at least this full.
const GREEDY_CLOSE: usize = USABLE / 2;
/// Below this a non-root leaf is underfull.
const MIN_USED: usize = USABLE / 4;
/// Siblings merge without trying to redistribute up to this size.
const MERGE_LIMIT: usize = USABLE * 3 / 4;

// Value lengths are stored as `u16`.
const _: () = assert!(MAX_ENTRY_LEN <= u16::MAX as usize);

/// A node holding entries.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LeafNode {
    pub(super) header: LeafPageHeader,
    pub(super) entries: Vec<LeafEntry>,
}

/// Header fields of a leaf.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LeafPageHeader {
    pub node_type: NodeType,
    pub num_keys: u16,
    pub next_leaf: Option<PageId>,
}

/// Outcome of rebalancing two sibling leaves.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum LeafRebalance {
    /// Everything moved into the left leaf; the right one is now unused.
    Merged,
    /// Both remain; holds the parent's new separator.
    Redistributed(Vec<u8>),
}

/// A key and its value.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LeafEntry {
    key: Vec<u8>,
    value: Vec<u8>,
}

impl LeafEntry {
    /// Creates an entry. Size limits are checked on insert, not here.
    pub fn new(key: Vec<u8>, value: Vec<u8>) -> Self {
        Self { key, value }
    }

    pub fn key(&self) -> &[u8] {
        &self.key
    }

    pub fn value(&self) -> &[u8] {
        &self.value
    }
}

fn entry_size(entry: &LeafEntry) -> usize {
    ENTRY_OVERHEAD + entry.key.len() + entry.value.len()
}

fn total_size(entries: &[LeafEntry]) -> usize {
    entries.iter().map(entry_size).sum()
}

/// Picks the split index that gives two pieces which both fit and are closest
/// in size. Returns `None` if no two-way split fits, for example entry sizes
/// [4000, 4050, 50] in key order.
fn balanced_cut(entries: &[LeafEntry]) -> Option<usize> {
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

/// Fallback split into as many pieces as needed, filling left to right.
/// Pieces may be underfull.
fn greedy_partition(entries: Vec<LeafEntry>) -> Vec<Vec<LeafEntry>> {
    let mut pieces = Vec::new();
    let mut current = Vec::new();
    let mut current_size = 0;

    for entry in entries {
        let size = entry_size(&entry);
        // Start a new piece if this one is full enough or cannot take the entry.
        let close =
            !current.is_empty() && (current_size >= GREEDY_CLOSE || current_size + size > USABLE);

        if close {
            pieces.push(std::mem::take(&mut current));
            current_size = 0;
        }

        current_size += size;
        current.push(entry);
    }

    if !current.is_empty() {
        pieces.push(current);
    }

    pieces
}

impl LeafNode {
    /// Creates an empty leaf with no successor.
    pub fn new() -> Self {
        let header = LeafPageHeader {
            node_type: NodeType::Leaf,
            num_keys: 0,
            next_leaf: None,
        };

        Self {
            header,
            entries: Vec::new(),
        }
    }

    fn from_entries(entries: Vec<LeafEntry>) -> Self {
        let mut leaf = Self::new();
        leaf.entries = entries;
        leaf.sync_num_keys();
        debug_assert!(!leaf.is_overflow());
        leaf
    }

    fn sync_num_keys(&mut self) {
        self.header.num_keys = self.entries.len() as u16;
    }

    pub fn num_keys(&self) -> usize {
        self.header.num_keys as usize
    }

    pub fn is_empty(&self) -> bool {
        self.header.num_keys == 0
    }

    /// Bytes taken by entries, excluding headers.
    pub fn used_bytes(&self) -> usize {
        total_size(&self.entries)
    }

    /// Bytes still available; 0 if overflowing.
    pub fn free_space(&self) -> usize {
        USABLE.saturating_sub(self.used_bytes())
    }

    /// The smallest key, if any.
    pub fn first_key(&self) -> Option<&[u8]> {
        self.entries.first().map(|e| e.key.as_slice())
    }

    pub fn next_leaf(&self) -> Option<PageId> {
        self.header.next_leaf
    }

    pub fn set_next_leaf(&mut self, next_leaf: Option<PageId>) {
        self.header.next_leaf = next_leaf;
    }

    /// Binary search: `Ok(index)` if found, else `Err(insertion_index)`.
    pub fn find_key(&self, key: &[u8]) -> std::result::Result<usize, usize> {
        self.entries
            .binary_search_by(|entry| entry.key.as_slice().cmp(key))
    }

    /// The entry stored under `key`.
    pub fn get(&self, key: &[u8]) -> Option<&LeafEntry> {
        let pos = self.find_key(key).ok()?;
        Some(&self.entries[pos])
    }

    /// Inserts in key order. The leaf may then overflow; the caller splits it.
    ///
    /// # Errors
    ///
    /// Returns `InvalidKey`, `EntryTooLarge` or `DuplicateKey`.
    pub fn insert(&mut self, record: LeafEntry) -> Result<()> {
        // 1. Check size limits.
        if record.key.is_empty() || record.key.len() > MAX_KEY_LEN {
            return Err(DbError::InvalidKey);
        }

        if record.key.len() + record.value.len() > MAX_ENTRY_LEN {
            return Err(DbError::EntryTooLarge);
        }

        // 2. Reject duplicates, otherwise insert.
        match self.find_key(&record.key) {
            Ok(_) => Err(DbError::DuplicateKey(record.key)),
            Err(index) => {
                self.entries.insert(index, record);
                self.sync_num_keys();
                Ok(())
            }
        }
    }

    pub fn is_overflow(&self) -> bool {
        self.used_bytes() > USABLE
    }

    /// Splits an overflowing leaf. `self` keeps the leftmost piece; the rest are
    /// returned in key order. The caller sets the `next_leaf` links.
    ///
    /// # Panics
    ///
    /// Panics if the leaf is not overflowing.
    pub fn split(&mut self) -> Result<Vec<LeafNode>> {
        if !self.is_overflow() {
            panic!("node is not overflowing")
        }

        // 1. Take all entries.
        let mut entries = std::mem::take(&mut self.entries);

        // 2. Cut them into pieces.
        // Prefer an even two-way split.
        let mut pieces = match balanced_cut(&entries) {
            Some(i) => {
                let right = entries.split_off(i);
                vec![entries, right]
            }
            None => greedy_partition(entries),
        };

        // 3. Keep the first piece here.
        let first = pieces.remove(0);
        self.entries = first;
        self.sync_num_keys();
        debug_assert!(!self.is_overflow());

        // 4. Return the rest as new leaves.
        let new_leaves: Vec<LeafNode> = pieces.into_iter().map(LeafNode::from_entries).collect();

        Ok(new_leaves)
    }

    /// Removes `key`. Returns whether it was present.
    pub fn remove(&mut self, key: &[u8]) -> bool {
        match self.find_key(key) {
            Ok(pos) => {
                self.entries.remove(pos);
                self.sync_num_keys();
                true
            }
            Err(_) => false,
        }
    }

    /// Whether a non-root leaf should be rebalanced.
    pub fn is_underfull(&self) -> bool {
        self.used_bytes() < MIN_USED
    }

    /// Merges with, or shares entries with, the leaf to the right.
    pub fn rebalance_with_right(&mut self, right: &mut LeafNode) -> LeafRebalance {
        // 1. Measure the combined size.
        let total = self.used_bytes() + right.used_bytes();

        // 2. Pool the entries.
        // Pool all entries, then decide whether to cut them again.
        let mut all = std::mem::take(&mut self.entries);
        all.append(&mut right.entries);

        // 3. Decide whether to cut again.
        let cut = if total <= MERGE_LIMIT {
            None
        } else {
            // With two non-empty siblings the old boundary always fits, so a
            // cut is found.
            balanced_cut(&all)
        };

        // 4. Redistribute or merge.
        match cut {
            Some(i) => {
                right.entries = all.split_off(i);
                self.entries = all;
                self.sync_num_keys();
                right.sync_num_keys();

                // Copied up, not moved: the key stays in the right leaf.
                let separator = right.entries[0].key().to_vec();
                LeafRebalance::Redistributed(separator)
            }
            None => {
                self.entries = all;
                // Unlink the right leaf from the chain.
                self.set_next_leaf(right.next_leaf());
                self.sync_num_keys();
                right.sync_num_keys();

                debug_assert!(!self.is_overflow());
                LeafRebalance::Merged
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use crate::btree::serialization::{deserialize_leaf, serialize_leaf};

    use super::*;

    #[test]
    fn test_key_order() {
        let mut node = LeafNode::new();

        fn entry(key: &str, value_len: usize) -> LeafEntry {
            LeafEntry::new(key.as_bytes().to_vec(), vec![b'x'; value_len])
        }

        for i in (0..40).rev() {
            node.insert(entry(&format!("key{i:03}"), 100)).unwrap();
        }

        let expected: Vec<Vec<u8>> = (0..40)
            .map(|i| format!("key{i:03}").as_bytes().to_vec())
            .collect();

        let actual: Vec<Vec<u8>> = node.entries.iter().map(|e| e.key().to_vec()).collect();

        assert_eq!(actual, expected);
    }

    #[test]
    fn test_duplicate_keys() {
        let mut node = LeafNode::new();
        fn entry(key: &str, value_len: usize) -> LeafEntry {
            LeafEntry::new(key.as_bytes().to_vec(), vec![b'x'; value_len])
        }

        for i in 0..40 {
            node.insert(entry(&format!("key{i:03}"), 100)).unwrap();
        }

        let expected: Vec<Vec<u8>> = (0..40)
            .map(|i| format!("key{i:03}").as_bytes().to_vec())
            .collect();

        let actual: Vec<Vec<u8>> = node.entries.iter().map(|e| e.key().to_vec()).collect();

        assert_eq!(actual, expected);

        let result = node.insert(entry(&format!("key001"), 100));

        assert_eq!(result, Err(DbError::DuplicateKey(b"key001".to_vec())));
    }

    #[test]
    fn test_empty_key() {
        let mut node = LeafNode::new();
        let result = node.insert(LeafEntry {
            key: b"".to_vec(),
            value: b"value".to_vec(),
        });
        assert_eq!(result, Err(DbError::InvalidKey));
    }

    #[test]
    fn test_overflow_key() {
        let mut node = LeafNode::new();
        let result = node.insert(LeafEntry::new(vec![b'x'; 300], vec![0]));
        assert_eq!(result, Err(DbError::InvalidKey));
    }

    #[test]
    fn test_overflow_max_entry() {
        let mut node = LeafNode::new();
        let result = node.insert(LeafEntry::new(vec![b'x'; 100], vec![b'x'; 3966]));
        assert_eq!(result, Ok(()));

        let result2 = node.insert(LeafEntry::new(vec![b'x'; 100], vec![b'x'; 3967]));
        assert_eq!(result2, Err(DbError::EntryTooLarge));
    }

    #[test]
    fn test_remove_key() {
        let mut node = LeafNode::new();

        fn entry(key: &str, value_len: usize) -> LeafEntry {
            LeafEntry::new(key.as_bytes().to_vec(), vec![b'x'; value_len])
        }

        for i in (0..40).rev() {
            node.insert(entry(&format!("key{i:03}"), 100)).unwrap();
        }

        node.remove(b"key020");

        let expected: Vec<Vec<u8>> = (0..40)
            .filter(|&i| i != 20)
            .map(|i| format!("key{i:03}").as_bytes().to_vec())
            .collect();

        let actual: Vec<Vec<u8>> = node.entries.iter().map(|e| e.key().to_vec()).collect();

        assert_eq!(actual, expected);
        assert_eq!(node.get(b"key020"), None);
    }

    #[test]
    fn test_is_underfill() {
        let mut node = LeafNode::new();

        fn entry(key: &str, value_len: usize) -> LeafEntry {
            LeafEntry::new(key.as_bytes().to_vec(), vec![b'x'; value_len])
        }

        for i in (0..9).rev() {
            node.insert(entry(&format!("key{i:03}"), 100)).unwrap();
        }

        assert_eq!(node.is_underfull(), true);

        node.insert(entry(&format!("key009"), 100)).unwrap();

        assert_eq!(node.is_underfull(), false);
    }

    #[test]
    fn test_split_balanced_cut() {
        let mut node = LeafNode::new();

        fn entry(key: &str, value_len: usize) -> LeafEntry {
            LeafEntry::new(key.as_bytes().to_vec(), vec![b'x'; value_len])
        }

        for i in (0..40).rev() {
            node.insert(entry(&format!("key{i:03}"), 100)).unwrap();
        }

        let split = node.split().unwrap();

        let actual_left_keys: Vec<Vec<u8>> =
            node.entries.iter().map(|e| e.key().to_vec()).collect();

        let expected_left_keys: Vec<Vec<u8>> =
            (0..20).map(|i| format!("key{i:03}").into_bytes()).collect();

        let actual_right_keys: Vec<Vec<u8>> =
            split[0].entries.iter().map(|e| e.key().to_vec()).collect();

        let expected_right_keys: Vec<Vec<u8>> = (20..40)
            .map(|i| format!("key{i:03}").into_bytes())
            .collect();

        assert_eq!(actual_right_keys, expected_right_keys);
        assert_eq!(actual_left_keys, expected_left_keys);
    }

    #[test]
    fn test_split_greedy_partition() {
        let mut node = LeafNode::new();

        node.insert(LeafEntry::new(b"key001".to_vec(), vec![b'x'; 4000]))
            .unwrap();
        node.insert(LeafEntry::new(b"key003".to_vec(), vec![b'x'; 50]))
            .unwrap();
        node.insert(LeafEntry::new(b"key002".to_vec(), vec![b'x'; 4060]))
            .unwrap();

        let split = node.split().unwrap();

        let actual_first_node_key: Vec<Vec<u8>> =
            node.entries.iter().map(|e| e.key().to_vec()).collect();
        let expected_first_node_key: Vec<Vec<u8>> = vec![b"key001".to_vec()];

        let actual_second_node_key: Vec<Vec<u8>> =
            split[0].entries.iter().map(|e| e.key().to_vec()).collect();
        let expected_second_node_key: Vec<Vec<u8>> = vec![b"key002".to_vec()];

        let actual_third_node_key: Vec<Vec<u8>> =
            split[1].entries.iter().map(|e| e.key().to_vec()).collect();
        let expected_third_node_key: Vec<Vec<u8>> = vec![b"key003".to_vec()];

        assert_eq!(split.len(), 2);
        assert_eq!(actual_first_node_key, expected_first_node_key);
        assert_eq!(actual_second_node_key, expected_second_node_key);
        assert_eq!(actual_third_node_key, expected_third_node_key);
    }

    #[test]
    fn test_rebalance_with_right_merge() {
        let mut left_node = LeafNode::new();
        let mut right_node = LeafNode::new();

        left_node
            .insert(LeafEntry::new(b"key001".to_vec(), vec![b'x'; 2000]))
            .unwrap();
        right_node
            .insert(LeafEntry::new(b"key002".to_vec(), vec![b'x'; 1000]))
            .unwrap();

        let merge = left_node.rebalance_with_right(&mut right_node);

        assert_eq!(merge, LeafRebalance::Merged);
    }

    #[test]
    fn test_rebalance_with_right_redistribute() {
        let mut left_node = LeafNode::new();
        let mut right_node = LeafNode::new();

        fn entry(key: &str, value_len: usize) -> LeafEntry {
            LeafEntry::new(key.as_bytes().to_vec(), vec![b'x'; value_len])
        }

        for i in (0..40).rev() {
            left_node.insert(entry(&format!("key{i:03}"), 100)).unwrap();
        }

        for i in (40..50).rev() {
            right_node
                .insert(entry(&format!("key{i:03}"), 100))
                .unwrap();
        }

        let redistribute = left_node.rebalance_with_right(&mut right_node);

        assert_eq!(
            redistribute,
            LeafRebalance::Redistributed(b"key025".to_vec())
        );
    }

    #[test]
    fn test_serialize_round_trip() {
        let mut node = LeafNode::new();

        fn entry(key: &str, value_len: usize) -> LeafEntry {
            LeafEntry::new(key.as_bytes().to_vec(), vec![b'x'; value_len])
        }

        for i in (0..37).rev() {
            node.insert(entry(&format!("key{i:03}"), 100)).unwrap();
        }
        let bytes = serialize_leaf(&node).unwrap();
        let deserialize = deserialize_leaf(bytes).unwrap();

        // Overflowed leaf node.
        let mut overflow_node = node.clone();
        overflow_node.insert(entry("key0037", 100)).unwrap();
        let serialize = serialize_leaf(&overflow_node);

        // Empty leaf node.
        let empty_node = LeafNode::new();
        let bytes = serialize_leaf(&empty_node).unwrap();
        let empty_deserialize = deserialize_leaf(bytes).unwrap();

        assert_eq!(node, deserialize);
        assert_eq!(serialize, Err(DbError::PageOverflow));
        assert_eq!(empty_node, empty_deserialize)
    }
}

// Remember to figure how to deal of merged pages that we removed from our btree.
// Maybe impletement free pages list and add the right leaf to the list.
