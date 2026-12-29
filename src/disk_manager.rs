#![doc = include_str!("../docs/disk_manager.md")]

use crate::errors::{DbError, Result};
use crate::page::{PAGE_SIZE, Page, PageId};
use crate::transaction_manager::TransactionManager;
use crate::wal::log_record::LogBody;
use std::fs::{File, OpenOptions};
use std::os::unix::fs::{FileExt, OpenOptionsExt};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};

/// Reads, writes and allocates fixed-size pages in the database file.
pub struct DiskManager {
    file: File,
    /// ID the next allocation will use. Also the exclusive upper bound for
    /// reads and writes.
    next_page_id: AtomicU64,
    /// Serializes allocations.
    alloc_lock: Mutex<()>,
    transaction_manager: Arc<TransactionManager>,
    #[cfg(test)]
    pub(crate) faults: Faults,
}

impl DiskManager {
    /// Opens or creates the database file. An empty file gets a blank page 0,
    /// which is reserved for the database header.
    ///
    /// # Errors
    ///
    /// Fails on I/O errors, or with `FileNotPageAligned` if the length is not a
    /// whole number of pages.
    pub fn open(path: &str, transaction_manager: Arc<TransactionManager>) -> Result<Self> {
        // 1. Open the file.
        let file = OpenOptions::new()
            .read(true)
            .write(true)
            .create(true)
            // Bypass the OS page cache; the buffer pool is our cache. Buffers
            // (`Page`), offsets and lengths are all 4096-aligned, as required.
            // This does not make writes durable: `sync` is still needed.
            .custom_flags(libc::O_DIRECT)
            .open(path)?;

        // 2. Check its length.
        let mut len = file.metadata()?.len();

        if len % PAGE_SIZE as u64 != 0 {
            return Err(DbError::FileNotPageAligned { len });
        }

        // 3. Work out the next page ID.
        if len == 0 {
            let mut page = Page::new(PageId(0));
            page.stamp_checksum();
            file.write_all_at(page.data(), 0)?;
            file.sync_all()?;
            len = PAGE_SIZE as u64;
        }

        Ok(Self {
            file,
            next_page_id: AtomicU64::new(len / PAGE_SIZE as u64),
            alloc_lock: Mutex::new(()),
            transaction_manager,
            #[cfg(test)]
            faults: Faults::default(),
        })
    }

    /// Number of page IDs in use, including the reserved page 0.
    pub fn page_count(&self) -> u64 {
        self.next_page_id.load(Ordering::Acquire)
    }

    /// Returns `PageOutOfBounds` if `page_id` has not been allocated.
    pub fn check_bounds(&self, page_id: PageId) -> Result<()> {
        let page_count = self.page_count();

        if page_id.0 >= page_count {
            return Err(DbError::PageOutOfBounds {
                page_id,
                page_count,
            });
        }

        Ok(())
    }

    /// Stamps the checksum and writes, without a bounds check.
    fn write_raw(&self, page: &mut Page) -> Result<()> {
        let offset: u64 = page.id().0 * PAGE_SIZE as u64;

        page.stamp_checksum();

        self.file.write_all_at(page.data(), offset)?;

        Ok(())
    }

    /// Writes an allocated page. This does not sync; see [`sync`](Self::sync).
    ///
    /// The caller must have flushed the log up to the page's LSN.
    pub fn write(&self, page: &mut Page) -> Result<()> {
        self.check_bounds(page.id())?;

        #[cfg(test)]
        self.faults.apply(page.id())?;

        self.write_raw(page)?;

        Ok(())
    }

    /// Reads a page and verifies its checksum.
    ///
    /// # Errors
    ///
    /// `PageOutOfBounds`, `PageChecksumMismatch` or an I/O error.
    pub fn read(&self, page_id: PageId) -> Result<Page> {
        // 1. Check bounds.
        self.check_bounds(page_id)?;
        // Computed after the check, so a corrupt ID cannot overflow.
        let offset = page_id.0 * PAGE_SIZE as u64;

        // 2. Read the bytes.
        let mut page = Page::new(page_id);
        self.file.read_exact_at(page.data_mut(), offset)?;

        // 3. Verify the checksum.
        if !page.verify_checksum() {
            return Err(DbError::PageChecksumMismatch(page_id));
        }

        Ok(page)
    }

    /// Extends the file by one zeroed page, logged under `txn_id`.
    ///
    /// The log is flushed before the file is written. Aborted allocations are
    /// not reclaimed.
    pub fn allocate_page(&self, txn_id: u64) -> Result<Page> {
        // 1. Take the allocation lock.
        let _guard = self.alloc_lock.lock().expect("allocation lock poisoned");

        // 2. Choose the ID.
        let page_id = PageId(self.next_page_id.load(Ordering::Relaxed));
        let mut page = Page::new(page_id);

        // 3. Log the allocation.
        let lsn = self
            .transaction_manager
            .update_transaction(txn_id, LogBody::NewPage { page_id })?;

        page.set_lsn(lsn);

        // 4. Make the record durable.
        self.transaction_manager.flush_wal_up_to(lsn)?;

        // 5. Extend the file.
        self.write_raw(&mut page)?;

        // 6. Publish the ID.
        // Publish the ID only once the page exists in the file.
        self.next_page_id.store(page_id.0 + 1, Ordering::Release);

        Ok(page)
    }

    /// Forces written data to stable storage.
    pub fn sync(&self) -> Result<()> {
        self.file.sync_data()?;
        Ok(())
    }
}

/// Lets unit tests fail or pause page writes.
#[cfg(test)]
#[derive(Default)]
pub(crate) struct Faults {
    /// Writes to these pages fail.
    pub(crate) fail: Mutex<std::collections::HashSet<PageId>>,
    /// The next write to this page waits twice on the barrier: once to say it
    /// has started, once to be released.
    pub(crate) pause: Mutex<Option<(PageId, Arc<std::sync::Barrier>)>>,
}

#[cfg(test)]
impl Faults {
    fn apply(&self, page_id: PageId) -> Result<()> {
        let barrier = self.pause.lock().unwrap().take_if(|(id, _)| *id == page_id);

        if let Some((_, barrier)) = barrier {
            barrier.wait();
            barrier.wait();
        }

        if self.fail.lock().unwrap().contains(&page_id) {
            return Err(std::io::Error::other("injected write failure").into());
        }
        Ok(())
    }
}
