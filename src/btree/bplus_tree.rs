//! B+ tree over variable-size byte-string keys and values.
//!
//! Leaf nodes hold the entries and are linked in key order through `next_leaf`.
//! Internal nodes hold a first child and `(key, child)` entries, where each
//! child covers keys `>= key`.
//!
//! The tree logs nothing itself and never begins or commits transactions for
//! `insert` or `remove`; the caller supplies the `TxnId`.

use std::{collections::HashSet, sync::Arc};

use crate::{
    btree::{
        btree_node::BTreeNode,
        internal_node::{InternalNode, InternalRebalance},
        leaf_node::{LeafEntry, LeafNode, LeafRebalance},
        node_storage::NodeStorage,
    },
    errors::{DbError, Result},
    page::PageId,
    transaction_manager::TransactionManager,
    wal::log_record::TxnId,
};

/// A B+ tree index stored in pages.
///
/// All operations take `&mut self`, so the tree has no internal concurrency.
///
/// The root page ID can change on insert or remove. It is held only in memory
/// here, so callers that need to reopen the tree must persist
/// [`root_page_id`](Self::root_page_id). An aborted or failed operation does
/// not restore the previous value.
pub struct BPlusTree {
    root_page_id: PageId,
    storage: NodeStorage,
}

/// Result of `validate()`: which tree invariant is broken. This is a
/// diagnostic for tests and debugging, so it stays separate from `DbError`.
/// Storage failures while validating are wrapped in `Storage`.
#[derive(Debug)]
pub enum BPlusTreeValidationError {
    Storage(DbError),
    UnsortedKeys,
    RepeatedPage(PageId),
    InvalidKeyRange,
    LeafLinkMismatch,
    UnequalLeafDepth,
    InvalidInternalNode,
    EmptyNonRootLeaf,
    OverflowingNode,
}

impl From<DbError> for BPlusTreeValidationError {
    fn from(e: DbError) -> Self {
        BPlusTreeValidationError::Storage(e)
    }
}

type ValidationResult<T> = std::result::Result<T, BPlusTreeValidationError>;

impl BPlusTree {
    /// Opens the tree rooted at `root_page_id`, or creates an empty one.
    ///
    /// When `root_page_id` is `None`, an empty leaf root is allocated and
    /// committed in its own transaction. A given ID is not checked here.
    ///
    /// # Errors
    ///
    /// Returns an error if the transaction or the root allocation fails.
    pub fn new(
        storage: NodeStorage,
        root_page_id: Option<PageId>,
        txn: Arc<TransactionManager>,
    ) -> Result<Self> {
        // 1. Use the given root, or create an empty leaf.
        let root_page_id = match root_page_id {
            Some(id) => id,
            None => {
                let txn_id = txn.begin_transaction()?;

                let id = storage.allocate_node(txn_id, &BTreeNode::Leaf(LeafNode::new()))?;

                txn.commit_transaction(txn_id)?;

                id
            }
        };

        // 2. Build the handle.
        Ok(Self {
            root_page_id,
            storage,
        })
    }

    /// Returns the current root page ID.
    pub fn root_page_id(&self) -> PageId {
        self.root_page_id
    }

    /// Returns a copy of the value stored under `key`, or `None` if absent.
    ///
    /// # Errors
    ///
    /// Returns an error if a node cannot be read.
    ///
    /// # Panics
    ///
    /// Panics if an internal node is missing a child pointer.
    pub fn search(&self, key: &[u8]) -> Result<Option<Vec<u8>>> {
        let mut page_id = self.root_page_id;

        // Follow child pointers down until a leaf is reached.
        loop {
            match self.storage.read_node(page_id)? {
                BTreeNode::Leaf(leaf) => {
                    return Ok(leaf.get(key).map(|entry| entry.value().to_vec()));
                }
                BTreeNode::Internal(internal) => {
                    page_id = internal.child_for_key(key).expect("missing child pointer");
                }
            }
        }
    }

