use std::collections::{HashMap, HashSet};
use std::sync::{Arc, Condvar, Mutex, MutexGuard, RwLock, RwLockWriteGuard};

use crate::buffer_pool::{
    page_guard::{ReadPageGuard, WritePageGuard},
    replacer::LruReplacer,
};
use crate::disk_manager::DiskManager;
use crate::errors::{DbError, Result};
use crate::page::{Page, PageId};
use crate::wal::log_manager::LogManager;

/// Index of a frame in the pool.
#[derive(Clone, Copy, Debug)]
pub struct FrameId(pub usize);

/// A slot holding at most one page, protected by its own latch.
struct Frame {
    page: RwLock<Option<Page>>,
}

/// Bookkeeping for a frame, protected by the pool lock.
struct FrameMeta {
    dirty: bool,
    pin_count: u32,
    /// The page this frame holds, mirroring the page table.
    page_id: Option<PageId>,
}

/// Everything guarded by the pool lock.
struct Inner {
    page_table: HashMap<PageId, FrameId>,
    free_list: Vec<FrameId>,
    replacer: LruReplacer,
    frame_metadata: Vec<FrameMeta>,
    loading: HashSet<PageId>,
    /// Pages whose cached copy was lost to a panic. They stay unavailable until
    /// restart, because the copy on disk may be out of date.
    poisoned_pages: HashSet<PageId>,
}

/// Caches disk pages in a fixed number of frames.
pub struct BufferPoolManager {
    frames: Vec<Frame>,
    inner: Mutex<Inner>,
    disk_manager: DiskManager,
    load_done: Condvar,
    log_manager: Arc<LogManager>,
}

// Pin rules:
//   Inner::pin    -> +1, frame becomes unevictable
//   Inner::unpin  -> -1, frame becomes evictable when it reaches 0
// `release_frame` and `quarantine_frame` reset the count to 0 for frames that
// are leaving normal use.
impl Inner {
    fn pin(&mut self, id: FrameId) {
        self.frame_metadata[id.0].pin_count += 1;
        self.replacer.mark_unevictable(id.0);
    }

    /// Returns false if the frame was not pinned (a caller bug).
    fn unpin(&mut self, id: FrameId, dirty: bool) -> bool {
        let meta = &mut self.frame_metadata[id.0];

        if meta.pin_count == 0 {
            return false;
        }

        meta.pin_count -= 1;
        meta.dirty |= dirty;

        if meta.pin_count == 0 {
            self.replacer.mark_evictable(id.0);
        }

        true
    }

    /// Gives a frame back to the free list (e.g. a disk read failed).
    fn release_frame(&mut self, id: FrameId) {
        let meta = &mut self.frame_metadata[id.0];
        meta.pin_count = 0;
        meta.dirty = false;
        meta.page_id = None;
        self.free_list.push(id);
    }

    /// Retires a frame whose latch is poisoned. It is neither free nor
    /// evictable, and its page is blocked. Safe to call more than once.
    fn quarantine_frame(&mut self, id: FrameId) {
        self.replacer.mark_unevictable(id.0);

        let meta = &mut self.frame_metadata[id.0];
        meta.pin_count = 0;
        meta.dirty = false;

        if let Some(page_id) = meta.page_id.take() {
            self.page_table.remove(&page_id);
            self.poisoned_pages.insert(page_id);
        }
    }

    fn check_not_poisoned(&self, page_id: PageId) -> Result<()> {
        if self.poisoned_pages.contains(&page_id) {
            return Err(DbError::LockPoisoned("page is quarantined"));
        }
        Ok(())
    }
}

/// Clears a page's "loading" marker and wakes waiting threads when dropped.
///
/// Running this from `drop` means that the marker is removed whether the load
/// succeeds, returns an error or panics. Without it, waiters could sleep forever.
struct LoadGuard<'a> {
    bpm: &'a BufferPoolManager,
    page_id: PageId,
}

impl Drop for LoadGuard<'_> {
    fn drop(&mut self) {
        if let Ok(mut inner) = self.bpm.inner.lock() {
            inner.loading.remove(&self.page_id);
        }
        self.bpm.load_done.notify_all();
    }
}

