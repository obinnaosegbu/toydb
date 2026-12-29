# Buffer pool

Caches disk pages in a fixed number of frames. Callers reach pages through guards.

## Parts

- `BufferPoolManager`: page table, free list, pin counts and dirty flags.
- `ReadPageGuard` / `WritePageGuard`: one pin and one latch, released on drop.
- `LruReplacer`: chooses which unpinned frame to evict.

## Rules

- A pinned frame is never evicted.
- The pool lock protects metadata. Each frame latch protects its page.
- Never wait for a frame latch while holding the pool lock.
- The log is flushed up to a page's LSN before the page is written.
- A failed write leaves the page dirty.
- The dirty flag is read for a flush, and restored after a failed write, only under the frame latch.
- Only one thread loads a given page at a time. Others wait for it, and the loading marker is cleared even if the loads fails or panics.

## Limitations

- Callers that latch several pages must agree on an order, or they can deadlock.
- A panic while writing retires the frame and blocks its page until restart. Recovery must rebuild it from the log. Each retired frame shrinks the pool.
- A large scan can push frequently used pages out of an LRU cache.
