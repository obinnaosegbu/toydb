use std::{
    env,
    fs::remove_file,
    sync::{Arc, Barrier},
    thread,
    time::Duration,
};

use toydb::{
    buffer_pool::manager::BufferPoolManager, disk_manager::DiskManager, errors::DbError,
    page::PageId, transaction_manager::TransactionManager, wal::log_manager::LogManager,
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

/// A byte past the page header, used to mark a page.
const MARK: usize = 100;

fn pool(files: &TestFiles, frames: usize) -> (BufferPoolManager, u64) {
    let log = Arc::new(LogManager::open(&files.wal).unwrap());
    let txns = Arc::new(TransactionManager::new(Arc::clone(&log)));
    let disk = DiskManager::open(&files.db, Arc::clone(&txns)).unwrap();
    let txn_id = txns.begin_transaction().unwrap();
    (BufferPoolManager::new(disk, log, frames), txn_id)
}

fn new_page(bpm: &BufferPoolManager, txn_id: u64, mark: u8) -> PageId {
    let mut page = bpm.fetch_new_page(txn_id).unwrap();
    page.data_mut()[MARK] = mark;
    page.id()
}

#[test]
fn dirty_page_survives_eviction() {
    let files = TestFiles::new("toydb_pool_evict.db");
    let (bpm, txn) = pool(&files, 2);

    let first = new_page(&bpm, txn, 7);
    for i in 0..4 {
        new_page(&bpm, txn, i); // Pushes `first` out.
    }

    assert_eq!(bpm.fetch_page_read(first).unwrap().data()[MARK], 7);
}

#[test]
fn all_frames_pinned_is_an_error() {
    let files = TestFiles::new("toydb_pool_pinned.db");
    let (bpm, txn) = pool(&files, 2);

    let _a = bpm.fetch_new_page(txn).unwrap();
    let _b = bpm.fetch_new_page(txn).unwrap();

    assert!(matches!(
        bpm.fetch_new_page(txn),
        Err(DbError::NoAvailableFrame)
    ));
}

#[test]
fn concurrent_misses_load_a_page_once() {
    const THREADS: usize = 8;
    let files = TestFiles::new("toydb_pool_miss.db");
    // One frame: a second load of the same page would have nowhere to go.
    let (bpm, txn) = pool(&files, 1);
    let target = new_page(&bpm, txn, 1);
    let other = new_page(&bpm, txn, 2);

    for _ in 0..200 {
        drop(bpm.fetch_page_read(other).unwrap()); // Evict `target`.
        let barrier = Barrier::new(THREADS);

        thread::scope(|s| {
            for _ in 0..THREADS {
                s.spawn(|| {
                    barrier.wait();
                    assert_eq!(bpm.fetch_page_read(target).unwrap().data()[MARK], 1);
                });
            }
        });
    }
}

#[test]
fn flush_waits_for_the_writer() {
    let files = TestFiles::new("toydb_pool_flush.db");
    let (bpm, txn) = pool(&files, 2);
    let id = new_page(&bpm, txn, 1);

    thread::scope(|s| {
        let guard = bpm.fetch_page_write(id).unwrap();
        let flush = s.spawn(|| bpm.flush_page(id));

        thread::sleep(Duration::from_millis(200));
        assert!(!flush.is_finished(), "flush did not wait");

        drop(guard);
        assert_eq!(flush.join().unwrap(), Ok(true));
    });
}

#[test]
fn panic_under_write_guard_quarantines_the_page() {
    let files = TestFiles::new("toydb_pool_panic.db");
    let (bpm, txn) = pool(&files, 2);
    let id = new_page(&bpm, txn, 1);

    let result = thread::scope(|s| {
        s.spawn(|| {
            let _guard = bpm.fetch_page_write(id).unwrap();
            panic!("on purpose");
        })
        .join()
    });

    assert!(result.is_err());
    assert!(matches!(
        bpm.fetch_page_read(id),
        Err(DbError::LockPoisoned(_))
    ));
    assert!(bpm.flush_all_pages().is_err());
}
