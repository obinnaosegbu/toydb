//! Moves nodes between the tree and buffer pool pages, logging every change.

use std::sync::Arc;

use crate::{
    btree::{
        btree_node::BTreeNode,
        serialization::{node_to_page, page_to_node},
    },
    buffer_pool::manager::BufferPoolManager,
    errors::Result,
    page::{Page, PageId},
    transaction_manager::TransactionManager,
    wal::log_record::{LogBody, TxnId},
};

/// Node-level access to pages.
pub struct NodeStorage {
    buffer_pool: Arc<BufferPoolManager>,
    transaction_manager: Arc<TransactionManager>,
}

impl NodeStorage {
    /// Creates storage over a shared buffer pool and transaction manager.
    pub fn new(
        buffer_pool: Arc<BufferPoolManager>,
        transaction_manager: Arc<TransactionManager>,
    ) -> Self {
        Self {
            buffer_pool,
            transaction_manager,
        }
    }

    /// Reads and decodes the node in `page_id`.
    ///
    /// # Errors
    ///
    /// Fails if the page cannot be fetched or does not hold a valid node.
    pub fn read_node(&self, page_id: PageId) -> Result<BTreeNode> {
        let page_guard = self.buffer_pool.fetch_page_read(page_id)?;
        page_to_node(&page_guard)
    }

    /// Replaces the node in `page_id`, logging the change under `txn_id`.
    ///
    /// # Errors
    ///
    /// Fails if the node does not serialize, the page cannot be fetched or the
    /// log append fails. The page is left unchanged in each case.
    pub fn write_node(&self, txn_id: TxnId, page_id: PageId, node: &BTreeNode) -> Result<()> {
        // 1. Serialize the node.
        // Serialize first so a bad node is rejected before anything is logged.
        let new_page = node_to_page(page_id, node)?;
        // 2. Latch the page.
        let mut page_guard = self.buffer_pool.fetch_page_write(page_id)?;

        // 3. Log, then apply.
        self.log_and_apply(txn_id, page_id, &mut page_guard, new_page)
    }

    /// Allocates a page, writes `node` to it and returns its ID.
    ///
    /// # Errors
    ///
    /// Fails if allocation, serialization or logging fails. The allocated page
    /// is not released here.
    pub fn allocate_node(&self, txn_id: TxnId, node: &BTreeNode) -> Result<PageId> {
        // 1. Allocate a latched page.
        let mut page_guard = self.buffer_pool.fetch_new_page(txn_id)?;
        let page_id = page_guard.id();
        // 2. Serialize the node.
        let new_page = node_to_page(page_id, node)?;

        // 3. Log, then apply.
        self.log_and_apply(txn_id, page_id, &mut page_guard, new_page)?;

        Ok(page_id)
    }

    /// Appends a full before and after image to the log, then updates the
    /// cached page. The caller holds the page's write guard throughout.
    ///
    /// The logged after image does not yet carry the new LSN, so redo must set
    /// it from the log record.
    fn log_and_apply(
        &self,
        txn_id: TxnId,
        page_id: PageId,
        page: &mut Page,
        mut new_page: Page,
    ) -> Result<()> {
        // 1. Build the record.
        let body = LogBody::Update {
            page_id,
            before: page.data().to_vec(),
            after: new_page.data().to_vec(),
        };

        // 2. Append it to the log.
        // Log first: the page changes only once the record is accepted.
        let lsn = self.transaction_manager.update_transaction(txn_id, body)?;
        // 3. Stamp the LSN and update the cached page.
        new_page.set_lsn(lsn);
        page.data_mut().copy_from_slice(new_page.data());

        Ok(())
    }
}
