//! Binary format of write-ahead log records.
//!
//! ```text
//! total_len u32 | lsn u64 | prev_lsn u64 | txn_id u64 | tag u8 | body | crc32 u32
//! Update body:  page_id u64 | image_len u32 | before | after
//! NewPage body: page_id u64
//! ```
//!
//! Integers are little-endian. `total_len` covers the whole record and the CRC
//! covers everything before it.

use crate::{
    errors::{DbError, Result},
    page::PageId,
};

/// Log sequence number. Increases by one per record.
pub type Lsn = u64;
/// Transaction identifier.
pub type TxnId = u64;

/// "No record", for example the `prev_lsn` of a `Begin`.
pub const INVALID_LSN: Lsn = 0;

/// What a record describes.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum LogBody {
    Begin,
    Commit,
    Abort,
    /// Full page images from before and after a change.
    Update {
        page_id: PageId,
        before: Vec<u8>,
        after: Vec<u8>,
    },
    /// A page was allocated.
    NewPage {
        page_id: PageId,
    },
}

/// One log entry.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LogRecord {
    pub lsn: Lsn,
    /// The same transaction's previous record, for walking backwards.
    pub prev_lsn: Lsn,
    pub txn_id: TxnId,
    pub body: LogBody,
}

const HEADER_LEN: usize = 4 + 8 + 8 + 8 + 1;
const CRC_LEN: usize = 4;
const MIN_RECORD_LEN: usize = HEADER_LEN + CRC_LEN;

// On-disk values: do not renumber.
const TAG_BEGIN: u8 = 1;
const TAG_COMMIT: u8 = 2;
const TAG_ABORT: u8 = 3;
const TAG_UPDATE: u8 = 4;
const TAG_NEWPAGE: u8 = 5;

impl LogRecord {
    /// Serializes the record.
    ///
    /// # Panics
    ///
    /// Panics if an update's before and after images differ in length.
    pub fn encode(&self) -> Vec<u8> {
        // 1. Size the buffer.
        let body_len = match &self.body {
            LogBody::Begin | LogBody::Commit | LogBody::Abort => 0,
            LogBody::Update { before, after, .. } => 8 + 4 + before.len() + after.len(),
            LogBody::NewPage { .. } => 8,
        };
        // 2. Write the header.
        let mut buf = Vec::with_capacity(MIN_RECORD_LEN + body_len);
        buf.extend_from_slice(&0u32.to_le_bytes()); // Length, filled in below.
        buf.extend_from_slice(&self.lsn.to_le_bytes());
        buf.extend_from_slice(&self.prev_lsn.to_le_bytes());
        buf.extend_from_slice(&self.txn_id.to_le_bytes());

        // 3. Write the tag and body.
        match &self.body {
            LogBody::Begin => buf.push(TAG_BEGIN),
            LogBody::Commit => buf.push(TAG_COMMIT),
            LogBody::Abort => buf.push(TAG_ABORT),
            LogBody::Update {
                page_id,
                before,
                after,
            } => {
                assert_eq!(before.len(), after.len());
                buf.push(TAG_UPDATE);
                buf.extend_from_slice(&page_id.0.to_le_bytes());
                buf.extend_from_slice(&(before.len() as u32).to_le_bytes());
                buf.extend_from_slice(before);
                buf.extend_from_slice(after);
            }
            LogBody::NewPage { page_id } => {
                buf.push(TAG_NEWPAGE);
                buf.extend_from_slice(&page_id.0.to_le_bytes());
            }
        }

        // 4. Fill in the length and CRC.
        let total = (buf.len() + CRC_LEN) as u32;

        buf[0..4].copy_from_slice(&total.to_le_bytes());
        let crc = crc32fast::hash(&buf);
        buf.extend_from_slice(&crc.to_le_bytes());
        buf
    }

    /// Decodes the record at the start of `buf`, returning it and its length.
    ///
    /// # Errors
    ///
    /// `Incomplete` if `buf` ends early, `LogChecksumMismatch`, or
    /// `InvalidLogRecord`.
    pub fn decode(buf: &[u8]) -> Result<(LogRecord, usize)> {
        // 1. Check the length.
        if buf.len() < 4 {
            return Err(DbError::Incomplete);
        }

        let total = u32::from_le_bytes(buf[0..4].try_into().unwrap()) as usize;
        if total < MIN_RECORD_LEN {
            return Err(DbError::InvalidLogRecord(
                "length smaller than a minimal record",
            ));
        }
        if buf.len() < total {
            return Err(DbError::Incomplete);
        }

        // 2. Verify the checksum.
        // Verify the checksum before trusting any field.
        let rec = &buf[..total];
        let (payload, crc_bytes) = rec.split_at(total - CRC_LEN);
        let stored = u32::from_le_bytes(crc_bytes.try_into().unwrap());
        if crc32fast::hash(payload) != stored {
            return Err(DbError::LogChecksumMismatch);
        }

        // 3. Read the header.
        let lsn = u64::from_le_bytes(rec[4..12].try_into().unwrap());
        let prev_lsn = u64::from_le_bytes(rec[12..20].try_into().unwrap());
        let txn_id = u64::from_le_bytes(rec[20..28].try_into().unwrap());
        let tag = rec[HEADER_LEN - 1];
        let body_bytes = &rec[HEADER_LEN..total - CRC_LEN];

        // 4. Decode the body.
        let body = match tag {
            TAG_BEGIN | TAG_ABORT | TAG_COMMIT => {
                if !body_bytes.is_empty() {
                    return Err(DbError::InvalidLogRecord("record has an unexpected body"));
                }

                match tag {
                    TAG_BEGIN => LogBody::Begin,
                    TAG_ABORT => LogBody::Abort,
                    _ => LogBody::Commit,
                }
            }

            TAG_UPDATE => {
                if body_bytes.len() < 12 {
                    return Err(DbError::InvalidLogRecord("update body too short"));
                }

                let before_len = u32::from_le_bytes(body_bytes[8..12].try_into().unwrap()) as usize;

                let data = &body_bytes[12..];

                if data.len() != before_len * 2 {
                    return Err(DbError::InvalidLogRecord(
                        "update before/after sizes disagree",
                    ));
                }

                LogBody::Update {
                    page_id: PageId(u64::from_le_bytes(body_bytes[0..8].try_into().unwrap())),
                    before: data[..before_len].to_vec(),
                    after: data[before_len..].to_vec(),
                }
            }

            TAG_NEWPAGE => {
                // Without this check, a short body would panic on the slice below.
                if body_bytes.len() != 8 {
                    return Err(DbError::InvalidLogRecord("new-page body has wrong size"));
                }

                LogBody::NewPage {
                    page_id: PageId(u64::from_le_bytes(body_bytes[0..8].try_into().unwrap())),
                }
            }

            _ => return Err(DbError::InvalidLogRecord("unknown record tag")),
        };

        Ok((
            LogRecord {
                lsn,
                prev_lsn,
                txn_id,
                body,
            },
            total,
        ))
    }
}
