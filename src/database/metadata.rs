//! The database header stored in page 0.
//!
//! ```text
//! 0..16   page header
//! 16..24  root page ID (0 = none)
//! 24..31  magic number
//! 31      format version
//! 32..40  page count (not used yet)
//! 40..48  checkpoint LSN (not used yet)
//! ```

use crate::page::{PAGE_HEADER_SIZE, PAGE_SIZE, PageId};

/// Decoded header fields.
pub struct DatabaseMetadata {
    pub root_page_id: Option<PageId>,
    pub magic_number: Vec<u8>,
    pub version: u8,
    pub checkpoint_lsn: u64,
}

impl DatabaseMetadata {
    /// Encodes a page image with a zeroed page header.
    ///
    /// # Panics
    ///
    /// Panics if the magic number is not 7 bytes.
    pub fn serialize(&self) -> [u8; PAGE_SIZE] {
        let mut buffer = [0u8; PAGE_SIZE];

        if let Some(root) = self.root_page_id {
            buffer[PAGE_HEADER_SIZE..24].copy_from_slice(&root.0.to_le_bytes());
        }

        buffer[24..31].copy_from_slice(&self.magic_number);
        buffer[31] = self.version;
        buffer[32..40].copy_from_slice(&self.checkpoint_lsn.to_le_bytes());

        buffer
    }

    /// Decodes the fields without validating them.
    pub fn deserialize(bytes: &[u8; PAGE_SIZE]) -> Self {
        let root = u64::from_le_bytes(bytes[PAGE_HEADER_SIZE..24].try_into().unwrap());

        Self {
            root_page_id: (root != 0).then_some(PageId(root)),
            magic_number: bytes[24..31].to_vec(),
            version: bytes[31],
            checkpoint_lsn: u64::from_le_bytes(bytes[32..40].try_into().unwrap()),
        }
    }
}