    /// Inserts `key` and `value` under `txn_id`, splitting nodes as needed.
    ///
    /// A leaf may split into more than two pieces because entries vary in size.
    /// The original page stays leftmost.
    ///
    /// # Errors
    ///
    /// Returns an error if the leaf rejects the entry or storage fails. A failure
    /// during a split can leave some pages written, so the caller must not
    /// commit `txn_id`.
    ///
    /// # Panics
    ///
    /// Panics if an internal node is missing a child pointer.
    pub fn insert(&mut self, key: &[u8], value: &[u8], txn_id: TxnId) -> Result<()> {
        // 1. Descend to the target leaf.
        let mut page_id = self.root_page_id;

        let mut leaf = loop {
            match self.storage.read_node(page_id)? {
                BTreeNode::Internal(internal) => {
                    page_id = internal.child_for_key(key).expect("missing child pointer");
                }
                BTreeNode::Leaf(leaf) => break leaf,
            }
        };

        // 2. Add the entry in memory.
        leaf.insert(LeafEntry::new(key.to_vec(), value.to_vec()))?;

        // 3. If it fits, write it and stop.
        // Common case: the entry fits and only this page changes.
        if !leaf.is_overflow() {
            self.storage
                .write_node(txn_id, page_id, &BTreeNode::Leaf(leaf))?;
            return Ok(());
        }

        // 4. Otherwise split.
        let new_leaves = leaf.split()?;
        let mut next_id = leaf.next_leaf();

        let mut placed = Vec::with_capacity(new_leaves.len());

        // 5. Allocate the new leaves.
        // Allocate right to left so each piece knows its successor's page ID.
        for mut new_leaf in new_leaves.into_iter().rev() {
            new_leaf.set_next_leaf(next_id);

            let separator = new_leaf
                .first_key()
                .expect("split pieces are never empty")
                .to_vec();

            let id = self
                .storage
                .allocate_node(txn_id, &BTreeNode::Leaf(new_leaf))?;

            placed.push((separator, id));
            next_id = Some(id);
        }

        placed.reverse();

        // 6. Rewrite the original leaf.
        leaf.set_next_leaf(next_id);
        self.storage
            .write_node(txn_id, page_id, &BTreeNode::Leaf(leaf))?;

        // 7. Add the separators to the parents.
        let mut left_id = page_id;

        // The path is recomputed for each separator because the previous
        // insert may have split an ancestor.
        for (separator, right_id) in placed {
            let path = self.path_to_leaf(&separator)?;
            self.insert_into_parent(path, left_id, separator, right_id, txn_id)?;
            left_id = right_id;
        }

        Ok(())
    }

    /// Returns the internal pages from the root down to the leaf for `key`.
    /// The leaf itself is not included.
    fn path_to_leaf(&mut self, key: &[u8]) -> Result<Vec<PageId>> {
        let mut path = Vec::new();
        let mut page_id = self.root_page_id;

        loop {
            match self.storage.read_node(page_id)? {
                BTreeNode::Leaf(_) => return Ok(path),
                BTreeNode::Internal(internal) => {
                    path.push(page_id);
                    page_id = internal.child_for_key(key).expect("missing child pointer");
                }
            }
        }
    }

    /// Links `right_page_id` into the parent of `left_page_id`, splitting
    /// upward while parents overflow.
    ///
    /// `ancestors` is ordered root first. If it is empty, a new root is created.
    fn insert_into_parent(
        &mut self,
        mut ancestors: Vec<PageId>,
        mut left_page_id: PageId,
        mut separator: Vec<u8>,
        mut right_page_id: PageId,
        txn_id: TxnId,
    ) -> Result<()> {
        loop {
            // 1. Out of ancestors: make a new root.
            let Some(parent_page_id) = ancestors.pop() else {
                let mut new_root = InternalNode::new();

                new_root.set_first_child(left_page_id)?;
                new_root.insert_separator(separator, right_page_id)?;

                self.root_page_id = self
                    .storage
                    .allocate_node(txn_id, &BTreeNode::Internal(new_root))?;

                return Ok(());
            };

            // 2. Add the separator to the parent.
            let mut parent = self.read_internal(parent_page_id)?;

            parent.insert_separator(separator, right_page_id)?;

            // 3. If it fits, stop.
            if !parent.is_overflow() {
                self.storage
                    .write_node(txn_id, parent_page_id, &BTreeNode::Internal(parent))?;
                return Ok(());
            }

            // 4. Otherwise split and go up a level.
            let (promoted_key, new_right_page_id) =
                self.split_internal(parent_page_id, parent, txn_id)?;

            left_page_id = parent_page_id;
            separator = promoted_key;
            right_page_id = new_right_page_id;
        }
    }

    /// Splits an internal node, keeping the left half in `page_id`.
    /// Returns the key to promote and the new right page.
    fn split_internal(
        &mut self,
        page_id: PageId,
        mut node: InternalNode,
        txn_id: TxnId,
    ) -> Result<(Vec<u8>, PageId)> {
        let (promoted_key, right) = node.split()?;

        self.storage
            .write_node(txn_id, page_id, &BTreeNode::Internal(node))?;
        let right_page_id = self
            .storage
            .allocate_node(txn_id, &BTreeNode::Internal(right))?;

        Ok((promoted_key, right_page_id))
    }

    /// Writes `node`, or splits it if a longer separator made it overflow.
    /// `ancestors` holds the pages above `node`, root first.
    fn write_or_split_parent(
        &mut self,
        page_id: PageId,
        node: InternalNode,
        ancestors: &[(PageId, usize)],
        txn_id: TxnId,
    ) -> Result<()> {
        if !node.is_overflow() {
            self.storage
                .write_node(txn_id, page_id, &BTreeNode::Internal(node))?;
            return Ok(());
        }

        let (promoted_key, right_page_id) = self.split_internal(page_id, node, txn_id)?;
        let path: Vec<PageId> = ancestors.iter().map(|&(id, _)| id).collect();

        self.insert_into_parent(path, page_id, promoted_key, right_page_id, txn_id)
    }