impl BufferPoolManager {
    /// Creates a pool of `size` empty frames.
    pub fn new(disk_manager: DiskManager, log_manager: Arc<LogManager>, size: usize) -> Self {
        let frames = (0..size)
            .map(|_| Frame {
                page: RwLock::new(None),
            })
            .collect();

        let frame_metadata = (0..size)
            .map(|_| FrameMeta {
                dirty: false,
                pin_count: 0,
                page_id: None,
            })
            .collect();

        let inner = Inner {
            page_table: HashMap::new(),
            // Reversed so pop() hands out frames in order, starting from 0.
            free_list: (0..size).map(FrameId).rev().collect(),
            replacer: LruReplacer::new(size),
            frame_metadata,
            poisoned_pages: HashSet::new(),
            loading: HashSet::new(),
        };

        Self {
            frames,
            inner: Mutex::new(inner),
            disk_manager,
            load_done: Condvar::new(),
            log_manager,
        }
    }

    fn lock_inner(&self) -> MutexGuard<'_, Inner> {
        self.inner.lock().expect("buffer pool state lock poisoned")
    }

    /// Takes the frame's write latch. If it is poisoned, the frame is retired.
    ///
    /// The pool lock is held, so call this only for a frame nobody else is
    /// latching.
    fn write_latch_or_quarantine(
        &self,
        inner: &mut Inner,
        id: FrameId,
        ctx: &'static str,
    ) -> Result<RwLockWriteGuard<'_, Option<Page>>> {
        self.frames[id.0].page.write().map_err(|_| {
            inner.quarantine_frame(id);
            DbError::LockPoisoned(ctx)
        })
    }

    /// WAL rule: the log must be durable up to the page's LSN before the page
    /// itself is written.
    fn write_back(&self, page: &mut Page) -> Result<()> {
        self.log_manager.flush_up_to(page.lsn())?;
        self.disk_manager.write(page)?;
        Ok(())
    }

    /// Returns an empty frame that is already pinned (pin_count == 1).
    /// Takes it from the free list, or evicts the least recently used one.
    fn acquire_frame(&self) -> Result<FrameId> {
        loop {
            let mut inner = self.lock_inner();

            // 1. Use a free frame if there is one.
            if let Some(id) = inner.free_list.pop() {
                inner.pin(id);
                return Ok(id);
            }

            // 2. Otherwise pick a victim.
            let victim = inner.replacer.evict().ok_or(DbError::NoAvailableFrame)?;
            let id = FrameId(victim);

            // 3. Latch it.
            // evict() already removed the victim from the replacer, so every
            // failure path below must either put it back or retire it.
            // A poisoned victim is retired; try the next one instead of
            // failing a caller who asked for a different page.
            let Ok(mut guard) =
                self.write_latch_or_quarantine(&mut inner, id, "frame latch during eviction")
            else {
                continue;
            };

            let page = guard.as_mut().expect("evictable frame must hold a page");
            let old_page_id = page.id();
            let is_dirty = inner.frame_metadata[victim].dirty;

            // 4. Clean: take it immediately.
            if !is_dirty {
                inner.page_table.remove(&old_page_id);
                inner.frame_metadata[victim].page_id = None;
                inner.pin(id);
                return Ok(id);
            }

            // 5. Dirty: pin and release the pool lock.
            // Write outside the pool lock. The page stays in the page table so
            // other threads find this copy instead of reading a stale one.
            inner.pin(id);
            inner.frame_metadata[victim].dirty = false;
            drop(inner);

            // 6. Write it back.
            let write_result = self.write_back(page);
            let mut inner = self.lock_inner();

            if let Err(e) = write_result {
                // Restore the flag before releasing the latch, so a waiting
                // flush cannot mistake the page for clean.
                inner.frame_metadata[victim].dirty = true;
                drop(guard);
                inner.unpin(id, false);
                return Err(e);
            }
            drop(guard);

            // 7. Recheck, since others may have used it.
            let meta = &inner.frame_metadata[victim];

            // Take the frame only if nobody pinned or changed it meanwhile.
            if meta.pin_count == 1 && !meta.dirty {
                inner.page_table.remove(&old_page_id);
                inner.frame_metadata[victim].page_id = None;
                return Ok(id);
            }

            inner.unpin(id, false);
        }
    }

    /// Allocates a page into a pinned frame and returns it write-latched.
    fn new_page_raw(&self, txn_id: u64) -> Result<RwLockWriteGuard<'_, Option<Page>>> {
        // 1. Get a frame.
        let frame_id = self.acquire_frame()?;

        // 2. Allocate on disk.
        let page = match self.disk_manager.allocate_page(txn_id) {
            Ok(page) => page,
            Err(e) => {
                self.lock_inner().release_frame(frame_id);
                return Err(e.into());
            }
        };
        let page_id = page.id();

        // 3. Publish the page in the pool.
        // The frame is pinned and not in the page table, so nobody else can reach its latch.
        // It's okay to take it under inner since it doesn't wait.
        let mut inner = self.lock_inner();
        let mut guard =
            self.write_latch_or_quarantine(&mut inner, frame_id, "new page frame latch")?;

        *guard = Some(page);
        inner.frame_metadata[frame_id.0].dirty = true;
        inner.frame_metadata[frame_id.0].page_id = Some(page_id);
        inner.page_table.insert(page_id, frame_id);

        Ok(guard)
    }

    /// Allocates a new page for `txn_id`, pinned and write-latched.
    ///
    /// # Errors
    ///
    /// Fails if no frame is available or the disk manager cannot allocate.
    pub fn fetch_new_page(&self, txn_id: u64) -> Result<WritePageGuard<'_>> {
        let latch = self.new_page_raw(txn_id)?;
        let page_id = latch
            .as_ref()
            .expect("new_page_raw always stores a page")
            .id();
        Ok(WritePageGuard {
            bpm: self,
            page_id,
            latch: Some(latch),
        })
    }

    /// Returns the frame holding `page_id`, pinned.
    fn fetch_frame(&self, page_id: PageId) -> Result<FrameId> {
        {
            let mut inner = self.lock_inner();

            // Check if page is currently being loaded, and wait for it to finish loading.
            while inner.loading.contains(&page_id) {
                inner = self.load_done.wait(inner).expect("pool lock poisoned");
            }

            // Check if page is poisoned.
            inner.check_not_poisoned(page_id)?;

            // Cache hit.
            if let Some(&frame_id) = inner.page_table.get(&page_id) {
                inner.pin(frame_id);
                return Ok(frame_id);
            }

            // Cache miss: Claim the load.
            inner.loading.insert(page_id);
        }

        let _loading = LoadGuard { bpm: self, page_id };
        let result = self.load_page(page_id);

        result
    }

    fn load_page(&self, page_id: PageId) -> Result<FrameId> {
        // 1. Get a free or evicted frame, then read without the pool lock.
        let frame_id = self.acquire_frame()?;

        // 2. Read the page from the disk.
        let page = match self.disk_manager.read(page_id) {
            Ok(page) => page,
            Err(e) => {
                self.lock_inner().release_frame(frame_id);
                return Err(e.into());
            }
        };

        // 3. Install the page into the acquired frame.
        let mut inner = self.lock_inner();
        let mut guard =
            self.write_latch_or_quarantine(&mut inner, frame_id, "fetched frame latch")?;

        *guard = Some(page);
        inner.page_table.insert(page_id, frame_id);
        inner.frame_metadata[frame_id.0].page_id = Some(page_id);

        Ok(frame_id)
    }

    /// Pins `page_id` and takes its exclusive latch, waiting if necessary.
    ///
    /// Requesting a page this thread has already latched can deadlock.
    pub fn fetch_page_write(&self, page_id: PageId) -> Result<WritePageGuard<'_>> {
        let frame_id = self.fetch_frame(page_id)?;

        let latch = self.frames[frame_id.0].page.write().map_err(|_| {
            self.lock_inner().quarantine_frame(frame_id);
            DbError::LockPoisoned("frame write latch")
        })?;

        Ok(WritePageGuard {
            bpm: self,
            page_id,
            latch: Some(latch),
        })
    }

    /// Pins `page_id` and takes its shared latch, waiting if necessary.
    pub fn fetch_page_read(&self, page_id: PageId) -> Result<ReadPageGuard<'_>> {
        let frame_id = self.fetch_frame(page_id)?;

        let latch = self.frames[frame_id.0].page.read().map_err(|_| {
            self.lock_inner().quarantine_frame(frame_id);
            DbError::LockPoisoned("frame read latch")
        })?;

        Ok(ReadPageGuard {
            bpm: self,
            page_id,
            latch: Some(latch),
        })
    }

    /// Releases one pin. Page guards call this on drop, so do not call it for a
    /// page held through a guard.
    ///
    /// Returns `false` if the page was not pinned.
    pub fn unpin_page(&self, page_id: PageId, dirty: bool) -> Result<bool> {
        let mut inner = self.lock_inner();

        let &frame_id = inner
            .page_table
            .get(&page_id)
            .ok_or(DbError::PageNotFound(page_id))?;

        Ok(inner.unpin(frame_id, dirty))
    }

    /// Marks a cached page dirty. Write guards call this before releasing
    /// their latch.
    pub(crate) fn mark_dirty(&self, page_id: PageId) {
        let mut inner = self.lock_inner();

        if let Some(&id) = inner.page_table.get(&page_id) {
            inner.frame_metadata[id.0].dirty = true;
        }
    }

    /// Writes the page if it is dirty. Returns whether it wrote.
    ///
    /// When this returns `Ok`, earlier changes have been written to the file,
    /// though not yet synced. It waits for the frame latch, so do not call it
    /// while holding any guard on the same page.
    pub fn flush_page(&self, page_id: PageId) -> Result<bool> {
        // 1. Pin, so the frame cannot be reused while we wait.
        let frame_id = {
            let mut inner = self.lock_inner();
            inner.check_not_poisoned(page_id)?;

            let &id = inner
                .page_table
                .get(&page_id)
                .ok_or(DbError::PageNotFound(page_id))?;

            inner.pin(id);
            id
        };

        // 2. Latch without the pool lock. This waits for any write in progress.
        let Ok(mut guard) = self.frames[frame_id.0].page.write() else {
            self.lock_inner().quarantine_frame(frame_id);
            return Err(DbError::LockPoisoned("frame latch during flush"));
        };

        // 3. Only now is the dirty flag trustworthy.
        let was_dirty = std::mem::take(&mut self.lock_inner().frame_metadata[frame_id.0].dirty);

        // No `?` from here on: we must always reach the unpin.
        let result = if !was_dirty {
            Ok(false)
        } else {
            match guard.as_mut() {
                Some(page) => self.write_back(page).map(|_| true),
                None => Err(DbError::PageNotFound(page_id)),
            }
        };

        // 4. Restore the flag on failure, then release the latch and the pin.
        let mut inner = self.lock_inner();
        if result.is_err() {
            inner.frame_metadata[frame_id.0].dirty = true;
        }
        drop(guard);
        inner.unpin(frame_id, false);

        result
    }

    /// Tries to flush every cached page.
    ///
    /// # Errors
    ///
    /// Returns the first failure, after attempting the remaining pages. Also
    /// fails if any page is quarantined, since it could not be flushed.
    pub fn flush_all_pages(&self) -> Result<()> {
        let ids: Vec<PageId> = self.lock_inner().page_table.keys().copied().collect();
        let mut first_error = None;

        for id in ids {
            match self.flush_page(id) {
                // Evicted since we listed it, so it was already written.
                Ok(_) | Err(DbError::PageNotFound(_)) => {}
                Err(e) => {
                    first_error.get_or_insert(e);
                }
            }
        }

        // Written pages are durable only after a sync.
        self.disk_manager.sync()?;

        if let Some(e) = first_error {
            return Err(e);
        }
        if !self.lock_inner().poisoned_pages.is_empty() {
            return Err(DbError::LockPoisoned("quarantined pages were not flushed"));
        }
        Ok(())
    }
}

