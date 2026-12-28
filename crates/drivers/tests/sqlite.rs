//! Importing into SQLite and changing its columns. Its other tests are next to the driver.

mod alter;
mod import;

use dbm_core::Connection;
use dbm_core::ddl;
use dbm_drivers::{Session, create};
use std::path::{Path, PathBuf};
use std::sync::Arc;

async fn new(name: &str) -> (Arc<dyn Session>, PathBuf) {
    let path = std::env::temp_dir().join(format!("dbm-{name}-{}.db", std::process::id()));
    let _ = std::fs::remove_file(&path);
    let s = create(&Connection { path: path.clone(), ..Default::default() }).await.unwrap();
    (s, path)
}

fn end(s: Arc<dyn Session>, path: &Path) {
    drop(s);
    for _ in 0..50 {
        if std::fs::remove_file(path).is_ok() {
            break;
        }
        std::thread::sleep(std::time::Duration::from_millis(10));
    }
}

/// Runs SQL that must work; the rows of its last result, as text.
async fn ok(s: &Arc<dyn Session>, sql: &str) -> String {
    let all = s.run(sql.into(), 100).await.unwrap().outcomes;
    for o in &all {
        assert_eq!(o.error, None, "{sql}");
    }
    let line = |r: &Vec<dbm_core::Value>| r.iter().map(|v| v.to_cell().to_string()).collect::<Vec<_>>().join("|");
    all.last().unwrap().rows.iter().map(line).collect::<Vec<_>>().join("\n")
}

#[tokio::test]
async fn importing() {
    let (s, path) = new("import").await;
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
    end(s, &path);
}