    /// Removes `key` under `txn_id`. Returns `false` if it was not present.
    ///
    /// Underfull nodes are merged with or borrow from a sibling. Pages dropped
    /// by a merge or root collapse are not freed here.
    ///
    /// # Errors
    ///
    /// Returns an error if storage fails. A failure during rebalancing can leave
    /// some pages written, so the caller must not commit `txn_id`.
    ///
    /// # Panics
    ///
    /// Panics if an internal node is missing a child pointer.
    pub fn remove(&mut self, key: &[u8], txn_id: TxnId) -> Result<bool> {
        // 1. Descend, recording the path.
        let mut page_id = self.root_page_id;
        let mut ancestors: Vec<(PageId, usize)> = Vec::new();

        loop {
            match self.storage.read_node(page_id)? {
                BTreeNode::Internal(internal) => {
                    let child_index = internal.child_index_for_key(key);
                    let child = internal
                        .child_at(child_index)
                        .expect("missing child pointer");

                    ancestors.push((page_id, child_index));
                    page_id = child;
                }

                BTreeNode::Leaf(mut leaf) => {
                    // 2. Remove the key.
                    // Nothing has been written yet, so a missing key is a no-op.
                    if !leaf.remove(key) {
                        return Ok(false);
                    }

                    // 3. Write the leaf.
                    let underfull = leaf.is_underfull();
                    self.storage
                        .write_node(txn_id, page_id, &BTreeNode::Leaf(leaf))?;

                    // 4. Stop if no rebalancing is needed.
                    if page_id == self.root_page_id || !underfull {
                        return Ok(true);
                    }

                    // 5. Rebalance with a sibling.
                    let (parent_id, child_index) = ancestors.pop().expect("missing child pointer");

                    let check_parent =
                        self.rebalance_leaf(parent_id, child_index, &ancestors, txn_id)?;

                    // 6. Fix the parent if required.
                    if check_parent {
                        self.rebalance_internal(parent_id, ancestors, txn_id)?;
                    }

                    return Ok(true);
                }
            }
        }
    }

    /// Rebalances an underfull leaf with its left sibling, or with its right
    /// sibling if it is the first child.
    ///
    /// Returns `true` if the parent must be checked for underflow: it lost a
    /// separator in a merge, or redistribution left it with a shorter one.
    fn rebalance_leaf(
        &mut self,
        parent_id: PageId,
        child_index: usize,
        grandparents: &[(PageId, usize)],
        txn_id: TxnId,
    ) -> Result<bool> {
        // 1. Pick the sibling pair.
        // `c` is the left node of the pair, and also the index of the
        // separator between the two.
        let c = child_index.saturating_sub(1);

        let mut parent = self.read_internal(parent_id)?;

        let left_id = parent.child_at(c).expect("missing child pointer");

        let right_id = parent.child_at(c + 1).expect("missing child pointer");

        // 2. Load both leaves.
        let mut left = self.read_leaf(left_id)?;
        let mut right = self.read_leaf(right_id)?;

        // 3. Merge or redistribute, then write the results.
        match left.rebalance_with_right(&mut right) {
            LeafRebalance::Merged => {
                self.storage
                    .write_node(txn_id, left_id, &BTreeNode::Leaf(left))?;

                parent.remove_entry_at(c); // Remove the right child pointer from the parent node.
                // The first child is in the header of the parent node. Hence C not C +1.
                self.storage
                    .write_node(txn_id, parent_id, &BTreeNode::Internal(parent))?;

                Ok(true)
            }

            LeafRebalance::Redistributed(separator) => {
                self.storage
                    .write_node(txn_id, left_id, &BTreeNode::Leaf(left))?;
                self.storage
                    .write_node(txn_id, right_id, &BTreeNode::Leaf(right))?;

                parent.set_separator_at(c, separator);
                // Read this before `parent` is moved below.
                let underfull = parent.is_underfull();
                // We are writing or splitting parent because the seperator thats is set at c above could larger
                // than the previous and can potentially overflow the parent.
                self.write_or_split_parent(parent_id, parent, grandparents, txn_id)?;

                Ok(underfull)
            }
        }
    }

