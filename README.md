# ToyDB

A small embedded key-value database written in Rust, built from the storage layer up to learn how database engines work.

> **Status:** a learning project. There is no crash recovery yet, so don’t store data you care about.

## Features

- **B+ tree** index with variable-length keys and values, including node splits, merges and redistribution
- **Buffer pool** with LRU eviction, pinning, page latches and RAII page guards
- **Write-ahead log** with checksummed records, synced on commit
- **Page storage** using 4 KB pages, CRC32 checksums and `O_DIRECT`

## Requirements

- Linux, on a filesystem that supports `O_DIRECT`
- A recent stable Rust toolchain

## Quick start

```bash
cargo run     # demo program
cargo test    # unit and integration tests
cargo doc --no-deps --open
```

## Usage

```rust
use toydb::{Database, errors::Result};

fn main() -> Result<()> {
    let mut db = Database::open("example.db")?;

    db.insert("language", "Rust")?;
    println!("{:?}", db.get("language")?); // Some("Rust")
    db.remove("language")?;

    Ok(())
}
```

`insert` returns an error if the key already exists. Keys are 1 to 255 bytes, and each entry must fit in one page.

## Architecture

```text
Database
  └─ BPlusTree
      └─ NodeStorage
          └─ BufferPool
              └─ DiskManager        database file

TransactionManager ── LogManager    log file
```

- [Architecture overview](docs/architecture.md)
- [B+ tree](docs/btree.md)
- [Buffer pool](docs/buffer_pool.md)
- [Disk manager](docs/disk_manager.md)
- [Write-ahead log](docs/wal.md)
- [Database](docs/database.md)

## Limitations

- No crash recovery: a crash can lose committed data or leave the tree inconsistent
- No rollback: a failed operation is not undone
- No concurrent transactions
- Unused pages are never reclaimed
- No lock on the database file, so only one process should open it

## Roadmap

- [ ] Redo recovery
- [ ] Undo and abort
- [ ] Checkpoints
- [ ] Concurrent readers
- [ ] Network layer
