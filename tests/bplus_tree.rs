use std::{collections::BTreeMap, env, fs::remove_file, sync::Arc};

use toydb::{
    btree::{bplus_tree::BPlusTree, node_storage::NodeStorage},
    buffer_pool::manager::BufferPoolManager,
    disk_manager::DiskManager,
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

const KEYS: usize = 600;

/// A unique key between 8 and 255 bytes long.
fn key(i: usize) -> Vec<u8> {
    let mut key = format!("key{i:05}").into_bytes();
    key.resize(8 + (i * 97) % 248, b'k');
    key
}

#[test]
fn variable_length_keys_on_a_deep_tree() {
    let files = TestFiles::new("toydb_tree_deep.db");
    let log = Arc::new(LogManager::open(&files.wal).unwrap());
    let txns = Arc::new(TransactionManager::new(Arc::clone(&log)));
    let disk = DiskManager::open(&files.db, Arc::clone(&txns)).unwrap();
    let bpm = Arc::new(BufferPoolManager::new(disk, log, 16));
    let storage = NodeStorage::new(bpm, Arc::clone(&txns));
    let mut tree = BPlusTree::new(storage, None, Arc::clone(&txns)).unwrap();

    let txn = txns.begin_transaction().unwrap();
    let mut expected = BTreeMap::new();

    // 1. Insert in a scrambled order (7919 is coprime with KEYS).
    for n in 0..KEYS {
        let i = (n * 7919) % KEYS;
        let value = vec![b'v'; 1000];
        tree.insert(&key(i), &value, txn).unwrap();
        expected.insert(key(i), value);
    }
    tree.validate().unwrap();
    assert!(tree.height().unwrap() >= 3, "tree is too shallow");

    // 2. Delete everything in another order, checking as we go.
    for n in 0..KEYS {
        let i = (n * 3571) % KEYS;
        assert!(tree.remove(&key(i), txn).unwrap());
        expected.remove(&key(i));

        if n % 25 == 0 {
            tree.validate().unwrap();
            for (k, v) in &expected {
                assert_eq!(tree.search(k).unwrap().as_ref(), Some(v));
            }
        }
    }

    tree.validate().unwrap();
    assert_eq!(tree.height().unwrap(), 1);
    txns.commit_transaction(txn).unwrap();
}
