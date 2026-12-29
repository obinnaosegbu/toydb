#![doc = include_str!("../../docs/database.md")]

use std::sync::Arc;

use crate::{
    btree::{bplus_tree::BPlusTree, node_storage::NodeStorage},
    buffer_pool::manager::BufferPoolManager,
    disk_manager::DiskManager,
    errors::{DbError, Result},
    page::{PAGE_HEADER_SIZE, Page, PageId},
    transaction_manager::TransactionManager,
    wal::log_manager::LogManager,
    wal::log_record::{LogBody, TxnId},
};

/// The on-page layout of the database header.
pub mod metadata;

use metadata::DatabaseMetadata;

/// Page 0 always holds the database header. This is also why PageId(0) can
/// mean "no page" inside B-tree nodes (see serialization.rs).
const HEADER_PAGE_ID: PageId = PageId(0);
/// Number of frames. Deliberately small, so eviction happens often.
const BUFFER_POOL_SIZE: usize = 4;
const MAGIC_NUMBER: &[u8; 7] = b"TOYDB\x00\xFF";
const VERSION: u8 = 1;

/// A key-value store over a B+ tree. Each `insert` and `remove` is one
/// transaction.
pub struct Database {
    btree: BPlusTree,
    bpm: Arc<BufferPoolManager>,
    transaction_manager: Arc<TransactionManager>,
    /// In-memory copy of the header page.
    meta: DatabaseMetadata,
}

impl Database {
    /// Opens or creates the database at `path`, with its log at `path.wal`.
    ///
    /// # Errors
    ///
    /// Fails on I/O errors or if either file is invalid. No recovery is run.
    pub fn open(path: &str) -> Result<Self> {
        // 1. Open the log, transaction manager, data file and buffer pool.
        let log_manager = Arc::new(LogManager::open(&format!("{path}.wal"))?);
        let transaction_manager = Arc::new(TransactionManager::new(Arc::clone(&log_manager)));
        let disk_manager = DiskManager::open(path, Arc::clone(&transaction_manager))?;
        let bpm = Arc::new(BufferPoolManager::new(
            disk_manager,
            log_manager,
            BUFFER_POOL_SIZE,
        ));

        // 2. Read the header, writing one first if page 0 is still blank.
        let meta = Self::load_header(&bpm, &transaction_manager)?;

        // 3. Open the tree, creating an empty root if none is recorded.
        let storage = NodeStorage::new(Arc::clone(&bpm), Arc::clone(&transaction_manager));
        let btree = BPlusTree::new(storage, meta.root_page_id, Arc::clone(&transaction_manager))?;

        let mut db = Self {
            btree,
            bpm,
            transaction_manager,
            meta,
        };

        // 4. Record a newly created root.
        if db.meta.root_page_id.is_none() {
            let txn_id = db.transaction_manager.begin_transaction()?;
            db.sync_root_pointer(txn_id)?;
            db.transaction_manager.commit_transaction(txn_id)?;
        }

        // 5. Make the initial state durable.
        db.bpm.flush_all_pages()?;

        Ok(db)
    }

    /// Inserts a new key and commits.
    ///
    /// # Errors
    ///
    /// Fails for a duplicate, empty or oversized entry, or on storage errors.
    /// The failed transaction is not rolled back.
    pub fn insert(&mut self, key: &str, value: &str) -> Result<()> {
        // 1. Begin.
        let txn_id = self.transaction_manager.begin_transaction()?;

        // 2. Change the tree, and the header if the root moved.
        self.btree
            .insert(key.as_bytes(), value.as_bytes(), txn_id)?;
        self.sync_root_pointer(txn_id)?;

        // 3. Commit.
        self.transaction_manager.commit_transaction(txn_id)?;

        Ok(())
    }

    /// Returns the value for `key`, if present.
    pub fn get(&mut self, key: &str) -> Result<Option<String>> {
        let value = self.btree.search(key.as_bytes())?;

        Ok(value.map(|bytes| String::from_utf8_lossy(&bytes).into_owned()))
    }