#[tokio::test]
async fn changing_columns() {
    let (s, path) = new("alter").await;
    ok(&s, "PRAGMA foreign_keys = ON; CREATE TABLE p (code TEXT PRIMARY KEY); INSERT INTO p VALUES ('x'), ('7');
        CREATE TABLE \"t\" (id INTEGER PRIMARY KEY AUTOINCREMENT, a VARCHAR(5) COLLATE NOCASE DEFAULT (upper('it''s')) CHECK (a <> ''),
          -- a comment, with a comma
          n, d REAL DEFAULT -1.5 UNIQUE, code TEXT REFERENCES p ON DELETE CASCADE, parent INT REFERENCES t (id),
          g INT AS (id * 2) VIRTUAL, CHECK (id > 0));
        CREATE UNIQUE INDEX i1 ON t (n) WHERE n > 5; CREATE INDEX i2 ON t (lower(a), n DESC); CREATE TABLE log (x);
        CREATE TABLE child (t INT REFERENCES t (id) ON DELETE CASCADE);
        CREATE VIEW v AS SELECT a AS x, n AS y FROM t; CREATE TRIGGER vt INSTEAD OF INSERT ON v BEGIN INSERT INTO t (a) VALUES (new.x); END;
        CREATE TRIGGER tr AFTER INSERT ON t BEGIN INSERT INTO log VALUES (new.id); END;
        CREATE TRIGGER other AFTER DELETE ON p BEGIN UPDATE t SET n = 1 WHERE code = old.code; END").await;
    // The first time, SQLite puts the name in other quotes.
    alter::alter(&s, "t", "a", |c| c.type_name = "TEXT".into()).await;
    alter::alter(&s, "t", "a", |c| c.type_name = "VARCHAR(5)".into()).await;
    let rest =
        "SELECT group_concat(sql, ';') FROM (SELECT sql FROM sqlite_master WHERE name NOT IN ('t') ORDER BY name)";
    let before = ok(&s, rest).await;
    alter::nothing_is_lost(&s, "t", &[]).await;
    assert_eq!(ok(&s, rest).await, before);

    ok(
        &s,
        "INSERT INTO t (id, a, n, d, code) VALUES (3, '12', 'text', 3, 'x'), (9, 'b', 6, 9, '7');
        DELETE FROM t WHERE id = 9; INSERT INTO child VALUES (3); DELETE FROM log",
    )
    .await;
    let t = alter::alter(&s, "t", "a", |c| {
        (c.name, c.type_name, c.default, c.unique) = ("words".into(), "INTEGER".into(), "7".into(), true);
    })
    .await;
    let c = &t.columns[1];
    assert_eq!((c.name.as_str(), c.type_name.as_str(), c.default.as_deref()), ("words", "INTEGER", Some("7")));
    assert!(ddl::as_new(s.kind(), &t, c).unique && t.sql.contains("-- a comment, with a comma"), "{}", t.sql);
    // No trigger ran and no row went; the numbers go on after the highest that ever was.
    let all =
        "SELECT words, typeof(words), n, code FROM t; SELECT (SELECT count(*) FROM child), (SELECT count(*) FROM log)";
    assert_eq!(ok(&s, all).await, "1|0");
    assert_eq!(ok(&s, "SELECT words, typeof(words), n, code FROM t").await, "12|integer|text|x");
    ok(&s, "INSERT INTO t (words) VALUES (NULL)").await;
    assert_eq!(ok(&s, "SELECT max(id) FROM t").await, "10");
    assert_eq!(ok(&s, "SELECT count(*) FROM v").await, "2");
    let t = alter::alter(&s, "t", "d", |c| (c.unique, c.default) = (false, "".into())).await;
    assert!(!ddl::as_new(s.kind(), &t, &t.columns[3]).unique && !t.sql.contains("UNIQUE"));

    // What fails changes nothing: NULL, and a key that others point to.
    let before = s.table("t").await.unwrap();
    assert!(alter::try_alter(&s, "t", "words", |c| c.not_null = true).await.is_err());
    assert_eq!(s.table("t").await.unwrap(), before);
    ok(&s, "CREATE TABLE k (a TEXT, u TEXT UNIQUE); INSERT INTO k VALUES ('007', '007'); CREATE TABLE kc (u TEXT REFERENCES k (u)); INSERT INTO kc VALUES ('007')").await;
    let e = alter::try_alter(&s, "kc", "u", |c| c.type_name = "INTEGER".into()).await.unwrap_err();
    assert!(e.message.contains("point to nothing"), "{e}");
    let e = alter::try_alter(&s, "k", "u", |c| c.unique = false).await.unwrap_err();
    assert!(e.message.contains("mismatch"), "{e}");
    // Renaming works as ever: the views follow.
    alter::alter(&s, "t", "n", |c| c.name = "m".into()).await;
    let view = ok(&s, "SELECT sql FROM sqlite_master WHERE name = 'v'").await;
    assert!(view.contains("\"m\" AS y"), "{view}");

    // The hidden numbers of the rows stay.
    ok(
        &s,
        "CREATE TABLE h (a, b); INSERT INTO h (rowid, a) VALUES (5, 1), (8, 2);
        CREATE TABLE w (a TEXT PRIMARY KEY, b) WITHOUT ROWID, STRICT"
            .replace(", b) WITHOUT", ", b ANY) WITHOUT")
            .as_str(),
    )
    .await;
    alter::alter(&s, "h", "a", |c| c.type_name = "TEXT".into()).await;
    assert_eq!(ok(&s, "SELECT rowid, a FROM h").await, "5|1\n8|2");
    let t = alter::alter(&s, "w", "b", |c| c.type_name = "TEXT".into()).await;
    assert!(t.sql.ends_with("WITHOUT ROWID, STRICT"), "{}", t.sql);

    // Another program was faster.
    let t = s.table("h").await.unwrap();
    let new = ddl::NewColumn { not_null: true, ..ddl::as_new(s.kind(), &t, &t.columns[0]) };
    let sql = ddl::alter_column(s.kind(), &t, &t.columns[0], &new).unwrap();
    let other = dbm_drivers::connect(&Connection { path: path.clone(), ..Default::default() }).await.unwrap();
    ok(&other, "ALTER TABLE h ADD COLUMN c DEFAULT 5").await;
    drop(other);
    assert!(s.change_structure(sql).await.unwrap_err().message.contains("in the meantime"));
    assert_eq!(ok(&s, "SELECT c FROM h").await, "5\n5");
    assert_eq!(ok(&s, "PRAGMA foreign_keys").await, "1");
    end(s, &path);
}

