use std::{
    fs::{File, OpenOptions},
    io::{self, Read, Seek, SeekFrom, Write},
    sync::{Mutex, MutexGuard},
};

use crate::{
    errors::{DbError, Result},
    wal::log_record::{INVALID_LSN, LogBody, LogRecord, Lsn, TxnId},
};

// WAL file layout: [ header | record | record | ... ]
// header = magic (8 bytes) + format version (1 byte)
const WAL_MAGIC_LEN: usize = 8;
const WAL_MAGIC: &[u8; WAL_MAGIC_LEN] = b"TOYWAL\x00\xFF";
const WAL_VERSION: u8 = 1;
const WAL_HEADER_LEN: usize = WAL_MAGIC_LEN + 1;

struct State {
    file: File,
    /// Encoded records not yet written.
    buffer: Vec<u8>,
    next_lsn: Lsn,
    flushed_lsn: Lsn,
    /// Set after a failed flush. What reached disk is then unknown.
    failed: bool,
}

/// Appends records to the write-ahead log and makes them durable.
pub struct LogManager {
    state: Mutex<State>,
    first_txn_id: TxnId,
}

/// Reads records from the file's current position until the first record that
/// does not decode. Returns the records and how many bytes they occupy.
///
/// Corruption in the middle of the log is treated like a torn tail.
pub fn read_log(mut file: &File) -> Result<(Vec<LogRecord>, usize)> {
    let mut bytes = Vec::new();
    file.read_to_end(&mut bytes)?;

    let mut records = Vec::new();
    let mut pos = 0;

    while pos < bytes.len() {
        match LogRecord::decode(&bytes[pos..]) {
            Ok((rec, used)) => {
                records.push(rec);
                pos += used;
            }
            // A bad or truncated record marks the end of the valid log
            // (typically a torn write from a crash).
            Err(_) => break,
        }
    }
    Ok((records, pos))
}

fn wal_header() -> [u8; WAL_HEADER_LEN] {
    let mut header = [0u8; WAL_HEADER_LEN];
    header[..WAL_MAGIC_LEN].copy_from_slice(WAL_MAGIC);
    header[WAL_MAGIC_LEN] = WAL_VERSION;
    header
}

/// Makes sure the file starts with a valid WAL header.
/// - empty file (new WAL), or a header cut short by a crash: write it
/// - wrong magic or version: refuse, and leave the file untouched
fn ensure_header(file: &mut File) -> Result<()> {
    // 1. Build the expected header.
    let expected = wal_header();
    let len = file.metadata()?.len();

    // 2. Repair a missing or short header.
    if len < WAL_HEADER_LEN as u64 {
        let mut partial = Vec::new();
        file.read_to_end(&mut partial)?;

        // Only overwrite a short file if it is the start of our own header.
        if !expected.starts_with(&partial) {
            return Err(DbError::InvalidMagic("write-ahead log"));
        }

        file.seek(SeekFrom::Start(0))?;
        file.write_all(&expected)?;
        file.sync_all()?;
        return Ok(());
    }

    // 3. Validate an existing one.
    let mut found = [0u8; WAL_HEADER_LEN];
    file.read_exact(&mut found)?;

    if found[..WAL_MAGIC_LEN] != expected[..WAL_MAGIC_LEN] {
        return Err(DbError::InvalidMagic("write-ahead log"));
    }

    let version = found[WAL_MAGIC_LEN];
    if version != WAL_VERSION {
        return Err(DbError::UnsupportedWalVersion(version));
    }

    Ok(())
}

impl LogManager {
    /// Opens or creates the log, discarding anything after the last valid
    /// record.
    ///
    /// # Errors
    ///
    /// Fails on I/O errors or a foreign or unsupported header.
    pub fn open(path: &str) -> Result<Self> {
        // 1. Open and check the header.
        let mut file = OpenOptions::new()
            .read(true)
            .write(true)
            .create(true)
            .open(path)?;

        ensure_header(&mut file)?;
        file.seek(SeekFrom::Start(WAL_HEADER_LEN as u64))?;

        // 2. Read the valid records.
        let (records, used) = read_log(&file)?;

        // 3. Cut off anything after them.
        // Cut off anything after the last good record (a write torn by a crash).
        let valid_len = (WAL_HEADER_LEN + used) as u64;
        file.set_len(valid_len)?;
        file.sync_all()?;
        file.seek(SeekFrom::Start(valid_len))?;

        // 4. Restore the counters.
        let last_lsn = records.last().map_or(INVALID_LSN, |r| r.lsn);
        let first_txn_id = records.iter().map(|r| r.txn_id + 1).max().unwrap_or(0);

        Ok(Self {
            state: Mutex::new(State {
                file,
                buffer: Vec::new(),
                next_lsn: last_lsn + 1,
                flushed_lsn: last_lsn,
                failed: false,
            }),
            first_txn_id,
        })
    }

    /// The first transaction ID not already present in the log.
    pub fn first_txn_id(&self) -> TxnId {
        self.first_txn_id
    }

    fn lock(&self) -> MutexGuard<'_, State> {
        self.state.lock().expect("WAL state lock poisoned")
    }

    fn check_usable(s: &State) -> Result<()> {
        if s.failed {
            return Err(io::Error::other("WAL flush failed earlier; reopen the database").into());
        }
        Ok(())
    }

    /// Buffers a record and returns its LSN. It is not durable until flushed.
    pub fn append(&self, txn_id: TxnId, prev_lsn: Lsn, body: LogBody) -> Result<Lsn> {
        // 1. Lock and check the log is usable.
        let mut s = self.lock();
        Self::check_usable(&s)?;

        // 2. Assign an LSN.
        let lsn = s.next_lsn;
        let rec = LogRecord {
            lsn,
            prev_lsn,
            txn_id,
            body,
        };
        // 3. Buffer the record.
        s.buffer.extend_from_slice(&rec.encode());
        s.next_lsn += 1;
        Ok(lsn)
    }

    /// Returns once every record up to `lsn` is durable.
    ///
    /// # Errors
    ///
    /// `LsnNotInBuffer` if `lsn` was never appended, or an I/O error. After an
    /// I/O error the log refuses further work.
    pub fn flush_up_to(&self, lsn: Lsn) -> Result<()> {
        // 1. Already durable: return.
        let mut s = self.lock();
        if lsn <= s.flushed_lsn {
            return Ok(());
        }
        // 2. Reject a failed log or unknown LSN.
        Self::check_usable(&s)?;

        if lsn >= s.next_lsn {
            return Err(DbError::LsnNotInBuffer(lsn));
        }

        // 3. Flush.
        Self::flush_locked(&mut s)
    }

    /// Appends the buffered records to the file, then syncs.
    fn flush_locked(s: &mut State) -> Result<()> {
        // 1. Write, then sync.
        let written = s
            .file
            .write_all(&s.buffer)
            .and_then(|()| s.file.sync_data());

        // 2. On failure, stop trusting the log.
        if let Err(e) = written {
            s.failed = true;
            return Err(e.into());
        }

        // 3. On success, record progress.
        s.buffer.clear();
        s.flushed_lsn = s.next_lsn - 1;

        Ok(())
    }
}