    /// Removes `key` and commits. Returns true if the key existed.
    pub fn remove(&mut self, key: &str) -> Result<bool> {
        // 1. Begin.
        let txn_id = self.transaction_manager.begin_transaction()?;

        // 2. Change the tree, and the header if the root moved.
        let removed = self.btree.remove(key.as_bytes(), txn_id)?;
        self.sync_root_pointer(txn_id)?;

        // 3. Commit.
        self.transaction_manager.commit_transaction(txn_id)?;

        Ok(removed)
    }

    /// The tree's root changes when the root splits or shrinks. The header
    /// must always point at the current root, so after every tree operation we
    /// rewrite it (inside the same transaction) if the root moved.
    fn sync_root_pointer(&mut self, txn_id: TxnId) -> Result<()> {
        // 1. Stop if the root has not moved.
        let current = Some(self.btree.root_page_id());

        if self.meta.root_page_id == current {
            return Ok(());
        }

        // 2. Update the copy in memory.
        let previous = self.meta.root_page_id;
        self.meta.root_page_id = current;

        // 3. Write it to the header page.
        if let Err(e) = self.write_header(txn_id) {
            // Keep memory matching the page so the next operation retries.
            self.meta.root_page_id = previous;
            return Err(e);
        }

        Ok(())
    }

    fn write_header(&self, txn_id: TxnId) -> Result<()> {
        let mut page_guard = self.bpm.fetch_page_write(HEADER_PAGE_ID)?;

        Self::log_and_write_header(
            &self.transaction_manager,
            txn_id,
            &mut page_guard,
            &self.meta,
        )
    }

    /// Reads and validates the header, creating it if page 0 is blank.
    fn load_header(bpm: &BufferPoolManager, txn: &TransactionManager) -> Result<DatabaseMetadata> {
        // 1. Look at page 0.
        let page_guard = bpm.fetch_page_read(HEADER_PAGE_ID)?;
        let is_blank = page_guard.data()[PAGE_HEADER_SIZE..]
            .iter()
            .all(|&b| b == 0);

        // 2. An existing header must have our magic number and version.
        if !is_blank {
            let meta = DatabaseMetadata::deserialize(page_guard.data());

            if meta.magic_number.as_slice() != MAGIC_NUMBER.as_slice() {
                return Err(DbError::InvalidMagic("database file"));
            }
            if meta.version != VERSION {
                return Err(DbError::InvalidPageData("header: unsupported version"));
            }
            return Ok(meta);
        }

        // Release the read latch before asking for the write latch.
        drop(page_guard);

        // 3. Otherwise write a fresh header in its own transaction.
        let meta = DatabaseMetadata {
            root_page_id: None,
            magic_number: MAGIC_NUMBER.to_vec(),
            version: VERSION,
            checkpoint_lsn: 0,
        };

        let txn_id = txn.begin_transaction()?;
        let mut page_guard = bpm.fetch_page_write(HEADER_PAGE_ID)?;
        Self::log_and_write_header(txn, txn_id, &mut page_guard, &meta)?;

        // Release the page latch before commit, which waits on the disk.
        drop(page_guard);
        txn.commit_transaction(txn_id)?;

        Ok(meta)
    }

    /// WAL rule: log the change first, then apply it to the page.
    fn log_and_write_header(
        txn: &TransactionManager,
        txn_id: TxnId,
        page: &mut Page,
        meta: &DatabaseMetadata,
    ) -> Result<()> {
        // 1. Build the record from the old and new images.
        let bytes = meta.serialize();

        let body = LogBody::Update {
            page_id: page.id(),
            before: page.data().to_vec(),
            after: bytes.to_vec(),
        };

        // 2. Log it.
        let lsn = txn.update_transaction(txn_id, body)?;

        // 3. Apply it, then set the LSN.
        page.data_mut().copy_from_slice(&bytes);
        page.set_lsn(lsn);

        Ok(())
    }
}