    /// Repairs underflow from `page_id` upward, collapsing the root if it has
    /// no keys left.
    fn rebalance_internal(
        &mut self,
        mut page_id: PageId,
        mut ancestors: Vec<(PageId, usize)>,
        txn_id: TxnId,
    ) -> Result<()> {
        loop {
            // 1. Load the node.
            let node = self.read_internal(page_id)?;

            // 2. Handle the root.
            // The root may be underfull. It is replaced only when it has no keys.
            if page_id == self.root_page_id {
                if node.num_keys() == 0 {
                    self.root_page_id = node.first_child().expect("missing child pointer");
                }
                return Ok(());
            }

            // 3. Stop if it is full enough.
            if !node.is_underfull() {
                return Ok(());
            }

            // 4. Load the parent and both siblings.
            let (parent_id, child_index) = ancestors.pop().expect("missing child pointer");

            let mut parent = self.read_internal(parent_id)?;

            let c = child_index.saturating_sub(1);

            let left_id = parent.child_at(c).expect("missing child pointer");
            let right_id = parent.child_at(c + 1).expect("missing child pointer");

            let mut left = self.read_internal(left_id)?;
            let mut right = self.read_internal(right_id)?;

            let separator = parent.entries[c].key.clone();

            // 5. Merge or redistribute, then continue upward if needed.
            match left.rebalance_with_right(separator, &mut right) {
                InternalRebalance::Merged => {
                    self.storage
                        .write_node(txn_id, left_id, &BTreeNode::Internal(left))?;

                    parent.remove_entry_at(c);
                    self.storage
                        .write_node(txn_id, parent_id, &BTreeNode::Internal(parent))?;

                    page_id = parent_id;
                }

                InternalRebalance::Redistributed(new_separator) => {
                    self.storage
                        .write_node(txn_id, left_id, &BTreeNode::Internal(left))?;
                    self.storage
                        .write_node(txn_id, right_id, &BTreeNode::Internal(right))?;

                    parent.set_separator_at(c, new_separator);
                    // We are writing or splitting parent because the seperator thats is set at c above could larger
                    // than the previous and can potentially overflow the parent.
                    let overflow = parent.is_overflow();
                    self.write_or_split_parent(parent_id, parent, &ancestors, txn_id)?;

                    if overflow {
                        return Ok(());
                    }

                    // A shorter separator may have left the parent underfull.
                    page_id = parent_id;
                }
            }
        }
    }

    fn read_leaf(&mut self, page_id: PageId) -> Result<LeafNode> {
        match self.storage.read_node(page_id)? {
            BTreeNode::Leaf(leaf) => Ok(leaf),
            BTreeNode::Internal(_) => Err(DbError::InvalidPageData("btree: expected a leaf")),
        }
    }

    fn read_internal(&mut self, page_id: PageId) -> Result<InternalNode> {
        match self.storage.read_node(page_id)? {
            BTreeNode::Internal(internal) => Ok(internal),
            BTreeNode::Leaf(_) => Err(DbError::InvalidPageData("btree: expected an internal node")),
        }
    }

    /// Returns the keys of every node, indexed by level, then node, left to
    /// right. Level 0 is the root. Intended for tests and debugging.
    pub fn tree_layout(&mut self) -> Result<Vec<Vec<Vec<Vec<u8>>>>> {
        let mut levels = Vec::new();
        let mut current = vec![self.root_page_id];

        while !current.is_empty() {
            let mut level = Vec::new();
            let mut next = Vec::new();

            for page_id in current {
                match self.storage.read_node(page_id)? {
                    BTreeNode::Internal(node) => {
                        level.push(node.entries().iter().map(|e| e.key.clone()).collect());
                        next.extend(node.children());
                    }
                    BTreeNode::Leaf(leaf) => {
                        level.push(leaf.entries.iter().map(|e| e.key().to_vec()).collect());
                    }
                }
            }

            levels.push(level);
            current = next;
        }

        Ok(levels)
    }

    /// Returns the number of levels. A lone leaf root has height 1.
    pub fn height(&mut self) -> Result<usize> {
        Ok(self.tree_layout()?.len())
    }

    /// Checks key order and ranges, node overflow, page reuse, leaf links and
    /// leaf depth. Underfull nodes are not checked.
    ///
    /// Returns `Ok(true)` when valid; it never returns `Ok(false)`.
    ///
    /// # Errors
    ///
    /// Returns the first broken invariant or storage failure found.
    pub fn validate(&mut self) -> ValidationResult<bool> {
        // 1. Set up tracking.
        let mut visited = HashSet::new();
        let mut leaf_order = Vec::new();
        let mut leaf_depths = Vec::new();

        // 2. Check every node.
        self.validate_subtree(
            self.root_page_id,
            &mut visited,
            &mut leaf_order,
            &mut leaf_depths,
            0,
        )?;

        // 3. Check the leaf chain.
        self.validate_leaf_links(&leaf_order)?;

        // 4. Check equal depth.
        match leaf_depths.first() {
            Some(&first) if leaf_depths.iter().all(|&depth| depth == first) => Ok(true),
            _ => Err(BPlusTreeValidationError::UnequalLeafDepth),
        }
    }

