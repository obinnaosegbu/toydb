use toydb::{Database, errors::Result};

fn main() -> Result<()> {
    let mut db = Database::open("database.db")?;

    // 1. Insert a few keys. Removing first lets you run this more than once.
    for (key, value) in [
        ("name", "Obinna"),
        ("language", "Rust"),
        ("project", "ToyDB"),
    ] {
        db.remove(key)?;
        db.insert(key, value)?;
    }

    // 2. Read them back, plus one that does not exist.
    for key in ["name", "language", "project", "missing"] {
        println!("{key} = {:?}", db.get(key)?);
    }

    // 3. Remove a key and confirm it is gone.
    println!("removed name: {}", db.remove("name")?);
    println!("name = {:?}", db.get("name")?);

    // 4. Insert enough data to split the tree.
    let value = "x".repeat(100);
    for i in 0..200 {
        let key = format!("key{i:03}");
        db.remove(&key)?;
        db.insert(&key, &value)?;
    }

    // 5. Check every key survived the splits.
    for i in 0..200 {
        let key = format!("key{i:03}");
        assert_eq!(db.get(&key)?.as_deref(), Some(value.as_str()), "lost {key}");
    }
    println!("200 keys verified");

    // 6. Delete half, which forces merges, then check the rest.
    for i in 0..100 {
        assert!(db.remove(&format!("key{i:03}"))?);
    }
    for i in 0..200 {
        let found = db.get(&format!("key{i:03}"))?.is_some();
        assert_eq!(found, i >= 100, "wrong result for key{i:03}");
    }
    println!("deletes verified");

    // 7. A duplicate key should fail. Kept last, since nothing rolls it back.
    if let Err(e) = db.insert("language", "Go") {
        println!("expected error: {e}");
    }

    Ok(())
}