impl Drop for BufferPoolManager {
    fn drop(&mut self) {
        if let Err(e) = self.flush_all_pages() {
            eprintln!("buffer pool: flush on drop failed: {e}");
        }
    }
}

#[cfg(test)]
mod tests {
    use std::{env, fs::remove_file, sync::Barrier, thread, time::Duration};

    use crate::transaction_manager::TransactionManager;

    use super::*;

    const MARK: usize = 100;

    struct TestPool {
        bpm: BufferPoolManager,
        txn: u64,
        path: String,
    }

    impl TestPool {
        fn new(name: &str, frames: usize) -> Self {
            let path = env::temp_dir()
                .join(format!("toydb_fault_{name}.db"))
                .to_string_lossy()
                .into_owned();
            let _ = remove_file(&path);
            let _ = remove_file(format!("{path}.wal"));

            let log = Arc::new(LogManager::open(&format!("{path}.wal")).unwrap());
            let txns = Arc::new(TransactionManager::new(Arc::clone(&log)));
            let disk = DiskManager::open(&path, Arc::clone(&txns)).unwrap();
            let txn = txns.begin_transaction().unwrap();

            TestPool {
                bpm: BufferPoolManager::new(disk, log, frames),
                txn,
                path,
            }
        }

        fn new_page(&self, mark: u8) -> PageId {
            let mut page = self.bpm.fetch_new_page(self.txn).unwrap();
            page.data_mut()[MARK] = mark;
            page.id()
        }