    /// Checks that each leaf in `leaf_order` links to the one after it, and
    /// that the last has no successor.
    fn validate_leaf_links(&mut self, leaf_order: &[PageId]) -> ValidationResult<()> {
        for (index, &page_id) in leaf_order.iter().enumerate() {
            let expected_next_leaf = leaf_order.get(index + 1).copied();

            let node = self.storage.read_node(page_id)?;

            match node {
                BTreeNode::Internal(_) => {
                    return Err(BPlusTreeValidationError::LeafLinkMismatch);
                }
                BTreeNode::Leaf(leaf) => {
                    if leaf.next_leaf() != expected_next_leaf {
                        return Err(BPlusTreeValidationError::LeafLinkMismatch);
                    }
                }
            }
        }

        Ok(())
    }

    /// Validates one subtree and returns its smallest and largest keys, or
    /// `None` for an empty root leaf. Appends leaves to `leaf_order` left to
    /// right.
    fn validate_subtree(
        &mut self,
        page_id: PageId,
        visited: &mut HashSet<PageId>,
        leaf_order: &mut Vec<PageId>,
        leaf_depths: &mut Vec<usize>,
        depth: usize,
    ) -> ValidationResult<Option<(Vec<u8>, Vec<u8>)>> {
        if !visited.insert(page_id) {
            return Err(BPlusTreeValidationError::RepeatedPage(page_id));
        }

        let node = self.storage.read_node(page_id)?;

        match node {
            BTreeNode::Leaf(leaf) => {
                if leaf.is_overflow() {
                    return Err(BPlusTreeValidationError::OverflowingNode);
                }

                if leaf.is_empty() && page_id != self.root_page_id {
                    return Err(BPlusTreeValidationError::EmptyNonRootLeaf);
                }

                if leaf
                    .entries
                    .windows(2)
                    .any(|pair| pair[0].key() >= pair[1].key())
                {
                    return Err(BPlusTreeValidationError::UnsortedKeys);
                }

                leaf_order.push(page_id);
                leaf_depths.push(depth);

                let first = leaf.entries.first().map(|e| e.key().to_vec());
                let last = leaf.entries.last().map(|e| e.key().to_vec());

                Ok(first.zip(last))
            }

            BTreeNode::Internal(internal) => {
                if internal.is_overflow() {
                    return Err(BPlusTreeValidationError::OverflowingNode);
                }

                if internal.first_child().is_none() || internal.num_keys() == 0 {
                    return Err(BPlusTreeValidationError::InvalidInternalNode);
                }

                if internal
                    .entries()
                    .windows(2)
                    .any(|pair| pair[0].key >= pair[1].key)
                {
                    return Err(BPlusTreeValidationError::UnsortedKeys);
                }

                let mut ranges = Vec::new();

                for child in internal.children() {
                    ranges.push(self.validate_subtree(
                        child,
                        visited,
                        leaf_order,
                        leaf_depths,
                        depth + 1,
                    )?);
                }

                for (index, entry) in internal.entries().iter().enumerate() {
                    let (_, left_max) = ranges[index]
                        .as_ref()
                        .ok_or(BPlusTreeValidationError::InvalidInternalNode)?;

                    let (right_min, _) = ranges[index + 1]
                        .as_ref()
                        .ok_or(BPlusTreeValidationError::InvalidInternalNode)?;

                    if left_max >= &entry.key || right_min < &entry.key {
                        return Err(BPlusTreeValidationError::InvalidKeyRange);
                    }
                }

                let min = ranges
                    .first()
                    .unwrap()
                    .as_ref()
                    .map(|range| range.0.clone());

                let max = ranges.last().unwrap().as_ref().map(|range| range.1.clone());
                Ok(min.zip(max))
            }
        }
    }
}

#[cfg(test)]
mod test {
    use std::{collections::BTreeMap, env, fs::remove_file};

    use crate::{
        buffer_pool::manager::BufferPoolManager, disk_manager::DiskManager,
        wal::log_manager::LogManager,
    };

    use super::*;

    /// Database and log paths that are removed when the test ends.
    struct TestFiles {
        db: String,
        wal: String,
    }

    impl TestFiles {
        /// `name` must be unique per test, since tests run in parallel.
        fn new(name: &str) -> Self {
            let db = env::temp_dir()
                .join(format!("toydb_btree_{name}.db"))
                .to_string_lossy()
                .into_owned();
            let files = TestFiles {
                wal: format!("{db}.wal"),
                db,
            };
            files.remove();
            files
        }

        fn remove(&self) {
            let _ = remove_file(&self.db);
            let _ = remove_file(&self.wal);
        }
    }

    impl Drop for TestFiles {
        fn drop(&mut self) {
            self.remove();
        }
    }

    fn create_tree(files: &TestFiles, frames: usize) -> (BPlusTree, Arc<TransactionManager>) {
        let log = Arc::new(LogManager::open(&files.wal).unwrap());
        let txns = Arc::new(TransactionManager::new(Arc::clone(&log)));
        let disk = DiskManager::open(&files.db, Arc::clone(&txns)).unwrap();
        let bpm = Arc::new(BufferPoolManager::new(disk, log, frames));
        let storage = NodeStorage::new(bpm, Arc::clone(&txns));
        let tree = BPlusTree::new(storage, None, Arc::clone(&txns)).unwrap();

        (tree, txns)
    }

