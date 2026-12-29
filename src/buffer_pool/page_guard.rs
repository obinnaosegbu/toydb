//! RAII guards: each holds one pin and one frame latch, and releases both on
//! drop.

use std::{
    ops::{Deref, DerefMut},
    sync::{RwLockReadGuard, RwLockWriteGuard},
};

use crate::{
    buffer_pool::manager::BufferPoolManager,
    page::{Page, PageId},
};

/// Shared access to a pinned page.
pub struct ReadPageGuard<'a> {
    pub bpm: &'a BufferPoolManager,
    pub page_id: PageId,
    pub latch: Option<RwLockReadGuard<'a, Option<Page>>>,
}

impl Deref for ReadPageGuard<'_> {
    type Target = Page;

    fn deref(&self) -> &Self::Target {
        // The latch is present until drop, and a guarded frame holds a page.
        self.latch.as_ref().unwrap().as_ref().unwrap()
    }
}

impl Drop for ReadPageGuard<'_> {
    fn drop(&mut self) {
        if let Some(latch) = self.latch.take() {
            // Unlatch first: an unpinned frame must have a free latch.
            drop(latch);
            let _ = self.bpm.unpin_page(self.page_id, false);
        }
    }
}

/// Exclusive access to a pinned page. Dropping it marks the page dirty, even if
/// nothing changed.
pub struct WritePageGuard<'a> {
    pub bpm: &'a BufferPoolManager,
    pub page_id: PageId,
    pub latch: Option<RwLockWriteGuard<'a, Option<Page>>>,
}

impl Deref for WritePageGuard<'_> {
    type Target = Page;

    fn deref(&self) -> &Self::Target {
        self.latch.as_ref().unwrap().as_ref().unwrap()
    }
}

impl DerefMut for WritePageGuard<'_> {
    fn deref_mut(&mut self) -> &mut Self::Target {
        self.latch.as_mut().unwrap().as_mut().unwrap()
    }
}

impl Drop for WritePageGuard<'_> {
    fn drop(&mut self) {
        if let Some(latch) = self.latch.take() {
            // Mark dirty while still latched, so a flush waiting for this
            // latch sees the change.
            self.bpm.mark_dirty(self.page_id);
            // If we are unwinding from a panic, this poisons the latch.
            drop(latch);
            let _ = self.bpm.unpin_page(self.page_id, true);
        }
    }
}
