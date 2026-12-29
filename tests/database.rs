use std::{env, fs, fs::remove_file};

use toydb::Database;

/// A database path that starts empty and is removed when the test ends.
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

    /// Reads a `u64` from the header page on disk. Call only while closed.
    fn header_u64(&self, offset: usize) -> u64 {
        let bytes = fs::read(&self.db).unwrap();
        u64::from_le_bytes(bytes[offset..offset + 8].try_into().unwrap())
    }

    fn header_lsn(&self) -> u64 {
        self.header_u64(8)
    }

    fn root_page_id(&self) -> u64 {
        self.header_u64(16)
    }
}

impl Drop for TestFiles {
    fn drop(&mut self) {
        self.remove();
    }
}

/// Enough 100-byte values to split the root leaf several times.
const KEYS: usize = 200;

fn insert_many(db: &mut Database) {
    let value = "x".repeat(100);
    for i in 0..KEYS {
        db.insert(&format!("key{i:03}"), &value).unwrap();
    }
}

#[test]
fn data_survives_close_and_reopen() {
    let path = TestFiles::new("toydb_reopen.db");

    {
        let mut db = Database::open(&path.db).unwrap();
        db.insert("name", "Obinna").unwrap();
        db.insert("language", "Rust").unwrap();
    }

    let mut db = Database::open(&path.db).unwrap();

    assert_eq!(db.get("name").unwrap().as_deref(), Some("Obinna"));
    assert_eq!(db.get("language").unwrap().as_deref(), Some("Rust"));
    assert_eq!(db.get("missing").unwrap(), None);
}

#[test]
fn root_survives_reopen_after_split() {
    let path = TestFiles::new("toydb_root_split.db");

    // 1. Create an empty database and note its root.
    drop(Database::open(&path.db).unwrap());
    let old_root = path.root_page_id();

    // 2. Insert until the root splits, then close.
    {
        let mut db = Database::open(&path.db).unwrap();
        insert_many(&mut db);
    }

    // 3. The header must point at a new root.
    assert_ne!(path.root_page_id(), old_root);

    // 4. Every key is reachable from it.
    let mut db = Database::open(&path.db).unwrap();
    let value = "x".repeat(100);
    for i in 0..KEYS {
        let key = format!("key{i:03}");
        assert_eq!(
            db.get(&key).unwrap().as_deref(),
            Some(value.as_str()),
            "{key}"
        );
    }
}

#[test]
fn header_lsn_advances_when_root_changes() {
    let path = TestFiles::new("toydb_header_lsn.db");

    // 1. A new database has already logged its header.
    drop(Database::open(&path.db).unwrap());
    let old_lsn = path.header_lsn();
    assert_ne!(old_lsn, 0);

    // 2. Change the root.
    {
        let mut db = Database::open(&path.db).unwrap();
        insert_many(&mut db);
    }

    // 3. The header carries the LSN of the newer change.
    assert!(path.header_lsn() > old_lsn);
}