    fn short_key(i: usize) -> Vec<u8> {
        format!("key{i:03}").into_bytes()
    }

    /// A 255-byte key, so internal nodes fill quickly.
    fn long_key(i: usize) -> Vec<u8> {
        format!("key{i:0252}").into_bytes()
    }

    /// A unique key between 8 and 255 bytes long.
    fn varied_key(i: usize) -> Vec<u8> {
        let mut key = format!("key{i:05}").into_bytes();
        key.resize(8 + (i * 97) % 248, b'k');
        key
    }

    /// Inserts one key in its own transaction.
    fn insert(tree: &mut BPlusTree, txns: &TransactionManager, key: &[u8], value: &[u8]) {
        let id = txns.begin_transaction().unwrap();
        tree.insert(key, value, id).unwrap();
        txns.commit_transaction(id).unwrap();
    }

    /// Removes one existing key in its own transaction.
    fn remove(tree: &mut BPlusTree, txns: &TransactionManager, key: &[u8]) {
        let id = txns.begin_transaction().unwrap();
        assert!(tree.remove(key, id).unwrap());
        txns.commit_transaction(id).unwrap();
    }

    fn assert_valid(tree: &mut BPlusTree) {
        assert!(tree.validate().unwrap());
    }

    #[test]
    fn insert_and_search() {
        let files = TestFiles::new("search");
        let (mut tree, txns) = create_tree(&files, 4);

        for i in (0..100).rev() {
            let value = format!("value{i:03}").into_bytes();
            insert(&mut tree, &txns, &short_key(i), &value);
        }

        assert_valid(&mut tree);
        for i in 0..100 {
            let value = format!("value{i:03}").into_bytes();
            assert_eq!(tree.search(&short_key(i)).unwrap(), Some(value));
        }
    }

    #[test]
    fn insert_and_remove() {
        let files = TestFiles::new("remove");
        let (mut tree, txns) = create_tree(&files, 4);

        for i in 0..100 {
            insert(&mut tree, &txns, &short_key(i), b"value");
        }
        remove(&mut tree, &txns, &short_key(2));

        assert_valid(&mut tree);
        assert_eq!(tree.search(&short_key(2)).unwrap(), None);
    }

    /// 38 entries of 100 bytes: two leaves under one root.
    fn two_leaves(files: &TestFiles) -> (BPlusTree, Arc<TransactionManager>) {
        let (mut tree, txns) = create_tree(files, 4);
        for i in (0..38).rev() {
            insert(&mut tree, &txns, &short_key(i), &[b'x'; 100]);
        }
        (tree, txns)
    }

    fn short_keys(range: std::ops::Range<usize>) -> Vec<Vec<u8>> {
        range.map(short_key).collect()
    }

    fn long_keys(range: std::ops::Range<usize>) -> Vec<Vec<u8>> {
        range.map(long_key).collect()
    }

    #[test]
    fn leaf_split() {
        let files = TestFiles::new("leaf_split");
        let (mut tree, _txns) = two_leaves(&files);

        let layout = tree.tree_layout().unwrap();
        assert_eq!(layout[0][0], vec![short_key(19)]);
        assert_eq!(layout[1][0], short_keys(0..19));
        assert_eq!(layout[1][1], short_keys(19..38));
        assert_valid(&mut tree);
    }

    #[test]
    fn leaf_redistribution() {
        let files = TestFiles::new("leaf_redistribute");
        let (mut tree, txns) = two_leaves(&files);

        for i in 0..10 {
            remove(&mut tree, &txns, &short_key(i));
        }

        let layout = tree.tree_layout().unwrap();
        assert_eq!(layout[0][0], vec![short_key(24)]);
        assert_eq!(layout[1][0], short_keys(10..24));
        assert_eq!(layout[1][1], short_keys(24..38));
        assert_valid(&mut tree);
    }

    #[test]
    fn leaf_merge() {
        let files = TestFiles::new("leaf_merge");
        let (mut tree, txns) = two_leaves(&files);

        for i in (33..38).chain(0..10) {
            remove(&mut tree, &txns, &short_key(i));
        }

        assert_eq!(tree.height().unwrap(), 1);
        assert_eq!(tree.tree_layout().unwrap()[0][0], short_keys(10..33));
        assert_valid(&mut tree);
    }

    #[test]
    fn internal_split() {
        let files = TestFiles::new("internal_split");
        let (mut tree, txns) = create_tree(&files, 4);

        for i in (0..17).rev() {
            insert(&mut tree, &txns, &long_key(i), &[b'x'; 3811]);
        }

        let layout = tree.tree_layout().unwrap();
        assert_eq!(layout[1][0], long_keys(1..9));
        assert_eq!(layout[1][1], long_keys(10..17));
        assert_valid(&mut tree);
    }