        fn fail(&self, id: PageId, on: bool) {
            let mut fail = self.bpm.disk_manager.faults.fail.lock().unwrap();
            if on {
                fail.insert(id);
            } else {
                fail.remove(&id);
            }
        }
    }

    impl Drop for TestPool {
        fn drop(&mut self) {
            // Unlinking first is safe: the pool still holds the files open.
            let _ = remove_file(&self.path);
            let _ = remove_file(format!("{}.wal", self.path));
        }
    }

    #[test]
    fn failed_eviction_write_keeps_the_page_dirty() {
        let t = TestPool::new("eviction", 1);
        let first = t.new_page(7);

        t.fail(first, true);
        assert!(t.bpm.fetch_new_page(t.txn).is_err());

        // Once writes work, evicting it must still save it.
        t.fail(first, false);
        t.new_page(8);
        assert_eq!(t.bpm.fetch_page_read(first).unwrap().data()[MARK], 7);
    }

    #[test]
    fn one_failing_page_does_not_stop_the_others() {
        let t = TestPool::new("flush_all", 3);
        let ids = [t.new_page(1), t.new_page(2), t.new_page(3)];

        t.fail(ids[1], true);
        assert!(t.bpm.flush_all_pages().is_err());

        // `false` means already written.
        assert!(!t.bpm.flush_page(ids[0]).unwrap());
        assert!(!t.bpm.flush_page(ids[2]).unwrap());
        t.fail(ids[1], false);
        assert!(t.bpm.flush_page(ids[1]).unwrap());
    }

    #[test]
    fn second_flush_waits_for_the_first() {
        let t = TestPool::new("two_flushes", 1);
        let id = t.new_page(1);
        let barrier = Arc::new(Barrier::new(2));
        *t.bpm.disk_manager.faults.pause.lock().unwrap() = Some((id, Arc::clone(&barrier)));

        thread::scope(|s| {
            let first = s.spawn(|| t.bpm.flush_page(id));
            barrier.wait(); // The first flush is now mid-write.

            let second = s.spawn(|| t.bpm.flush_page(id));
            thread::sleep(Duration::from_millis(200));
            let returned_early = second.is_finished();
            barrier.wait(); // Release before asserting, so a failure cannot hang.

            assert!(!returned_early);
            assert!(first.join().unwrap().unwrap());
            assert!(!second.join().unwrap().unwrap());
        });
    }
}
