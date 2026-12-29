use std::{
    env,
    fs::{self, File, OpenOptions, remove_file},
    io::{Seek, SeekFrom},
    sync::Arc,
};

use toydb::{
    errors::DbError,
    page::PageId,
    transaction_manager::TransactionManager,
    wal::{
        log_manager::{LogManager, read_log},
        log_record::{INVALID_LSN, LogBody, LogRecord},
    },
};

/// Magic number (8 bytes) plus version (1 byte).
const WAL_HEADER_LEN: u64 = 9;

/// A log path that starts empty and is removed when the test ends.
struct TestWal(String);

impl TestWal {
    /// `name` must be unique per test, since tests run in parallel.
    fn new(name: &str) -> Self {
        let wal = TestWal(env::temp_dir().join(name).to_string_lossy().into_owned());
        let _ = remove_file(&wal.0);
        wal
    }

    fn open(&self) -> LogManager {
        LogManager::open(&self.0).unwrap()
    }

    /// Reads the records straight from the file.
    fn records(&self) -> Vec<LogRecord> {
        let mut file = File::open(&self.0).unwrap();
        file.seek(SeekFrom::Start(WAL_HEADER_LEN)).unwrap();
        read_log(&file).unwrap().0
    }
}

impl Drop for TestWal {
    fn drop(&mut self) {
        let _ = remove_file(&self.0);
    }
}

#[test]
fn commits_are_read_back_after_reopen() {
    let wal = TestWal::new("toydb_wal_commits.wal");

    // 1. Commit three empty transactions.
    {
        let txns = TransactionManager::new(Arc::new(wal.open()));
        for _ in 0..3 {
            let id = txns.begin_transaction().unwrap();
            txns.commit_transaction(id).unwrap();
        }
    }

    // 2. Reopening must not discard anything.
    drop(wal.open());

    // 3. Three Begin/Commit pairs, with consecutive LSNs.
    let records = wal.records();
    assert_eq!(records.len(), 6);
    for (i, record) in records.iter().enumerate() {
        assert_eq!(record.lsn, i as u64 + 1);
    }
    for pair in records.chunks(2) {
        assert_eq!(pair[0].body, LogBody::Begin);
        assert_eq!(pair[1].body, LogBody::Commit);
        assert_eq!(pair[1].prev_lsn, pair[0].lsn);
    }
}

#[test]
fn large_records_survive_reopen() {
    let wal = TestWal::new("toydb_wal_large.wal");
    let body = LogBody::Update {
        page_id: PageId(1),
        before: vec![1; 100_000],
        after: vec![2; 100_000],
    };

    {
        let log = wal.open();
        let lsn = log.append(0, INVALID_LSN, body.clone()).unwrap();
        log.flush_up_to(lsn).unwrap();
    }
    drop(wal.open());

    let records = wal.records();
    assert_eq!(records.len(), 1);
    assert!(records[0].body == body, "page images changed");
}

#[test]
fn torn_record_is_discarded_and_appends_still_work() {
    let wal = TestWal::new("toydb_wal_torn.wal");

    // 1. Write two records.
    {
        let log = wal.open();
        log.append(0, INVALID_LSN, LogBody::Begin).unwrap();
        let lsn = log.append(0, 1, LogBody::Commit).unwrap();
        log.flush_up_to(lsn).unwrap();
    }

    // 2. Cut the last one short, as a crash during a write would.
    let file = OpenOptions::new().write(true).open(&wal.0).unwrap();
    let len = file.metadata().unwrap().len();
    file.set_len(len - 5).unwrap();
    drop(file);

    // 3. Reopen and append again.
    {
        let log = wal.open();
        let lsn = log.append(0, 1, LogBody::Abort).unwrap();
        assert_eq!(lsn, 2);
        log.flush_up_to(lsn).unwrap();
    }

    // 4. The torn Commit is gone and the new record is readable.
    let bodies: Vec<LogBody> = wal.records().into_iter().map(|r| r.body).collect();
    assert_eq!(bodies, vec![LogBody::Begin, LogBody::Abort]);
}

#[test]
fn transaction_ids_do_not_repeat_after_reopen() {
    let wal = TestWal::new("toydb_wal_txn_ids.wal");

    let first = {
        let txns = TransactionManager::new(Arc::new(wal.open()));
        let id = txns.begin_transaction().unwrap();
        txns.commit_transaction(id).unwrap();
        id
    };

    let txns = TransactionManager::new(Arc::new(wal.open()));
    let second = txns.begin_transaction().unwrap();

    assert!(second > first);
}

#[test]
fn cut_short_header_is_repaired() {
    let wal = TestWal::new("toydb_wal_header.wal");

    // Only the start of the magic number reached disk.
    fs::write(&wal.0, b"TOYW").unwrap();

    {
        let log = wal.open();
        let lsn = log.append(0, INVALID_LSN, LogBody::Begin).unwrap();
        log.flush_up_to(lsn).unwrap();
    }

    assert_eq!(wal.records().len(), 1);
}

#[test]
fn foreign_file_is_rejected_and_left_alone() {
    let wal = TestWal::new("toydb_wal_foreign.wal");
    fs::write(&wal.0, b"hello").unwrap();

    assert!(matches!(
        LogManager::open(&wal.0),
        Err(DbError::InvalidMagic(_))
    ));
    assert_eq!(fs::read(&wal.0).unwrap(), b"hello");
}