    #[test]
    fn internal_redistribution() {
        let files = TestFiles::new("internal_redistribute");
        let (mut tree, txns) = create_tree(&files, 4);

        for i in 0..19 {
            insert(&mut tree, &txns, &long_key(i), &[b'x'; 3811]);
        }
        for i in 0..5 {
            remove(&mut tree, &txns, &long_key(i));
        }

        let layout = tree.tree_layout().unwrap();
        assert_eq!(layout[1][0], long_keys(6..12));
        assert_eq!(layout[1][1], long_keys(13..19));
        assert_valid(&mut tree);
    }

    #[test]
    fn internal_merge() {
        let files = TestFiles::new("internal_merge");
        let (mut tree, txns) = create_tree(&files, 4);

        for i in 0..17 {
            insert(&mut tree, &txns, &long_key(i), &[b'x'; 3811]);
        }
        for i in 0..5 {
            remove(&mut tree, &txns, &long_key(i));
        }

        let layout = tree.tree_layout().unwrap();
        assert_eq!(layout[0].len(), 1);
        assert_eq!(layout[0][0], long_keys(6..17));
        assert_valid(&mut tree);
    }

    #[test]
    fn redistribution_can_split_the_root() {
        let files = TestFiles::new("root_overflow");
        let (mut tree, txns) = create_tree(&files, 4);
        let txn_id = txns.begin_transaction().unwrap();

        // 1. A left leaf that underflows once its small entry is removed.
        let mut left = LeafNode::new();
        left.insert(LeafEntry::new(b"a0".to_vec(), vec![1; 300]))
            .unwrap();
        let mut large_a_key = vec![b'a'];
        large_a_key.extend(std::iter::repeat(b'x').take(254));
        left.insert(LeafEntry::new(large_a_key, vec![2; 300]))
            .unwrap();

        // 2. A right leaf big enough to force redistribution, not a merge.
        let mut right = LeafNode::new();
        right
            .insert(LeafEntry::new(b"b".to_vec(), vec![3; 500]))
            .unwrap();
        for i in 0..5 {
            let mut key = vec![b'c', b'0' + i];
            key.extend(std::iter::repeat(b'z').take(253));
            right.insert(LeafEntry::new(key, vec![4; 400])).unwrap();
        }

        // 3. More leaves with long keys, so the root is nearly full.
        let mut leaves = vec![left, right];
        let mut separators = Vec::new();
        for byte in b'd'..=b'r' {
            let mut key = vec![byte];
            key.extend(std::iter::repeat(b'z').take(254));
            separators.push(key.clone());

            let mut leaf = LeafNode::new();
            leaf.insert(LeafEntry::new(key, Vec::new())).unwrap();
            leaves.push(leaf);
        }

        // 4. Allocate all pages first, then link and write the leaves.
        let ids: Vec<PageId> = (0..leaves.len())
            .map(|_| {
                tree.storage
                    .allocate_node(txn_id, &BTreeNode::Leaf(LeafNode::new()))
                    .unwrap()
            })
            .collect();

        for (index, mut leaf) in leaves.into_iter().enumerate() {
            leaf.set_next_leaf(ids.get(index + 1).copied());
            tree.storage
                .write_node(txn_id, ids[index], &BTreeNode::Leaf(leaf))
                .unwrap();
        }

        // 5. Build the root over them.
        let mut root = InternalNode::new();
        root.set_first_child(ids[0]).unwrap();
        root.insert_separator(b"b".to_vec(), ids[1]).unwrap();
        for (index, key) in separators.into_iter().enumerate() {
            root.insert_separator(key, ids[index + 2]).unwrap();
        }
        tree.root_page_id = tree
            .storage
            .allocate_node(txn_id, &BTreeNode::Internal(root))
            .unwrap();
        assert_eq!(tree.height().unwrap(), 2);

        // 6. The longer separator overflows the root, which must split.
        assert!(tree.remove(b"a0", txn_id).unwrap());
        assert_eq!(tree.height().unwrap(), 3);
        assert_valid(&mut tree);

        txns.commit_transaction(txn_id).unwrap();
    }

    #[test]
    fn valid_after_every_insert_and_delete() {
        let files = TestFiles::new("every_step");
        let (mut tree, txns) = create_tree(&files, 4);
        let txn_id = txns.begin_transaction().unwrap();
        let keys: Vec<Vec<u8>> = (0..500)
            .map(|i| format!("key{i:04}").into_bytes())
            .collect();

        for key in &keys {
            tree.insert(key, b"value", txn_id).unwrap();
            assert_valid(&mut tree);
        }
        for key in keys.iter().rev() {
            assert!(tree.remove(key, txn_id).unwrap());
            assert_valid(&mut tree);
        }

        assert_eq!(tree.height().unwrap(), 1);
        txns.commit_transaction(txn_id).unwrap();
    }

