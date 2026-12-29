//! The error type shared by every layer.

use std::fmt;

use crate::page::PageId;
use crate::wal::log_record::Lsn;

/// Anything that can go wrong inside ToyDB.
#[derive(Debug)]
pub enum DbError {
    // Disk
    Io(std::io::Error),
    PageOutOfBounds {
        page_id: PageId,
        page_count: u64,
    },
    FileNotPageAligned {
        len: u64,
    },

    // Integrity. The variant (or its string) says where the bad data came from.
    PageChecksumMismatch(PageId),
    LogChecksumMismatch,
    /// The input ends before a whole record.
    Incomplete,
    /// The file does not start with the expected magic number.
    /// The string says which file ("database file", "write-ahead log").
    InvalidMagic(&'static str),
    UnsupportedWalVersion(u8),
    /// A WAL record failed a layout rule. The string says which rule.
    InvalidLogRecord(&'static str),

    // Buffer pool
    /// A lock was poisoned. The string says which one.
    LockPoisoned(&'static str),
    /// Every frame is pinned.
    NoAvailableFrame,
    /// The page is not in the buffer pool.
    PageNotFound(PageId),

    // WAL and transactions
    LsnNotInBuffer(Lsn),
    TransactionNotFound,

    // B-tree nodes
    DuplicateKey(Vec<u8>),
    InvalidKey,
    EntryTooLarge,
    UnsupportedOperation,

    // Node <-> page conversion
    InvalidNodeType,
    /// The page bytes (or the node being written) break a layout rule.
    /// The string says which rule.
    InvalidPageData(&'static str),
    PageOverflow,
}

/// Shorthand for results that fail with [`DbError`].
pub type Result<T> = std::result::Result<T, DbError>;

impl fmt::Display for DbError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            DbError::Io(e) => write!(f, "I/O error: {e}"),
            DbError::PageOutOfBounds {
                page_id,
                page_count,
            } => write!(
                f,
                "page {page_id:?} out of bounds (page count {page_count})"
            ),
            DbError::FileNotPageAligned { len } => {
                write!(f, "database file size {len} is not page-aligned")
            }

            DbError::PageChecksumMismatch(id) => write!(f, "checksum mismatch on page {id:?}"),
            DbError::LogChecksumMismatch => write!(f, "checksum mismatch in WAL record"),
            DbError::Incomplete => write!(f, "incomplete data"),
            DbError::InvalidMagic(what) => {
                write!(f, "bad magic number: not a valid {what}")
            }
            DbError::UnsupportedWalVersion(v) => {
                write!(f, "unsupported write-ahead log version {v}")
            }
            DbError::InvalidLogRecord(ctx) => write!(f, "invalid log record: {ctx}"),

            DbError::LockPoisoned(ctx) => write!(f, "lock poisoned: {ctx}"),
            DbError::NoAvailableFrame => write!(f, "no available frame in buffer pool"),
            DbError::PageNotFound(id) => write!(f, "page {id:?} not found"),

            DbError::LsnNotInBuffer(lsn) => write!(f, "LSN {lsn} is not in the log buffer"),
            DbError::TransactionNotFound => write!(f, "transaction not found"),

            DbError::DuplicateKey(k) => write!(f, "duplicate key {:?}", String::from_utf8_lossy(k)),
            DbError::InvalidKey => write!(f, "invalid key"),
            DbError::EntryTooLarge => write!(f, "entry too large for a page"),
            DbError::UnsupportedOperation => write!(f, "unsupported operation"),

            DbError::InvalidNodeType => write!(f, "invalid node type byte"),
            DbError::InvalidPageData(ctx) => write!(f, "invalid page data: {ctx}"),
            DbError::PageOverflow => write!(f, "node does not fit in a page"),
        }
    }
}

/// Lets `DbError` work with `?` into `Box<dyn Error>` and error-handling crates.
impl std::error::Error for DbError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            DbError::Io(e) => Some(e),
            _ => None,
        }
    }
}

/// `Io` errors compare by kind only. Variants without an arm below are equal
/// when they are the same variant.
impl PartialEq for DbError {
    fn eq(&self, other: &Self) -> bool {
        match (self, other) {
            (Self::Io(l0), Self::Io(r0)) => l0.kind() == r0.kind(),
            (
                Self::PageOutOfBounds {
                    page_id: l_page_id,
                    page_count: l_page_count,
                },
                Self::PageOutOfBounds {
                    page_id: r_page_id,
                    page_count: r_page_count,
                },
            ) => l_page_id == r_page_id && l_page_count == r_page_count,
            (Self::FileNotPageAligned { len: l_len }, Self::FileNotPageAligned { len: r_len }) => {
                l_len == r_len
            }
            (Self::PageChecksumMismatch(l0), Self::PageChecksumMismatch(r0)) => l0 == r0,
            (Self::InvalidMagic(l0), Self::InvalidMagic(r0)) => l0 == r0,
            (Self::UnsupportedWalVersion(l0), Self::UnsupportedWalVersion(r0)) => l0 == r0,
            (Self::InvalidLogRecord(l0), Self::InvalidLogRecord(r0)) => l0 == r0,
            (Self::LockPoisoned(l0), Self::LockPoisoned(r0)) => l0 == r0,
            (Self::PageNotFound(l0), Self::PageNotFound(r0)) => l0 == r0,
            (Self::LsnNotInBuffer(l0), Self::LsnNotInBuffer(r0)) => l0 == r0,
            (Self::DuplicateKey(l0), Self::DuplicateKey(r0)) => l0 == r0,
            (Self::InvalidPageData(l0), Self::InvalidPageData(r0)) => l0 == r0,
            _ => core::mem::discriminant(self) == core::mem::discriminant(other),
        }
    }
}

impl From<std::io::Error> for DbError {
    fn from(e: std::io::Error) -> Self {
        DbError::Io(e)
    }
}
