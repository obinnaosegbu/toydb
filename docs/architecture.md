# ToyDB architecture

ToyDB is a small embedded key-value store: a B+ tree over a buffer pool, with a write-ahead log.

## Layers

```text
Database                  open, insert, get, remove
  └─ BPlusTree            ordered index
      └─ NodeStorage      node <-> page, logs changes
          └─ BufferPool   caching, pinning, latching, eviction
              └─ DiskManager        database file (O_DIRECT)

TransactionManager ── LogManager    log file (buffered + sync)
```

`Database`, `NodeStorage` and `DiskManager` log through `TransactionManager`. The buffer pool calls `LogManager` to flush before writing a page.

## Files on disk

- `name`: 4096-byte pages. Page 0 is the header; tree nodes start at page 1.
- `name.wal`: a header followed by log records.

## How a write works

1. `Database` begins a transaction.
2. The tree descends to the target leaf, then changes it, splitting or merging if needed.
3. For each changed page, the before and after images are logged, then the cached page is updated.
4. If the root moved, the header page is updated the same way.
5. `Commit` is logged and the log is synced.

Data pages reach the database file later, on eviction or flush.

## How a read works

The tree descends from the root, pinning and read-latching one page at a time, and decodes each node into memory.

## Rules the layers rely on

- The log is synced up to a page’s LSN before that page is written.
- A pinned frame is never evicted.
- No thread waits for a frame latch while holding the pool lock.
- Page 0 is never a tree node, so ID 0 can mean “none”.

## What is guaranteed today

After a clean shutdown, where the buffer pool flushed successfully, committed data is there on reopen.

## Not guaranteed

- **Crash safety:** there is no recovery, so a crash can lose committed data or leave the tree inconsistent.
- **Rollback:** a failed operation is not undone.
- **Isolation:** there is none. `Database` takes `&mut self`, so it runs one operation at a time.

## Known gaps

- Freed pages are never reused, including pages dropped by a node merge or root collaspe, and those allocated by a failed operation.
- Corruption in the middle of the log discards everything after it.

## Planned next

Unit tests, then redo and undo recovery.

<!-- ## More detail

- [B+ tree](btree.md)
- [Buffer pool](buffer_pool.md)
- [Disk manager](disk_manager.md)
- [Write-ahead log](wal.md)
- [Database](database.md) -->
