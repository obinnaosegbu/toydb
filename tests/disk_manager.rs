use std::{env, fs, fs::remove_file, sync::Arc};

use toydb::{
    disk_manager::DiskManager,
    errors::DbError,
    page::{PAGE_SIZE, PageId},
    transaction_manager::TransactionManager,
    wal::log_manager::LogManager,
};

/// Database and log paths that are removed when the test ends.
struct TestFiles {
    db: String,
    wal: String,
}

impl TestFiles {
    /// `name` must be unique per test, since tests run in parallel.
    fn new(name: &str) -> Self {
        let db = env::temp_dir().join(name).to_string_lossy().into_owned();
        let files = TestFiles {
            wal: format!("{db}.wal"),
            db,
        };
        files.remove();
        files
    }

    fn remove(&self) {
        let _ = remove_file(&self.db);
        let _ = remove_file(&self.wal);
    }
}

impl Drop for TestFiles {
    fn drop(&mut self) {
        self.remove();
    }
}

fn open(files: &TestFiles) -> (DiskManager, Arc<TransactionManager>) {
    let log = Arc::new(LogManager::open(&files.wal).unwrap());
    let txns = Arc::new(TransactionManager::new(log));
    let disk = DiskManager::open(&files.db, Arc::clone(&txns)).unwrap();
    (disk, txns)
}

/// Creates a database holding page 0 and page 1.
fn create_one_page(files: &TestFiles) {
    let (disk, txns) = open(files);
    let id = txns.begin_transaction().unwrap();
    assert_eq!(disk.allocate_page(id).unwrap().id(), PageId(1));
    txns.commit_transaction(id).unwrap();
    disk.sync().unwrap();
}

#[test]
fn reopen_leaves_no_gap_in_page_ids() {
    let files = TestFiles::new("toydb_disk_gap.db");
    create_one_page(&files); // Two pages: an even count.

    let (disk, txns) = open(&files);
    assert_eq!(disk.page_count(), 2);

    let id = txns.begin_transaction().unwrap();
    assert_eq!(disk.allocate_page(id).unwrap().id(), PageId(2));
}

#[test]
fn changed_byte_fails_the_checksum() {
    let files = TestFiles::new("toydb_disk_checksum.db");
    create_one_page(&files);

    let mut bytes = fs::read(&files.db).unwrap();
    bytes[PAGE_SIZE + 100] ^= 0xFF;
    fs::write(&files.db, bytes).unwrap();

    let (disk, _txns) = open(&files);
    assert!(matches!(
        disk.read(PageId(1)),
        Err(DbError::PageChecksumMismatch(PageId(1)))
    ));
}

#[test]
fn huge_page_id_is_out_of_bounds() {
    let files = TestFiles::new("toydb_disk_bounds.db");
    let (disk, _txns) = open(&files);

    assert!(matches!(
        disk.read(PageId(u64::MAX)),
        Err(DbError::PageOutOfBounds { .. })
    ));
}
