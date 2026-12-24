//! Importing into SQLite. Its other tests are next to the driver.

mod import;

use dbm_core::Connection;
use dbm_drivers::create;

#[tokio::test]
async fn importing() {
    let path = std::env::temp_dir().join(format!("dbm-import-{}.db", std::process::id()));
    let _ = std::fs::remove_file(&path);
    let s = create(&Connection { path: path.clone(), ..Default::default() }).await.unwrap();
    let sql = "CREATE TABLE ty (id INTEGER PRIMARY KEY, a TEXT, b BLOB, c, d REAL, e NUMERIC, f DATE);
        INSERT INTO ty VALUES (1, 'it''s \\ ü', x'00FF', 'text', 1.5, 9007199254740993, '01.02.2024'),
            (2, '', 5, 5, 2.0, 0.1, 20240102), (3, NULL, NULL, x'01', NULL, NULL, NULL), (4, '007', 'x', 1.25, 3, 7, 'y');
        CREATE TABLE m (id INTEGER PRIMARY KEY, name TEXT NOT NULL CHECK (length(name) < 50),
            amount DECIMAL(10,2) CHECK (typeof(amount) <> 'text'), day TEXT, note TEXT)";
    for o in s.run(sql.into(), 1).await.unwrap().outcomes {
        assert_eq!(o.error, None);
    }
    import::round_trips(&s, "ty", "DELETE FROM ty", &[]).await;
    import::many(&s, "m").await;
    drop(s);
    for _ in 0..50 {
        if std::fs::remove_file(&path).is_ok() {
            break;
        }
        std::thread::sleep(std::time::Duration::from_millis(10));
    }
}