#[tokio::test]
async fn foreign_keys() {
    let (s, path) = new("keys").await;
    ok(
        &s,
        "CREATE TABLE p (x INT, y INT, PRIMARY KEY (x, y)); INSERT INTO p VALUES (1, 1);
        CREATE TABLE c (id INTEGER PRIMARY KEY, a INT, b INT -- the last
        ); INSERT INTO c (id) VALUES (7); CREATE INDEX i ON c (a)",
    )
    .await;
    alter::foreign_keys(&s, "c", "p", ["a", "b", "x", "y"]).await;
    let t = s.table("c").await.unwrap();
    assert!(t.sql.contains("-- the last") && t.indexes.len() == 1, "{}", t.sql);
    assert_eq!(ok(&s, "SELECT * FROM c").await, "7|1|1");

    // Several, and one to the table itself.
    ok(&s, "CREATE TABLE m (id INTEGER PRIMARY KEY, up INT REFERENCES m (id), c INT CONSTRAINT k REFERENCES c ON DELETE CASCADE,
        o INT, FOREIGN KEY (o) REFERENCES c (id)); INSERT INTO m VALUES (1, 1, 7, 7), (2, 1, 7, NULL)").await;
    let t = s.table("m").await.unwrap();
    let n = t.foreign_keys.iter().position(|k| k.columns == ["c"]).unwrap();
    s.change_structure(ddl::drop_foreign_key(s.kind(), &t, n).unwrap()).await.unwrap();
    let t = s.table("m").await.unwrap();
    assert_eq!(t.foreign_keys.iter().map(|k| k.columns[0].as_str()).collect::<Vec<_>>(), ["o", "up"]);
    assert_eq!(ok(&s, "SELECT * FROM m").await, "1|1|7|7\n2|1|7|NULL".replace("NULL", &ok(&s, "SELECT NULL").await));
    // SQLite wants a key or unique index on the other side.
    let key = ddl::NewKey {
        columns: vec!["c".into()],
        table: "c".into(),
        to_columns: vec!["a".into()],
        ..Default::default()
    };
    let e = s.change_structure(ddl::add_foreign_key(s.kind(), &t, &key).unwrap()).await.unwrap_err();
    assert!(e.message.contains("mismatch"), "{e}");
    end(s, &path);
}

#[tokio::test]
async fn primary_keys_and_checks() {
    let (s, path) = new("primary").await;
    ok(&s, "CREATE TABLE \"T t\" (a INTEGER PRIMARY KEY AUTOINCREMENT, b TEXT, c INTEGER, n INT CONSTRAINT x CHECK (n < 100) DEFAULT 4);
        INSERT INTO \"T t\" (a, b, c) VALUES (1, 'x', 5), (2, 'y', 6); CREATE INDEX i ON \"T t\" (n)").await;
    alter::primary_keys(&s, "T t", ["a", "b", "c", "n"]).await;
    alter::checks(&s, "T t", "n").await;
    assert_eq!(ok(&s, "SELECT a, b, c, n FROM \"T t\"").await, "1|x|5|7\n2|y|6|7");

    // The copied script deletes no rows that point to the table.
    ok(&s, "CREATE TABLE d (t INT REFERENCES \"T t\" (a) ON DELETE CASCADE); INSERT INTO d VALUES (1)").await;
    let t = s.table("T t").await.unwrap();
    ok(&s, &ddl::script(s.kind(), &ddl::add_check(s.kind(), &t, "", "a > 0").unwrap())).await;
    assert_eq!(ok(&s, "SELECT count(*) FROM d").await, "1");
    assert_eq!(ok(&s, "PRAGMA foreign_keys").await, "1");

    // The key that another table points to stays.
    ok(
        &s,
        "CREATE TABLE p (a INT PRIMARY KEY, b INT); INSERT INTO p VALUES (1, 1);
        CREATE TABLE f (a INT REFERENCES p (a)); INSERT INTO f VALUES (1)",
    )
    .await;
    let t = s.table("p").await.unwrap();
    let e = s.change_structure(ddl::set_primary_key(s.kind(), &t, &["b".into()]).unwrap()).await.unwrap_err();
    assert!(e.message.contains("mismatch"), "{e}");
    assert_eq!(s.table("p").await.unwrap(), t);
    end(s, &path);
}
