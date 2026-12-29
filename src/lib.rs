#![doc = include_str!("../docs/architecture.md")]

/// The ordered key-value index.
pub mod btree;
/// Page caching.
pub mod buffer_pool;
/// The public key-value API and the database header.
pub mod database;
/// Page storage in the database file.
pub mod disk_manager;
/// The crate's error type.
pub mod errors;
/// The in-memory image of a disk page.
pub mod page;
/// Transaction tracking and commit.
pub mod transaction_manager;
/// The write-ahead log.
pub mod wal;

pub use database::Database;