    #[test]
    fn variable_length_keys_on_a_deep_tree() {
        const KEYS: usize = 600;
        let files = TestFiles::new("deep");
        let (mut tree, txns) = create_tree(&files, 16);
        let txn_id = txns.begin_transaction().unwrap();
        let mut expected = BTreeMap::new();

        // 1. Insert in a scrambled order (7919 is coprime with KEYS).
        for n in 0..KEYS {
            let i = (n * 7919) % KEYS;
            let value = vec![b'v'; 1000];
            tree.insert(&varied_key(i), &value, txn_id).unwrap();
            expected.insert(varied_key(i), value);
        }
        assert_valid(&mut tree);
        assert!(tree.height().unwrap() >= 3, "tree is too shallow");

        // 2. Delete everything in another order, checking as we go.
        for n in 0..KEYS {
            let i = (n * 3571) % KEYS;
            assert!(tree.remove(&varied_key(i), txn_id).unwrap());
            expected.remove(&varied_key(i));

            if n % 25 == 0 {
                assert_valid(&mut tree);
                for (key, value) in &expected {
                    assert_eq!(tree.search(key).unwrap().as_ref(), Some(value));
                }
            }
        }

        assert_eq!(tree.height().unwrap(), 1);
        txns.commit_transaction(txn_id).unwrap();
    }

    #[test]
    fn redistribution_that_underfills_a_parent_rebalances_it() {
        let files = TestFiles::new("underfull_parent");
        let (mut tree, txns) = create_tree(&files, 4);
        let txn_id = txns.begin_transaction().unwrap();

        let long = |byte: u8| {
            let mut key = vec![byte];
            key.resize(255, b'a');
            key
        };
        let leaf = |entries: &[(&[u8], usize)]| {
            let mut leaf = LeafNode::new();
            for &(key, len) in entries {
                leaf.insert(LeafEntry::new(key.to_vec(), vec![b'x'; len]))
                    .unwrap();
            }
            leaf
        };

        // 1. Left parent P: five leaves. Removing `a0` underfills the first,
        //    and redistribution swaps P's long "b" separator for "c".
        let b = long(b'b');
        let mut leaves = vec![
            leaf(&[(b"a0", 300), (b"a1", 700)]),
            leaf(&[(&b, 500), (b"c", 900), (b"d", 900)]),
        ];
        for byte in [b'e', b'f', b'g'] {
            leaves.push(leaf(&[(&long(byte), 0)]));
        }
        // 2. Right parent Q: five more leaves, all from "m" upward.
        leaves.push(leaf(&[(b"m", 0)]));
        for byte in [b'n', b'o', b'p', b'q'] {
            leaves.push(leaf(&[(&long(byte), 0)]));
        }
        let firsts: Vec<Vec<u8>> = leaves
            .iter()
            .map(|l| l.first_key().unwrap().to_vec())
            .collect();

        // 3. Write and link the leaves.
        let ids: Vec<PageId> = (0..leaves.len())
            .map(|_| {
                tree.storage
                    .allocate_node(txn_id, &BTreeNode::Leaf(LeafNode::new()))
                    .unwrap()
            })
            .collect();
        for (index, mut node) in leaves.into_iter().enumerate() {
            node.set_next_leaf(ids.get(index + 1).copied());
            tree.storage
                .write_node(txn_id, ids[index], &BTreeNode::Leaf(node))
                .unwrap();
        }

        // 4. Build P, Q and the root above them.
        let mut parents = Vec::new();
        for start in [0, 5] {
            let mut node = InternalNode::new();
            node.set_first_child(ids[start]).unwrap();
            for i in start + 1..start + 5 {
                node.insert_separator(firsts[i].clone(), ids[i]).unwrap();
            }
            parents.push(
                tree.storage
                    .allocate_node(txn_id, &BTreeNode::Internal(node))
                    .unwrap(),
            );
        }
        let mut root = InternalNode::new();
        root.set_first_child(parents[0]).unwrap();
        root.insert_separator(b"m".to_vec(), parents[1]).unwrap();
        tree.root_page_id = tree
            .storage
            .allocate_node(txn_id, &BTreeNode::Internal(root))
            .unwrap();
        assert_eq!(tree.height().unwrap(), 3);
        assert_valid(&mut tree);

        // 5. P becomes underfull, merges with Q and the root collapses.
        assert!(tree.remove(b"a0", txn_id).unwrap());

        let layout = tree.tree_layout().unwrap();
        assert_eq!(layout.len(), 2, "parent was not rebalanced");
        assert_eq!(layout[0][0].len(), 9);
        assert_eq!(layout[0][0][0], b"c".to_vec());
        assert_eq!(layout[1].len(), 10);
        assert_valid(&mut tree);

        txns.commit_transaction(txn_id).unwrap();
    }
}
