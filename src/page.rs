//! The in-memory image of one disk page.
//!
//! ```text
//! 0..4   checksum (CRC32 of bytes 4..4096)
//! 4..8   reserved
//! 8..16  LSN, little-endian
//! 16..   payload
//! ```

/// Size of every page in bytes.
pub const PAGE_SIZE: usize = 4096;

/// Bytes reserved for the page header.
pub const PAGE_HEADER_SIZE: usize = 16;

/// Position of a page in the database file.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct PageId(pub u64);

/// Page-aligned bytes, as direct I/O would require.
#[repr(align(4096))]
struct PageBuf([u8; PAGE_SIZE]);

/// A page ID and its bytes.
pub struct Page {
    id: PageId,
    data: Box<PageBuf>,
}

impl Page {
    /// Creates a zeroed page.
    pub fn new(id: PageId) -> Self {
        Self {
            id,
            data: Box::new(PageBuf([0u8; PAGE_SIZE])),
        }
    }

    pub fn id(&self) -> PageId {
        self.id
    }

    pub fn data(&self) -> &[u8; PAGE_SIZE] {
        &self.data.0
    }

    pub fn data_mut(&mut self) -> &mut [u8; PAGE_SIZE] {
        &mut self.data.0
    }

    /// LSN of the last logged change to this page.
    pub fn lsn(&self) -> u64 {
        u64::from_le_bytes(self.data.0[8..16].try_into().unwrap())
    }

    pub fn set_lsn(&mut self, lsn: u64) {
        let bytes = lsn.to_le_bytes();
        self.data.0[8..16].copy_from_slice(&bytes);
    }

    fn compute_checksum(&self) -> u32 {
        crc32fast::hash(&self.data.0[4..])
    }

    /// Stores the checksum. Call after the last change, before writing.
    pub fn stamp_checksum(&mut self) {
        let sum = self.compute_checksum();
        self.data.0[0..4].copy_from_slice(&sum.to_le_bytes());
    }

    /// Whether the stored checksum matches the contents.
    pub fn verify_checksum(&self) -> bool {
        let stored = u32::from_le_bytes(self.data.0[..4].try_into().unwrap());
        stored == self.compute_checksum()
    }
}
