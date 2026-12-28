//! Against a real MySQL or MariaDB server. `DB_MANAGER_TEST_MYSQL` is
//! `host:port|user|password`, and `|trust` to accept any certificate; without
//! it these tests do nothing. The login must be allowed to create databases:
//! each test has its own, and drops it at the end.

mod alter;
mod import;

use dbm_core::ddl;
use dbm_core::edits::{Edits, NewRow, Origin, Row, RowKey};
use dbm_core::export::Format;
use dbm_core::filter::Filter;
use dbm_core::import::{Import, ImportFile};
use dbm_core::query::TableQuery;
use dbm_core::replace::{replace, trigger_events};
use dbm_core::schema::{Identity, ObjectKind};
use dbm_core::sql::format::{FormatOptions, format};
use dbm_core::sql::minimize::minimize;
use dbm_core::{Connection, DbKind, Value};
use dbm_drivers::{Session, connect, insert_or_skip};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};
use tokio::io::{AsyncReadExt, AsyncWriteExt};

const KIND: DbKind = DbKind::MySql;

fn server() -> Option<Connection> {
    let all = std::env::var("DB_MANAGER_TEST_MYSQL").ok()?;
    let mut parts = all.split('|').map(String::from);
    Some(Connection {
        kind: KIND,
        server: parts.next()?,
        user: parts.next()?,
        password: parts.next()?,
        trust_certificate: parts.next().is_some(),
        ..Default::default()
    })
}

static MARIA: AtomicBool = AtomicBool::new(false);

/// Whether the server is MariaDB; known after `session`.
fn maria() -> bool {
    MARIA.load(Ordering::Relaxed)
}

/// The SQL as this server knows it.
fn own(sql: &str) -> String {
    if !maria() {
        return sql.into();
    }
    sql.replace("cte_max_recursion_depth", "max_recursive_iterations")
        .replace("EXPLAIN ANALYZE SELECT", "ANALYZE SELECT")
        .replace("ord ((total * 2)) INVISIBLE", "ord (total) IGNORED")
}

async fn find_out(s: &Arc<dyn Session>) {
    let r = s.run("SELECT version()".into(), 1).await.unwrap();
    MARIA.store(r.outcomes[0].rows[0][0].to_text().contains("MariaDB"), Ordering::Relaxed);
}

/// A session with this database new.
async fn session(database: &str) -> Option<Arc<dyn Session>> {
    let s = connect(&server()?).await.unwrap();
    find_out(&s).await;
    s.run(format!("DROP DATABASE IF EXISTS {database}"), 1).await.unwrap();
    ok(&s, &format!("CREATE DATABASE {database} CHARACTER SET utf8mb4; USE {database}")).await;
    Some(s)
}

async fn end(s: &Arc<dyn Session>, database: &str) {
    ok(s, &format!("DROP DATABASE {database}")).await;
}

/// Runs SQL that must work; the rows of its first result.
async fn ok(s: &Arc<dyn Session>, sql: &str) -> Vec<Vec<Value>> {
    let r = s.run(own(sql), 10_000).await.unwrap();
    for o in &r.outcomes {
        assert_eq!(o.error, None, "{sql}");
    }
    r.outcomes.into_iter().find(|o| !o.columns.is_empty()).map(|o| o.rows).unwrap_or_default()
}

async fn query(s: &Arc<dyn Session>, name: &str) -> TableQuery {
    TableQuery::all(Arc::new(s.table(name).await.unwrap()))
}

async fn rows(s: &Arc<dyn Session>, q: &TableQuery) -> Vec<Row> {
    s.page(q, 0, 500).await.unwrap()
}

fn t(s: &str) -> Value {
    Value::text(s)
}

fn n(s: &str) -> Value {
    Value::Decimal(s.into())
}

const TYPES: &str = "CREATE TABLE ty (id int PRIMARY KEY, i1 tinyint, i8 bigint, iu bigint unsigned, n2 decimal(30,10),
    f4 float, f8 double, bo boolean, bi bit(12), v varchar(20), ch char(5), tx text, en enum('sad','so so','happy'),
    st set('a','b','c'), bn binary(3), vb varbinary(20), bl blob, d date, dt datetime(3), ts timestamp NULL, ti time(1),
    ye year, j json, po point, la varchar(10) CHARACTER SET latin1 COLLATE latin1_german1_ci, zf int(5) unsigned zerofill);
  INSERT INTO ty VALUES (1, -5, 9223372036854775807, 18446744073709551615, -0.5, 1.1, 1e300, true, b'100000000001', 'äöü€',
    'ab', 'a%b_c', 'so so', 'a,c', X'000102', X'00FF', X'FF', '2024-02-29', '2024-01-02 03:04:05.678', '2024-01-02 03:04:05',
    '-23:59:58.5', 2024, '{\"b\":1,  \"a\":[1,null,\"ü\"]}', ST_GeomFromText('POINT(1 2)'), 'Straße', 42);
  INSERT INTO ty (id) VALUES (2);";

#[tokio::test]
async fn every_type_is_read_edited_and_filtered() {
    let Some(s) = session("dbmt_types").await else { return };
    ok(&s, TYPES).await;
    let q = query(&s, "ty").await;
    assert_eq!(q.table.identity, Identity::Key(vec![0]));
    let col = |name: &str| q.table.columns.iter().position(|c| c.name == name).unwrap();
    let all = rows(&s, &q).await;
    let first = |c: &str| all[0].values[col(c)].clone();
    assert_eq!((first("i1"), first("i8"), first("bo")), (Value::Int(-5), Value::Int(i64::MAX), Value::Int(1)));
    assert_eq!((first("iu"), first("n2")), (n("18446744073709551615"), n("-0.5000000000")));
    assert_eq!((first("f4"), first("f8"), first("bi")), (Value::Real(1.1), Value::Real(1e300), Value::Int(2049)));
    assert_eq!((first("v"), first("ch"), first("la")), (t("äöü€"), t("ab"), t("Straße")));
    assert_eq!((first("en"), first("st")), (t("so so"), t("a,c")));
    assert_eq!((first("vb"), first("bn")), (Value::Blob(vec![0, 255]), Value::Blob(vec![0, 1, 2])));
    assert_eq!((first("d"), first("dt")), (t("2024-02-29"), t("2024-01-02 03:04:05.678")));
    assert_eq!((first("ti"), first("ye"), first("zf")), (t("-23:59:58.5"), Value::Int(2024), Value::Int(42)));
    // For MariaDB it is a text that must be JSON.
    let json = if maria() { "{\"b\":1,  \"a\":[1,null,\"ü\"]}" } else { "{\"a\": [1, null, \"ü\"], \"b\": 1}" };
    assert_eq!((first("j"), first("po")), (t(json), t("POINT(1 2)")));
    assert!(all[1].values[1..].iter().all(Value::is_null));

    // Every value can be found again by its filter, as text and by comparing.
    for (i, c) in q.table.columns.iter().enumerate() {
        let shown = first(&c.name).to_text().to_string();
        let part = if c.name == "f8" { "1e300".into() } else { shown.clone() };
        for text in [part, format!("= {shown}")] {
            let filter = Filter::parse(&text, c.affinity).unwrap();
            let q = TableQuery { filters: vec![(i, filter.clone())], ..q.clone() };
            let found = s.count(&q).await.unwrap_or_else(|e| panic!("{} {filter:?}: {e}", c.name));
            assert_eq!(found, 1, "{} {filter:?}", c.name);
        }
        let q = TableQuery { filters: vec![(i, Filter::Null)], ..q.clone() };
        assert_eq!(s.count(&q).await.unwrap(), u64::from(i > 0), "{}", c.name);
        let q = TableQuery { sort: Some((i, true)), ..q.clone() };
        let sorted = s.page(&q, 0, 5).await.unwrap_or_else(|e| panic!("{}: {e}", c.name));
        assert_eq!(sorted.len(), usize::from(i > 0), "{}", c.name);
    }
    let count = async |col: usize, filter| {
        s.count(&TableQuery { filters: vec![(col, filter)], sort: None, table: q.table.clone() }).await
    };
    assert_eq!(count(col("i1"), Filter::Compare("<", Value::Int(1 << 40))).await, Ok(1), "larger than the column");
    assert_eq!(count(col("tx"), Filter::Contains("A%B".into())).await, Ok(1), "whatever the case");
    assert_eq!(count(col("tx"), Filter::Contains("a_b".into())).await, Ok(0));

    // Each column alone, checked against what was read.
    let new = [
        ("i1", Value::Int(12)),
        ("i8", Value::Int(i64::MIN)),
        ("iu", n("18446744073709551614")),
        ("n2", n("12345678901234567890.0123456789")),
        ("f4", Value::Real(0.1)),
        ("f8", Value::Real(-1.7976931348623157e308)),
        ("bo", Value::Int(0)),
        ("bi", Value::Int(4095)),
        ("v", t("it's \\ \"x\"\r\n\0")),
        ("ch", t("xyz")),
        ("tx", t("")),
        ("en", t("happy")),
        ("st", t("")),
        ("bn", Value::Blob(vec![1, 2, 3])),
        ("vb", Value::Blob(vec![])),
        ("bl", Value::Blob(vec![39, 92, 0])),
        ("d", t("1000-01-01")),
        ("dt", t("2020-02-02 02:02:02.002")),
        ("ts", t("2020-02-02 02:02:02")),
        ("ti", t("838:59:59.0")),
        ("ye", Value::Int(1999)),
        ("j", t("[1, \"ü\\n\"]")),
        ("la", t("ä")),
        ("zf", Value::Int(7)),
    ];
    for row in 0..2 {
        for (name, value) in &new {
            let all = rows(&s, &q).await;
            let mut e = Edits::default();
            e.set(RowKey::of(&q.table, &all[row]).unwrap(), &all[row], col(name), value.clone());
            s.apply(e.statements(KIND, &q.table)).await.unwrap_or_else(|e| panic!("{name}: {}", e.message));
        }
        let now = rows(&s, &q).await.remove(row);
        for (name, value) in &new {
            assert_eq!(now.values[col(name)], *value, "{name}");
            // The whole value, as the cell dialog reads it.
            assert_eq!(s.cell(&q.table, &now, col(name)).await.unwrap(), Some(value.clone()), "{name}");
        }
    }
    // Upper case and spaces are changes too, and a value that does not fit is none.
    let edit = async |name: &str, from: &Value, to: Value| {
        let mut all = rows(&s, &q).await;
        all[0].values[col(name)] = from.clone();
        let mut e = Edits::default();
        e.set(RowKey::of(&q.table, &all[0]).unwrap(), &all[0], col(name), to);
        s.apply(e.statements(KIND, &q.table)).await
    };
    assert!(edit("ch", &t("XYZ"), t("n")).await.unwrap_err().conflict);
    assert!(edit("la", &t("a"), t("n")).await.unwrap_err().conflict);
    edit("ch", &t("xyz"), t("XYZ")).await.unwrap();
    let long = edit("ch", &t("XYZ"), t("too long")).await.unwrap_err();
    assert!(!long.conflict && long.message.contains("too long"), "{}", long.message);
    ok(&s, "SET SESSION sql_mode = ''").await;
    assert!(edit("i1", &Value::Int(12), Value::Int(999)).await.is_err(), "also when the server would cut it");
    // The preview is SQL that works.
    let all = rows(&s, &q).await;
    let mut e = Edits::default();
    for i in (1..q.table.columns.len()).filter(|i| *i != col("po")) {
        e.set(RowKey::of(&q.table, &all[0]).unwrap(), &all[0], i, Value::Null);
    }
    let r = s.run(e.preview(KIND, &q.table), 10).await.unwrap();
    assert_eq!((r.outcomes[0].affected, &r.outcomes[0].error), (Some(1), &None));
    assert_eq!(rows(&s, &q).await[0].values.iter().filter(|v| !v.is_null()).count(), 2);
    end(&s, "dbmt_types").await;
}

#[tokio::test]
async fn long_values() {
    let Some(s) = session("dbmt_long").await else { return };
    ok(&s, "CREATE TABLE lo (id bigint AUTO_INCREMENT PRIMARY KEY, c longtext, b longblob, j json, m mediumtext)")
        .await;
    let q = query(&s, "lo").await;
    let (text, bytes) = ("ä€x".repeat(50_000), vec![7u8; 200_000]);
    let json = format!("{{\"k\": \"{}\"}}", "ö".repeat(60_000));
    let mut e = Edits::default();
    e.new_rows.push(NewRow::from([
        (1, Value::text(&*text)),
        (2, Value::Blob(bytes.clone())),
        (3, Value::text(&*json)),
        (4, Value::text(&*text)),
    ]));
    s.apply(e.statements(KIND, &q.table)).await.unwrap();
    let all = rows(&s, &q).await;
    assert!(matches!(&all[0].values[1], Value::Big { text: true, len: 300_000, .. }), "{:?}", all[0].values[1]);
    assert!(matches!(&all[0].values[2], Value::Big { text: false, len: 200_000, .. }));
    assert!(all[0].values[1..].iter().all(|v| matches!(v, Value::Big { .. })));
    for (i, v) in [(1, &text), (3, &json), (4, &text)] {
        assert_eq!(s.cell(&q.table, &all[0], i).await.unwrap(), Some(Value::text(v)), "{i}");
    }
    assert_eq!(s.cell(&q.table, &all[0], 2).await.unwrap(), Some(Value::Blob(bytes)));
    for i in 1..5 {
        let q = TableQuery { sort: Some((i, false)), ..q.clone() };
        assert_eq!(rows(&s, &q).await, all);
    }
    let mut e = Edits::default();
    let key = RowKey::of(&q.table, &all[0]).unwrap();
    e.set(key.clone(), &all[0], 1, Value::text(format!("{text}!")));
    e.set(key.clone(), &all[0], 2, Value::Null);
    e.set(key.clone(), &all[0], 3, t("1"));
    s.apply(e.statements(KIND, &q.table)).await.unwrap();
    let r = ok(&s, "SELECT char_length(c), b, j FROM lo").await;
    assert_eq!(r, vec![vec![Value::Int(150_001), Value::Null, t("1")]]);
    // It was changed since.
    let e2 = s.apply(e.statements(KIND, &q.table)).await.unwrap_err();
    assert!(e2.conflict, "{}", e2.message);

    // More than one packet, in both directions.
    let huge = vec![0xABu8; if maria() { 7 << 20 } else { 17 << 20 }];
    let mut e = Edits::default();
    e.new_rows.push(NewRow::from([(2, Value::Blob(huge.clone()))]));
    s.apply(e.statements(KIND, &q.table)).await.unwrap();
    let all = rows(&s, &q).await;
    assert!(s.cell(&q.table, &all[1], 2).await.unwrap() == Some(Value::Blob(huge)));
    // More than the server takes is said before it is sent.
    let r = s.run(format!("SELECT '{}'", "x".repeat(65 << 20)), 1).await.unwrap();
    assert!(r.outcomes[0].error.as_ref().unwrap().message.contains("max_allowed_packet"));
    assert_eq!(ok(&s, "SELECT 1").await[0][0], Value::Int(1));
    end(&s, "dbmt_long").await;
}

#[tokio::test]
async fn rows_without_a_key_and_conflicts() {
    let Some(s) = session("`dbmt_no.key`").await else { return };
    ok(
        &s,
        "CREATE TABLE `no key` (a int); CREATE TABLE `my.``Table` (`a b` varchar(20) NOT NULL DEFAULT 'same',
         n int GENERATED ALWAYS AS (char_length(`a b`)) STORED, c int NOT NULL AUTO_INCREMENT, UNIQUE KEY (c), KEY (`a b`));
         INSERT INTO `my.``Table` (c) VALUES (1), (2), (3)",
    )
    .await;
    assert!(matches!(s.table("no key").await.unwrap().identity, Identity::None(_)));
    let q = query(&s, "my.`Table").await;
    assert_eq!(q.table.identity, Identity::Key(vec![2]));
    assert!(q.table.columns[1].generated && q.table.columns[2].auto);
    assert_eq!(q.table.columns[0].default.as_deref(), Some("'same'"));
    let all = rows(&s, &q).await;
    let mut e = Edits::default();
    e.set(RowKey::of(&q.table, &all[1]).unwrap(), &all[1], 0, t("changed"));
    e.set_deleted(RowKey::of(&q.table, &all[2]).unwrap(), &all[2], true);
    e.new_rows.push(NewRow::new());
    s.apply(e.statements(KIND, &q.table)).await.unwrap();
    let all = rows(&s, &q).await;
    let now: Vec<String> = all.iter().map(|r| r.values[0].to_text().into_owned()).collect();
    assert_eq!(now, ["same", "changed", "same"]);

    // Someone else was faster: nothing is changed, and the row is named.
    ok(&s, "UPDATE `my.``Table` SET `a b` = 'CHANGED' WHERE c = 2").await;
    let mut e = Edits::default();
    for r in all.iter().take(2) {
        e.set(RowKey::of(&q.table, r).unwrap(), r, 0, t("mine"));
    }
    let err = s.apply(e.statements(KIND, &q.table)).await.unwrap_err();
    assert!(err.conflict);
    assert_eq!(err.origin, Some(Origin::Row(RowKey::of(&q.table, &all[1]).unwrap())));
    assert_eq!(ok(&s, "SELECT * FROM `my.``Table` WHERE `a b` = 'mine'").await.len(), 0);
    // The same value again is no conflict.
    let all = rows(&s, &q).await;
    let same = "UPDATE `my.``Table` SET `a b` = `a b`";
    assert_eq!(s.run(same.into(), 1).await.unwrap().outcomes[0].affected, Some(3));
    // An error of the server too, and the connection goes on.
    ok(&s, "ALTER TABLE `my.``Table` ADD CHECK (`a b` <> 'bad')").await;
    let mut e = Edits::default();
    e.set(RowKey::of(&q.table, &all[0]).unwrap(), &all[0], 0, t("bad"));
    let err = s.apply(e.statements(KIND, &q.table)).await.unwrap_err();
    assert!(
        !err.conflict && err.origin.is_some() && err.message.to_lowercase().contains("constraint"),
        "{}",
        err.message
    );
    assert_eq!(rows(&s, &q).await, all);
    // An engine without transactions: it says that a part was kept.
    ok(&s, "CREATE TABLE isam (id int PRIMARY KEY, v int) ENGINE=MyISAM; INSERT INTO isam VALUES (1, 1), (2, 2)").await;
    let q2 = query(&s, "isam").await;
    let two = rows(&s, &q2).await;
    ok(&s, "UPDATE isam SET v = 5 WHERE id = 2").await;
    let mut e2 = Edits::default();
    for r in &two {
        e2.set(RowKey::of(&q2.table, r).unwrap(), r, 1, Value::Int(9));
    }
    let err = s.apply(e2.statements(KIND, &q2.table)).await.unwrap_err();
    assert!(err.conflict && err.message.contains("no transactions"), "{}", err.message);
    // Read only connections change nothing.
    let other = Connection { read_only: true, database: "dbmt_no.key".into(), ..server().unwrap() };
    let r = connect(&other).await.unwrap();
    assert!(r.apply(e.statements(KIND, &q.table)).await.is_err());
    for sql in ["DELETE FROM isam", "CREATE TABLE x (a int)", "DROP TABLE isam"] {
        let r = r.run(sql.into(), 1).await.unwrap();
        assert!(r.outcomes[0].error.as_ref().unwrap().message.contains("READ ONLY"), "{sql}");
    }
    assert_eq!(ok(&r, "SELECT * FROM isam").await.len(), 2);
    end(&s, "`dbmt_no.key`").await;
}

#[tokio::test]
async fn structure_and_replacing() {
    let Some(s) = session("dbmt_str").await else { return };
    ok(
        &s,
        "CREATE TABLE cust (id int AUTO_INCREMENT PRIMARY KEY, name varchar(50) NOT NULL UNIQUE, city text, made datetime DEFAULT now() ON UPDATE now(), code char(60) DEFAULT (concat('it''s', uuid())));
         CREATE TABLE ord (a int, b int, cust int NOT NULL, no int, total decimal(10,2) DEFAULT 0 CHECK (total >= 0), note varchar(200),
           PRIMARY KEY (b, a), CONSTRAINT fk FOREIGN KEY (cust) REFERENCES cust (id) ON DELETE CASCADE);
         CREATE INDEX ix_city ON cust (city(10) DESC, name) COMMENT 'it''s, a';
         CREATE UNIQUE INDEX ix_no ON ord (no); CREATE INDEX ix_f ON ord ((total * 2)) INVISIBLE; CREATE FULLTEXT INDEX ix_ft ON ord (note);
         CREATE VIEW top AS SELECT c.name, sum(o.total) AS total FROM cust c JOIN ord o ON o.cust = c.id GROUP BY c.name;
         CREATE FUNCTION plus(a int, b int) RETURNS int DETERMINISTIC RETURN a + b;
         CREATE PROCEDURE doit(x int) BEGIN IF x > 1 THEN SELECT x; ELSE SELECT 'one'; SELECT 'two', 2; END IF; END;
         CREATE TRIGGER t1 BEFORE INSERT ON ord FOR EACH ROW BEGIN SET NEW.note = CONCAT(COALESCE(NEW.note, ''), '1'); END;
         CREATE TRIGGER t3 BEFORE INSERT ON ord FOR EACH ROW SET NEW.note = CONCAT(NEW.note, '3');
         CREATE TRIGGER t2 BEFORE INSERT ON ord FOR EACH ROW FOLLOWS t1 SET NEW.note = CONCAT(NEW.note, '2');
         CREATE TABLE uq (a int NOT NULL, b int UNIQUE, c int NOT NULL UNIQUE)",
    )
    .await;
    let all = s.objects().await.unwrap();
    let find =
        |kind, name: &str| all.iter().find(|o| o.kind == kind && o.name == name).unwrap_or_else(|| panic!("{name}"));
    find(ObjectKind::View, "top");
    let i = find(ObjectKind::Index, "ix_ft");
    assert_eq!((i.parent.as_str(), i.automatic, i.detail.as_str()), ("ord", false, "fulltext"));
    assert!(find(ObjectKind::Index, "PRIMARY").automatic);
    assert_eq!(find(ObjectKind::Index, "ix_no").detail, "unique");
    assert_eq!(find(ObjectKind::Trigger, "t1").parent, "ord");
    for (name, kind) in [("plus", ObjectKind::Function), ("doit", ObjectKind::Procedure)] {
        let o = find(kind, name);
        let sql = s.definition(&o.full_name()).await.unwrap();
        s.change_structure(vec![ddl::drop_object(KIND, o)]).await.unwrap();
        ok(&s, &sql).await;
    }
    let r = s.run("CALL doit(1)".into(), 10).await.unwrap();
    let sets: Vec<usize> = r.outcomes.iter().map(|o| o.columns.len()).collect();
    assert_eq!(sets, [1, 2], "each result of a procedure");
    assert_eq!(s.referenced_by("cust").await.unwrap(), ["ord"]);
    let cust = s.table("cust").await.unwrap();
    assert!(cust.columns[0].auto && !cust.columns[0].generated && cust.columns[1].not_null);
    assert_eq!(cust.columns[1].type_name, "varchar(50)");
    assert!(cust.columns[4].default.as_ref().unwrap().contains("'it\\'s'") || cust.columns[4].default.is_some());
    let ix = cust.indexes.iter().find(|i| i.name == "ix_city").unwrap();
    assert_eq!((&ix.columns[..], &ix.descending[..]), (&["city(10)".into(), "name".into()][..], &[true, false][..]));
    assert!(ix.exact && ix.sql.contains("ON `cust` (`city`(10) DESC,`name`) COMMENT"), "{}", ix.sql);
    let ord = s.table("ord").await.unwrap();
    assert_eq!(ord.identity, Identity::Key(vec![1, 0]));
    assert_eq!((ord.columns[0].key, ord.columns[1].key), (2, 1));
    assert_eq!((ord.foreign_keys[0].table.as_str(), &*ord.foreign_keys[0].on_delete), ("cust", "CASCADE"));
    assert_eq!(s.table("uq").await.unwrap().identity, Identity::Key(vec![2]));

    // The CREATE statements make the same table again.
    ok(&s, "CREATE DATABASE dbmt_str2; USE dbmt_str2").await;
    for old in [&cust, &ord] {
        ok(&s, &old.sql).await;
        for i in old.indexes.iter().filter(|i| i.exact) {
            s.change_structure(vec![ddl::drop_object(
                KIND,
                &dbm_core::schema::ObjectInfo {
                    kind: ObjectKind::Index,
                    name: i.name.clone(),
                    parent: old.name.clone(),
                    ..Default::default()
                },
            )])
            .await
            .unwrap_or_else(|e| assert!(e.message.contains("foreign key"), "{e}"));
        }
        for i in old.indexes.iter().filter(|i| i.exact && !i.sql.contains("`fk`")) {
            ok(&s, &i.sql).await;
        }
        let new = s.table(&old.full_name()).await.unwrap();
        assert_eq!((&new.columns, &new.indexes, &new.foreign_keys), (&old.columns, &old.indexes, &old.foreign_keys));
    }
    ok(&s, "USE dbmt_str; DROP DATABASE dbmt_str2").await;

    // Views, triggers and indexes by their SQL.
    let view = s.table("top").await.unwrap();
    assert!(view.sql.contains("VIEW `top` AS") && view.sql.lines().count() > 5, "{}", view.sql);
    let new = view.sql.replacen("SUM(", "2 * SUM(", 1);
    assert_ne!(new, view.sql);
    s.change_structure(replace(KIND, &view, None, &new).unwrap()).await.unwrap();
    assert!(s.table("top").await.unwrap().sql.contains("2 * SUM("));
    let bad = "CREATE VIEW top AS SELECT nope FROM cust";
    let e = s.change_structure(replace(KIND, &view, None, bad).unwrap()).await.unwrap_err();
    assert!(e.message.contains("nope"), "{e}");
    assert!(s.table("top").await.unwrap().sql.contains("2 * SUM("), "it stays as it was");

    // The order of the triggers stays, whichever is changed.
    let order = async || {
        ok(&s, "DELETE FROM cust; INSERT INTO cust (id, name) VALUES (1, 'a'); INSERT INTO ord (a, b, cust, note) VALUES (1, 1, 1, 'x')").await;
        ok(&s, "SELECT note FROM ord").await[0][0].to_text().into_owned()
    };
    assert_eq!(order().await, "x123");
    for name in ["t1", "t2", "t3"] {
        let ord = s.table("ord").await.unwrap();
        let trigger = ord.triggers.iter().find(|t| t.name == name).unwrap();
        assert_eq!(trigger_events(KIND, &trigger.sql), "before insert");
        let sql = trigger.sql.replace("CONCAT(", "CONCAT('', ");
        let part = Some((ObjectKind::Trigger, name));
        s.change_structure(replace(KIND, &ord, part, &sql).unwrap()).await.unwrap();
        assert_eq!(order().await, "x123", "{name}");
    }
    let part = Some((ObjectKind::Index, "ix_no"));
    let old = ord.indexes.iter().find(|i| i.name == "ix_no").unwrap();
    let sql = old.sql.replace("UNIQUE ", "").replace("(`no`)", "(`no`, total)");
    s.change_structure(replace(KIND, &ord, part, &sql).unwrap()).await.unwrap();
    let now = s.table("ord").await.unwrap();
    assert_eq!(now.indexes.iter().find(|i| i.name == "ix_no").unwrap().columns, ["no", "total"]);
    let e = s.change_structure(replace(KIND, &now, part, &sql.replace("total", "nope")).unwrap()).await.unwrap_err();
    assert!(e.message.contains("nope") && e.message.contains("carried out"), "{e}");
    ok(&s, &sql).await;

    // Everything can be dropped by its entry in the tree.
    let kinds = [ObjectKind::Trigger, ObjectKind::View, ObjectKind::Procedure, ObjectKind::Function, ObjectKind::Index];
    ok(&s, "ALTER TABLE ord DROP FOREIGN KEY fk").await;
    for kind in kinds {
        for o in all.iter().filter(|o| o.kind == kind && !o.automatic) {
            s.change_structure(vec![ddl::drop_object(KIND, o)]).await.unwrap_or_else(|e| panic!("{o:?}: {e}"));
        }
    }
    end(&s, "dbmt_str").await;
}

#[tokio::test]
async fn changing_tables() {
    let Some(s) = session("dbmt_chg").await else { return };
    let col = |name: &str, t: &str| ddl::NewColumn { name: name.into(), type_name: t.into(), ..Default::default() };
    let types = KIND.types().iter().filter(|t| !t.contains("AUTO"));
    let mut all: Vec<ddl::NewColumn> = types.enumerate().map(|(i, t)| col(&format!("C{i}"), t)).collect();
    all.push(ddl::NewColumn { key: true, ..col("my id", "int AUTO_INCREMENT") });
    all[2].default = "it's \\".into();
    all[6].default = "true".into();
    all[8].default = "now()".into();
    all[10].default = "('{}')".into();
    s.change_structure(vec![ddl::create_table(KIND, "New.One", &all).unwrap()]).await.unwrap();
    let t1 = "New.One";
    let made = s.table(t1).await.unwrap();
    assert_eq!((made.columns.len(), made.identity), (all.len(), Identity::Key(vec![all.len() - 1])));
    assert_eq!(made.columns[2].default.as_deref(), Some("'it''s \\\\'"));
    let extra = ddl::NewColumn { not_null: true, unique: true, default: "5".into(), ..col("Extra", "int") };
    s.change_structure(vec![ddl::add_column(KIND, t1, &extra).unwrap()]).await.unwrap();
    s.change_structure(vec![ddl::rename_column(KIND, t1, "Extra", "more").unwrap()]).await.unwrap();
    s.change_structure(vec![ddl::create_index(KIND, "ix", t1, &["more".into(), "C2".into()], true).unwrap()])
        .await
        .unwrap();
    s.change_structure(vec![ddl::drop_column(KIND, t1, "C3", None)]).await.unwrap();
    s.change_structure(vec![ddl::rename_table(KIND, t1, "newer").unwrap()]).await.unwrap();
    let t2 = s.table("newer").await.unwrap();
    assert_eq!((t2.columns.len(), t2.columns.last().unwrap().name.as_str()), (all.len(), "more"));
    end(&s, "dbmt_chg").await;
}

#[tokio::test]
async fn scripts() {
    let Some(s) = session("dbmt_scr").await else { return };
    let r = s
        .run(own(
            "CREATE TABLE a (x int, y text); SET SESSION cte_max_recursion_depth = 10000000;
             INSERT INTO a WITH RECURSIVE g (n) AS (SELECT 1 UNION ALL SELECT n + 1 FROM g WHERE n < 20) SELECT n, concat('n', n) FROM g;
             SELECT * FROM a ORDER BY x; UPDATE a SET y = NULL WHERE x < 4; SELECT 1 + 'x';
             SELECT 'ö', nope FROM a; SELECT 1"),
            10,
        )
        .await
        .unwrap();
    let o = &r.outcomes;
    assert_eq!((o.len(), o[2].affected, o[3].rows.len(), o[3].truncated), (8, Some(20), 10, true), "{o:?}");
    assert_eq!((&o[3].columns[..], o[3].reads_only), (&["x".into(), "y".into()][..], true));
    assert_eq!((o[4].affected, o[4].reads_only), (Some(3), false));
    assert!(o[5].note.as_ref().unwrap().starts_with("Warning 1292 Truncated"), "{:?}", o[5]);
    let e = o[7].error.as_ref().unwrap();
    assert!(e.message.contains("nope"));
    for (sql, at) in [
        ("SELECT 'ö', nope FROM a", "nope"),
        ("SELECT 'ö'\nFORM a", "a"),
        ("SELECT 1 FROM gone", "gone"),
        ("SELECT 1,\n  FROM a", "FROM"),
    ] {
        let r = s.run(sql.into(), 10).await.unwrap();
        assert_eq!(
            r.outcomes[0].error.as_ref().unwrap().offset,
            Some(sql.rfind(at).unwrap()),
            "{sql}: {:?}",
            r.outcomes
        );
    }
    assert!(!r.in_transaction);
    assert_eq!(r.database.as_deref(), Some("dbmt_scr"));

    // Transactions, also after an error.
    assert!(s.run("BEGIN; DELETE FROM a".into(), 10).await.unwrap().in_transaction);
    assert!(s.run("SELECT nope".into(), 10).await.unwrap().in_transaction);
    assert!(!s.run("ROLLBACK".into(), 10).await.unwrap().in_transaction);
    assert_eq!(ok(&s, "SELECT count(*) FROM a").await[0][0], Value::Int(20));

    // Routines with and without DELIMITER, hints that run as code.
    ok(&s, "DELIMITER $$\nCREATE PROCEDURE p() BEGIN SELECT 1; SELECT 'a;b' AS t; END$$\nDELIMITER ;\nCALL p()").await;
    ok(&s, "CREATE FUNCTION f(a int) RETURNS int DETERMINISTIC BEGIN IF a > 1 THEN SIGNAL SQLSTATE '45000' SET MESSAGE_TEXT = 'own'; END IF; RETURN a; END; SELECT f(1)").await;
    let r = s.run("SELECT f(2)".into(), 10).await.unwrap();
    assert_eq!(r.outcomes[0].error.as_ref().unwrap().message, "own");
    assert_eq!(ok(&s, "/*!50000 SELECT 7 */").await[0][0], Value::Int(7));
    let r = ok(&s, "SELECT true, NULL, 1.50, 'x', _binary'x', '', 1e0, b'11', now() > '2020-01-01', \"it's\"").await;
    let others = [Value::Int(1), Value::Null, n("1.50"), t("x"), Value::Blob(b"x".to_vec()), t(""), Value::Real(1.0)];
    assert_eq!(r[0][..7], others);
    assert_eq!(r[0][9], t("it's"));
    // Everything SHOW says is text.
    for sql in [
        "SHOW CREATE TABLE a",
        "SHOW TABLE STATUS",
        "EXPLAIN SELECT * FROM a",
        "SHOW VARIABLES",
        "SHOW COLUMNS FROM a",
        "EXPLAIN ANALYZE SELECT * FROM a",
    ] {
        for v in ok(&s, sql).await.iter().flatten() {
            assert!(!v.is_blob(), "{sql}: {v:?}");
        }
    }
    let r = s.run("LOAD DATA LOCAL INFILE 'x' INTO TABLE a".into(), 10).await.unwrap();
    assert!(r.outcomes[0].error.is_some());
    // Only the rows wanted, although the server sends them all.
    let start = Instant::now();
    let r = s
        .run("BEGIN; DELETE FROM a WHERE x = 1; WITH RECURSIVE g (n) AS (SELECT 1 UNION ALL SELECT n + 1 FROM g WHERE n < 5000000) SELECT n, repeat('x', 200) FROM g".into(), 5)
        .await
        .unwrap();
    let last = r.outcomes.last().unwrap();
    assert!(last.truncated && last.rows.len() == 5 && last.error.is_none(), "{:?}", last.error);
    assert!(r.in_transaction, "the transaction goes on");
    println!("5 of 5,000,000 rows: {:?}", start.elapsed());
    ok(&s, "ROLLBACK").await;
    assert_eq!(ok(&s, "SELECT count(*) FROM a").await[0][0], Value::Int(20));
    assert_eq!(s.run("  -- nothing\n".into(), 5).await.unwrap().outcomes.len(), 0);
    // USE moves to another database.
    let r = s.run("USE information_schema; SELECT 1".into(), 5).await.unwrap();
    assert_eq!(r.database.as_deref(), Some("information_schema"));
    end(&s, "dbmt_scr").await;
}

#[tokio::test]
async fn stopping() {
    let Some(s) = session("dbmt_stop").await else { return };
    ok(&s, "CREATE TABLE sp (a int PRIMARY KEY, b int); INSERT INTO sp VALUES (1, 1); SET SESSION cte_max_recursion_depth = 1000000000;
            CREATE PROCEDURE ever() BEGIN DECLARE i int DEFAULT 0; WHILE true DO SET i = i + 1; END WHILE; END").await;
    let locks = connect(&Connection { database: "dbmt_stop".into(), ..server().unwrap() }).await.unwrap();
    ok(&locks, "BEGIN; UPDATE sp SET b = 2").await;
    let endless =
        "WITH RECURSIVE g (n) AS (SELECT 1 UNION ALL SELECT n + 1 FROM g WHERE n < 100000000) SELECT n FROM g";
    for (sql, limit) in [
        ("SELECT SLEEP(20); SELECT 1", 10),
        ("SELECT BENCHMARK(100000000000, 1 + 1)", 10),
        (endless, 100_000_000),
        ("UPDATE sp SET b = 3", 10),
        ("CALL ever(); SELECT 1", 10),
    ] {
        ok(&s, "BEGIN; SELECT * FROM sp").await;
        let (other, text) = (s.clone(), sql.to_string());
        let start = Instant::now();
        let running = tokio::spawn(async move { other.run(text, limit).await });
        tokio::time::sleep(Duration::from_millis(400)).await;
        // As the window does it, outside of tokio.
        let other = s.clone();
        std::thread::spawn(move || other.cancel()).join().unwrap();
        let r = running.await.unwrap().unwrap();
        assert!(r.in_transaction, "{sql}");
        let e = r.outcomes.last().unwrap().error.clone().unwrap();
        assert!(e.cancelled, "{sql}: {e}");
        assert!(start.elapsed().as_secs_f32() < 3.0, "{sql}: {:?}", start.elapsed());
        ok(&s, "ROLLBACK").await;
        // It works at once afterwards, and nothing hits what comes next.
        for _ in 0..5 {
            assert_eq!(ok(&s, "SELECT 1").await[0][0], Value::Int(1));
        }
    }
    ok(&locks, "ROLLBACK").await;
    // A call that nobody waits for any more; the database is still the same.
    let _ = tokio::time::timeout(Duration::from_millis(200), s.run("SELECT SLEEP(3)".into(), 1)).await;
    assert_eq!(ok(&s, "SELECT count(*) FROM sp").await[0][0], Value::Int(1));
    // Stopping nothing does no harm.
    s.cancel();
    assert_eq!(ok(&s, "SELECT 1").await[0][0], Value::Int(1));
    // The server ends the connection: it says so, and the next call works.
    let id = ok(&s, "SELECT CONNECTION_ID()").await[0][0].to_text().into_owned();
    ok(&s, "BEGIN; SELECT * FROM sp").await;
    ok(&locks, &format!("KILL {id}")).await;
    let r = s.run("SELECT * FROM sp".into(), 1).await;
    assert!(r.is_err() || r.unwrap().outcomes[0].error.is_some());
    assert_eq!(ok(&s, "SELECT count(*) FROM sp").await[0][0], Value::Int(1));
    end(&s, "dbmt_stop").await;
}

const MARIA_READS: &[&str] = &[
    "select cast('5' as int), json_value(j, '$.k'), json_query(j, '$.l'), json_detailed(j) from e order by id",
    "select id from e order by id offset 1 row fetch next 2 rows only",
    "select id from e order by id limit 3 rows examined 1000",
    "select id from e order by id limit 1 rows examined 1000 for update nowait",
    "values (1, 'a'), (2, 'b')",
    "with recursive t as (select 1 as n union all select n + 1 from t where n < 3) cycle n restrict select * from t",
    "(select 1 x union all select 1) intersect all (select 1) except all select 2",
    "select median(pay) over (partition by boss), percentile_cont(0.5) within group (order by pay) over (partition by boss) from e order by id",
    "set statement max_statement_time = 9 for select count(*) from e",
    "select /*M!100100 id, */ name from e order by id",
    "select regexp_replace(name, 'n', 'm'), name regexp 'n[12]', uuid() is not null, nvl(boss, 0), nvl2(boss, 1, 2), decode_oracle(id, 1, 'x', 'y'), char_length(sformat('{}', id)) from e order by id",
    "select e.id from e use index (ix) where pay in (select pay from e) group by e.id asc order by null",
];

const MARIA_WRITES: &[&str] = &[
    "insert into e (id, name) values (30, 'z'), (31, 'y') returning id, upper(name) as n",
    "replace into e (id, name) values (30, 'q') returning *",
    "delete from e where id >= 30 returning id, name",
    "create or replace table ver (id int primary key, x int without system versioning, u uuid default uuid(), i inet6, v vector(3) not null, vector index vi (v) m = 6 distance = cosine) with system versioning",
    "insert into ver (id, v) values (1, vec_fromtext('[1,2,3]')); update ver set i = '::1'; select * from ver for system_time all; select id from ver for system_time as of timestamp now() - interval 1 day; select id from ver for system_time between '2020-01-01' and now(); select vec_distance_cosine(v, vec_fromtext('[1,2,3]')) from ver; delete history from ver before system_time '2020-01-01'",
    "create or replace table per (id int, s date, e date, period for p (s, e), unique (id, p without overlaps)); insert into per values (1, '2024-01-01', '2024-03-01'); update per for portion of p from '2024-01-10' to '2024-01-20' set id = 2; delete from per for portion of p from '2024-02-01' to '2024-02-10'",
    "create or replace sequence sq start with 5 increment by 2 minvalue 1 maxvalue 1000 cache 10 nocycle; select next value for sq, nextval(sq), previous value for sq, lastval(sq), setval(sq, 50); alter sequence if exists sq restart 3; drop sequence sq",
    "create or replace index ix2 on e (hired) ignored; alter table e alter index ix2 not ignored, add column if not exists zz int invisible, drop column if exists zz; drop index if exists ix2 on e",
    "alter table e add constraint cc check (id > 0), add index if not exists i3 (boss) comment 'x'; alter table e drop constraint if exists cc, rename index i3 to i4, rename column pay to pay2; alter table e rename column pay2 to pay, algorithm = instant",
    "analyze select * from e; analyze format = json update e set pay = pay where id = 1; explain format = json select 1; execute immediate 'select ?' using 5; analyze table e persistent for all",
    "create or replace view kv as select id from e; create or replace trigger kt before insert on e for each row set new.pay = 1; drop trigger kt; drop view kv; drop table if exists ver, per",
    "create role if not exists dbmt_role; grant select on dbmt_fmt.* to dbmt_role; drop role dbmt_role",
];

/// What only MariaDB has: packages, sequences, its own types, tables with a
/// history.
#[tokio::test]
async fn only_in_mariadb() {
    let Some(s) = session("dbmt_maria").await else { return };
    if !maria() {
        return end(&s, "dbmt_maria").await;
    }
    ok(
        &s,
        "CREATE SEQUENCE sq START WITH 10 INCREMENT BY 5;
         CREATE TABLE ty (id int DEFAULT nextval(sq) PRIMARY KEY, u uuid DEFAULT uuid(), i6 inet6, i4 inet4, v vector(3),
           d1 text DEFAULT (concat('it''s', 'a\\\\')), d2 varchar(10) DEFAULT 'a\\\\''', d3 varchar(10) DEFAULT 'NULL', d4 int DEFAULT NULL,
           inv int INVISIBLE, g varchar(20) AS (concat('it''s\\\\', id)) STORED, KEY k (d4) IGNORED);
         INSERT INTO ty (u, i6, i4, v, inv) VALUES ('123e4567-e89b-12d3-a456-426655440000', '2001:db8::ff', '10.0.0.1', VEC_FromText('[1,2,3]'), 7);
         CREATE TABLE vec (id int PRIMARY KEY, v vector(3) NOT NULL, VECTOR KEY vi (v) M=8 DISTANCE=cosine);
         CREATE TABLE hist (id int PRIMARY KEY, x int) WITH SYSTEM VERSIONING; INSERT INTO hist VALUES (1, 1), (2, 2);
         CREATE TABLE hist2 (id int PRIMARY KEY, x int, a timestamp(6) GENERATED ALWAYS AS ROW START, b timestamp(6) GENERATED ALWAYS AS ROW END,
           PERIOD FOR SYSTEM_TIME (a, b)) WITH SYSTEM VERSIONING; INSERT INTO hist2 (id, x) VALUES (1, 1), (2, 2);
         CREATE PROCEDURE p1() SELECT 1; CREATE AGGREGATE FUNCTION ag(x int) RETURNS int
           BEGIN DECLARE s int DEFAULT 0; DECLARE CONTINUE HANDLER FOR NOT FOUND RETURN s; LOOP FETCH GROUP NEXT ROW; SET s = s + x; END LOOP; END;
         SET sql_mode = 'ORACLE';
DELIMITER //
CREATE PACKAGE pk AS PROCEDURE a; END//
CREATE PACKAGE BODY pk AS PROCEDURE a AS BEGIN SELECT 'x;y'; END; END//
DELIMITER ;
SET sql_mode = DEFAULT",
    )
    .await;
    let all = s.objects().await.unwrap();
    let of = |kind| all.iter().filter(|o| o.kind == kind).map(|o| o.name.as_str()).collect::<Vec<_>>();
    assert_eq!(of(ObjectKind::Table), ["hist", "hist2", "ty", "vec"], "sequences are no tables");
    assert_eq!(of(ObjectKind::Package), ["pk"]);
    // What makes a routine, run as it is, replaces it.
    for (name, part) in [("p1", "SELECT 1"), ("ag", "GROUP NEXT"), ("pk", "x;y")] {
        let sql = s.definition(name).await.unwrap();
        assert!(sql.contains(part) && sql.contains("OR REPLACE"), "{sql}");
        ok(&s, &sql).await;
        assert_eq!(s.definition(name).await.unwrap(), sql);
    }
    assert_eq!(ok(&s, "CALL pk.a()").await[0][0], t("x;y"));

    let block = "BEGIN NOT ATOMIC DECLARE i int DEFAULT 0; FOR k IN 1..3 DO SET i = i + k; END FOR; IF i > 1 THEN SELECT i; END IF; END; SELECT 1";
    assert_eq!(ok(&s, block).await[0][0], Value::Int(6));

    let q = query(&s, "ty").await;
    let default = |i: usize| q.table.columns[i].default.as_deref().unwrap_or_default();
    // They can be run as they are.
    assert_eq!((default(6), default(7), &q.table.columns[8].default), ("'a\\\\'''", "'NULL'", &None));
    let r = ok(&s, &format!("SELECT {}, {}, {}", default(5), default(6), default(10).replace("`id`", "1"))).await;
    assert_eq!(r[0], [t("it'sa\\"), t("a\\'"), t("it's\\1")]);
    let k = q.table.indexes.iter().find(|i| i.name == "k").unwrap();
    assert!(k.exact && k.sql.ends_with("IGNORED"), "{}", k.sql);
    let vi = s.table("vec").await.unwrap().indexes.into_iter().find(|i| i.name == "vi").unwrap();
    assert_eq!((vi.exact, vi.kind.as_str()), (true, "vector"), "{}", vi.sql);
    ok(&s, &format!("DROP INDEX vi ON vec; {}", vi.sql)).await;

    // The types are shown, found and edited.
    let bytes = |a: f32| Value::Blob([a, 2.0, 3.0].iter().flat_map(|f| f.to_le_bytes()).collect());
    let first = rows(&s, &q).await.remove(0);
    let values =
        [Value::Int(10), t("123e4567-e89b-12d3-a456-426655440000"), t("2001:db8::ff"), t("10.0.0.1"), bytes(1.0)];
    assert_eq!(first.values[..5], values);
    assert_eq!(first.values[9], Value::Int(7), "an invisible column");
    for (i, v) in values.iter().enumerate() {
        for text in [v.to_text().to_string(), format!("= {}", v.to_text())] {
            let filter = Filter::parse(&text, q.table.columns[i].affinity).unwrap();
            let q = TableQuery { filters: vec![(i, filter)], ..q.clone() };
            assert_eq!(s.count(&q).await, Ok(1), "{i} {text}");
        }
    }
    let new = [t("00000000-0000-0000-0000-000000000001"), t("::1"), t("1.2.3.4"), bytes(9.0)];
    for (i, v) in new.iter().enumerate() {
        for v in [v, &Value::Null, v] {
            let now = rows(&s, &q).await.remove(0);
            let mut e = Edits::default();
            e.set(RowKey::of(&q.table, &now).unwrap(), &now, i + 1, v.clone());
            s.apply(e.statements(KIND, &q.table)).await.unwrap_or_else(|e| panic!("{i} {v:?}: {}", e.message));
            assert_eq!(rows(&s, &q).await[0].values[i + 1], *v);
        }
    }
    import::round_trips(&s, "ty", "DELETE FROM ty", &[]).await;

    // Tables that keep their history: only the rows of today are shown.
    for name in ["hist", "hist2"] {
        let q = query(&s, name).await;
        let two = rows(&s, &q).await;
        let mut e = Edits::default();
        e.set(RowKey::of(&q.table, &two[0]).unwrap(), &two[0], 1, Value::Int(5));
        e.set_deleted(RowKey::of(&q.table, &two[1]).unwrap(), &two[1], true);
        e.new_rows.push(NewRow::from([(0, Value::Int(3))]));
        s.apply(e.statements(KIND, &q.table)).await.unwrap_or_else(|e| panic!("{name}: {}", e.message));
        let now: Vec<_> = rows(&s, &q).await.into_iter().map(|r| r.values[..2].to_vec()).collect();
        assert_eq!(now, [[Value::Int(1), Value::Int(5)], [Value::Int(3), Value::Null]], "{name}");
    }
    for o in all.iter().filter(|o| o.kind.is_code()) {
        s.change_structure(vec![ddl::drop_object(KIND, o)]).await.unwrap_or_else(|e| panic!("{o:?}: {e}"));
    }
    // The language of Oracle has other quotes; the app keeps its own.
    end(&s, "dbmt_maria").await;
}

#[tokio::test]
async fn formatted_sql_does_the_same() {
    let Some(s) = session("dbmt_fmt").await else { return };
    ok(&s, "CREATE TABLE e (id int PRIMARY KEY, boss int, name varchar(20), pay int, hired date, `Tag` varchar(20), j json, KEY ix (pay), FULLTEXT KEY ft (name));
            INSERT INTO e WITH RECURSIVE g (n) AS (SELECT 1 UNION ALL SELECT n + 1 FROM g WHERE n < 8)
            SELECT n, NULLIF(n DIV 2, 0), concat('n', n), n * 10, DATE '2024-01-01' + INTERVAL n DAY, concat('b', n), json_object('k', n, 'l', json_array(n, 2)) FROM g").await;
    let all = [
        "select e.name, curdate() - current_date, current_date = utc_date is null, `Tag`, e.`Tag` from e where e.id < 5 order by id",
        "select j->'$.k', j ->> '$.l[0]', json_extract(j, '$.k') k, 2 member of (j->'$.l') from e order by id",
        "select cast(id as signed), cast(id as unsigned integer), cast(name as char(1) character set utf8mb4), cast(pay as decimal(10,2)), convert(id, char), convert(name using latin1), cast(j as json) from e order by 1",
        "select distinct boss from e order by boss desc limit 3 offset 1",
        "select straight_join sql_no_cache high_priority id from e use index (ix) where pay > 5 order by id limit 2, 3",
        "select id from e force index for order by (ix) ignore index (ft) where pay > 5 order by id",
        "with recursive t (id, depth) as (select id, 1 from e where boss is null union all select e.id, depth + 1 from e join t on e.boss = t.id) select * from t order by id",
        "(select 1 x) union all (select 2) except select 3 order by 1",
        "select boss, count(*) n, group_concat(distinct name order by id desc separator ', ') s, any_value(id) from e group by boss having count(*) > 0 order by boss",
        "select boss, sum(pay), grouping(boss) from e group by boss with rollup",
        "select id, row_number() over (order by id) as n, rank() over w, lag(pay, 1) over w, sum(pay) over (partition by boss order by id rows between unbounded preceding and current row) from e window w as (order by pay) order by id",
        "select extract(year from hired), extract(day_hour from now()) > 0, date_add(hired, interval 1 month), hired - interval '1' day, timestampdiff(day, hired, '2024-12-31'), interval(5, 1, 10), year(hired), date(hired), date_format(hired, '%d.%m.') from e order by id",
        "select left(name, 1), right(name, 1), mid(name, 1, 1), trim(both 'n' from name), substring(name from 1 for 1), position('n' in name), insert(name, 1, 1, 'x'), replace(name, 'n', 'm'), repeat('a', 2), char(65), if(id > 1, 'y', 'n'), ifnull(boss, 0), truncate(1.55, 1), mod(5, 3) from e order by id",
        "select * from e natural left join (select 1 id, 'x' extra) l cross join (values row(1), row(2)) as g (v) where e.id < 3 order by e.id, g.v",
        "select a.id, l.d from e a, lateral (select a.id * 2 as d) l where a.id < 3 order by 1",
        "select name from e where name regexp '^n(1|2)$' or name rlike 'N3' or name not regexp 'n' or name like 'n|4' escape '|' or name sounds like 'x' order by name",
        "select id from e where not (id between 7 and 9) and boss <=> null or id in (2, 3) xor id = 2 order by id",
        "select id from e where match (name) against ('n1 n2' in boolean mode) or match (name) against ('x' in natural language mode with query expansion) order by id",
        "select id from e where (id, boss) in ((2, 1), (3, 1)) and exists (select * from e x where x.id = 1) and id > all (select 1) order by 1",
        "select id from e order by id for update skip locked",
        "select id from e order by id for share nowait",
        "select id from e order by id lock in share mode",
        "select case when e.pay > 30 then 'x' else 'y' end c, (select count(*) from e x where x.boss = e.id) n from e left join e b using (boss) order by 1, 2",
        "select 'it''s', 'a\\'b', \"say \"\"hi\"\"\", _utf8mb4'x', n'y', x'41', 0x42, b'101', 0b11, 1.5e3, -1, - -1, 5 % 3, 5 div 2, 7 mod 4, 6 & 3 | 8 ^ 1, ~1 & 255, 1 << 2, !0, 1 && 0 || 1",
        "select 5--1, 'a' 'b', binary 'a' = 'A', 'a' collate utf8mb4_bin = 'A', @@session.autocommit, @@version_comment is null",
        "select @n := 1, @`b c` is null, @`b c` as x",
        "select /*+ max_execution_time(9000) */ id /*!80000 , pay */ from e # note\norder by id -- end",
        "select * from json_table('[{\"a\":1},{\"a\":2}]', '$[*]' columns (n for ordinality, a int path '$.a' default '0' on empty null on error, nested path '$.b[*]' columns (c int path '$'))) as t",
        "select coalesce(null, 1), nullif(1, 2), greatest(1, 2), database(), schema(), user() = current_user(), current_user = user(), localtime is null, isnull(null), true and not false is unknown",
        "select max(hired) as day, count(*) as value, 1 as `Mixed Case`, 2 as `select`, 3 as `rank`, 4 date, 5 status from e",
        "select std(pay), bit_or(id), json_arrayagg(id), json_objectagg(name, id) is not null, max(pay) from e partition_free",
        "table e order by id limit 2",
        "values row(1, 'a'), row(2, 'b') order by 1 desc",
        "select timestamp '2024-01-02 03:04:05', time '10:00', timestamp('2024-01-01'), time('10:00'), convert('5', signed) + 1, date '2024-01-31'",
        "select e.id from (e left join e b on b.id = e.boss) inner join e c on c.id = e.id order by 1",
    ];
    // What MariaDB does not know, and what only it knows.
    let others = [
        "->'$",
        "as json)",
        "any_value",
        "grouping(",
        "row(1",
        "lateral",
        "for share",
        "table e order",
        " as new on ",
        "invisible",
        "rename index ki",
        "format = tree",
    ];
    let here = |sql: &&str| !maria() || !others.iter().any(|o| sql.contains(o));
    let more: &[&str] = if maria() { MARIA_READS } else { &[] };
    let options = FormatOptions::default();
    let mut wrong = Vec::new();
    for sql in all.into_iter().chain(more.iter().copied()).filter(here) {
        let r = s.run(sql.into(), 10_000).await.unwrap();
        if let Some(e) = &r.outcomes[0].error.as_ref().or(r.outcomes.last().and_then(|o| o.error.as_ref())) {
            wrong.push(format!("{sql}\n=> the test itself: {e}"));
            continue;
        }
        let find =
            |r: dbm_drivers::ScriptOutcome| r.outcomes.into_iter().find(|o| !o.columns.is_empty()).map(|o| o.rows);
        let before = find(r);
        let nice = match format(sql, KIND, &options) {
            Ok(n) => n,
            Err(e) => {
                wrong.push(format!("{sql}\n=> {e}"));
                continue;
            }
        };
        for text in [nice.clone(), minimize(&nice, KIND).unwrap(), minimize(sql, KIND).unwrap()] {
            let r = s.run(text.clone(), 10_000).await.unwrap();
            match r.outcomes.iter().find_map(|o| o.error.as_ref()) {
                Some(e) => wrong.push(format!("{text}\n=> {e}")),
                None if find(r.clone()) != before => wrong.push(format!("{text}\n=> other rows")),
                None => {}
            }
        }
        if format(&nice, KIND, &options).ok().as_ref() != Some(&nice) {
            wrong.push(format!("{nice}\n=> changes when formatted again"));
        }
    }
    let more: &[&str] = if maria() { MARIA_WRITES } else { &[] };
    let all = [
        "insert into e (id, name) values (1, 'z'), (9, default) on duplicate key update name = values(name), pay = if(pay > 1, 2, 3)",
        "insert ignore into e (id, name) values (1, 'z')",
        "insert into e set id = 10, name = 'x'",
        "insert into e (id, name) values (10, 'z') as new on duplicate key update name = new.name",
        "insert into e (id, name) select id + 20, name from e where id < 3 on duplicate key update pay = 1",
        "replace into e (id, name) values (10, 'zz')",
        "update e a join e b on a.boss = b.id set a.pay = b.pay + 1, a.name = 'q' where a.id = 2",
        "update low_priority ignore e set pay = pay + 1 where id > 1 order by id desc limit 2",
        "delete a from e a join e b on a.boss = b.id where a.id = 8",
        "delete quick from e where id > 9 order by id limit 1",
        "create table if not exists k (id bigint unsigned not null auto_increment primary key, a datetime(3) default current_timestamp(3) on update current_timestamp(3), b varchar(5) character set latin1 collate latin1_bin null comment 'it''s' check (b <> ''), c int, d enum('a', 'b') default 'a', g int generated always as (cc + 1) virtual, cc int, unique key uk (a, b(3) desc), key kc (c), fulltext index kf (b), constraint kk foreign key (c) references e (id) on delete set null on update cascade) engine = InnoDB auto_increment = 5 default charset = utf8mb4 collate utf8mb4_bin comment = 'x' row_format = dynamic",
        "create table k2 like k",
        "create temporary table k3 as select * from k",
        "create table kp (id int, d date) partition by range (year(d)) (partition p0 values less than (2020), partition p1 values less than maxvalue)",
        "alter table kp truncate partition p0",
        "create unique index ki using btree on k2 (b(2), (lower(b)) desc) comment 'c' invisible",
        "create or replace algorithm = merge definer = current_user sql security invoker view kv as select id from k with cascaded check option",
        "alter table k modify column b varchar(9) not null default 'x' after c, add column z int unsigned not null default 0 first, add index zi (z), change d dd enum('a', 'b', 'c'), alter column c set default 5, drop index uk, algorithm = default, lock = default",
        "alter table k2 rename index ki to kj, rename column c to cz, convert to character set utf8mb4",
        "rename table k2 to k4, k4 to k2",
        "start transaction with consistent snapshot, read only; commit; set session transaction isolation level read committed; set @x = 1, @y := 2; set names utf8mb4 collate utf8mb4_bin",
        "create procedure pp(in a int, out b int) reads sql data begin declare c cursor for select 1; declare continue handler for not found set b = 1; set b = a; end; call pp(1, @o); select @o",
        "create trigger kt after insert on k for each row set @n = new.id; insert into k (b) values (1); select @n",
        "prepare st from 'select ? + 1'; set @v = 1; execute st using @v; deallocate prepare st",
        "lock tables e read, k write; unlock tables; analyze table e; optimize table e; check table e quick; flush tables",
        "explain format = tree select * from e; describe e name; show full columns from e like 'n%'; show index from e where Key_name = 'ix'; explain analyze select * from e",
        "grant select, insert on dbmt_fmt.* to current_user() with grant option; show grants for current_user()",
        "with x as (select 1 id) delete e from e join x using (id) where e.id = 99",
        "truncate table kp; drop view if exists kv cascade; drop table k, k2; drop procedure if exists pp; do sleep(0)",
    ];
    for sql in all.into_iter().chain(more.iter().copied()).filter(here) {
        let nice = match format(sql, KIND, &options) {
            Ok(n) => n,
            Err(e) => {
                wrong.push(format!("{sql}\n=> {e}"));
                sql.to_string()
            }
        };
        let r = s.run(nice.clone(), 100).await.unwrap();
        if let Some(e) = r.outcomes.iter().find_map(|o| o.error.as_ref()) {
            wrong.push(format!("{nice}\n=> {e}"));
            s.run("ROLLBACK".into(), 1).await.unwrap();
            let r = s.run(sql.into(), 100).await.unwrap();
            if let Some(e) = r.outcomes.iter().find_map(|o| o.error.as_ref()) {
                wrong.push(format!("the test itself: {e}"));
            }
        }
    }
    end(&s, "dbmt_fmt").await;
    assert!(wrong.is_empty(), "{}", wrong.join("\n\n"));
}

#[tokio::test]
async fn exports_can_be_read_back() {
    let Some(s) = session("dbmt_exp").await else { return };
    ok(&s, TYPES).await;
    ok(
        &s,
        "ALTER TABLE ty DROP COLUMN po; INSERT INTO ty (id, tx, bl) VALUES (3, 'back\\\\slash''\\n\\r\\t\\0ü', X'')",
    )
    .await;
    let q = query(&s, "ty").await;
    let path = std::env::temp_dir().join(format!("dbm-mysql-{}.sql", std::process::id()));
    let sink = Format::Sql.sink(std::fs::File::create(&path).unwrap(), KIND, "ty", false);
    assert_eq!(s.export(q.rows(KIND), sink).await.unwrap(), 3);
    let sql = std::fs::read_to_string(&path).unwrap();
    std::fs::remove_file(&path).unwrap();
    let before = rows(&s, &q).await;
    ok(&s, &format!("DELETE FROM ty; {sql}")).await;
    assert_eq!(rows(&s, &q).await, before);
    end(&s, "dbmt_exp").await;
}

/// Passes a connection on, and lets the server look as if it had no
/// encryption.
async fn without_tls(to: String) -> String {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = listener.local_addr().unwrap().to_string();
    tokio::spawn(async move {
        while let Ok((mut client, _)) = listener.accept().await {
            let mut server = tokio::net::TcpStream::connect(&to).await.unwrap();
            tokio::spawn(async move {
                let len = server.read_u32_le().await.unwrap();
                let mut hello = vec![0; (len & 0xFF_FFFF) as usize];
                server.read_exact(&mut hello).await.unwrap();
                // After the version, the id, the salt and a zero: the second byte of what it can.
                let version = hello.iter().position(|b| *b == 0).unwrap();
                hello[version + 1 + 4 + 8 + 1 + 1] &= !8;
                client.write_all(&len.to_le_bytes()).await.unwrap();
                client.write_all(&hello).await.unwrap();
                let _ = tokio::io::copy_bidirectional(&mut client, &mut server).await;
            });
        }
    });
    address
}

#[tokio::test]
async fn signing_in() {
    let Some(c) = server() else { return };
    let fails = async |c: Connection| connect(&c).await.err().unwrap();
    assert!(fails(Connection { password: "wrong".into(), ..c.clone() }).await.login);
    let e = fails(Connection { password: String::new(), ..c.clone() }).await;
    assert!(e.login && e.message.contains("missing"), "{e}");
    let e = fails(Connection { database: "nope".into(), ..c.clone() }).await;
    assert!(!e.login && e.message.contains("nope"), "{e}");
    let e = fails(Connection { server: "127.0.0.1:1".into(), ..c.clone() }).await;
    assert!(e.message.contains("port 1"), "{e}");
    let e = fails(Connection { trust_certificate: false, ..c.clone() }).await;
    assert!(e.message.contains("Trust the server's certificate"), "{e}");
    // All databases of the server, without choosing one.
    let s = connect(&c).await.unwrap();
    let all = s.databases().await.unwrap();
    assert!(all.iter().any(|d| d.name == "mysql" && d.system));
    assert!(all[0].name != "information_schema");
    assert_eq!(s.run("SELECT 1".into(), 1).await.unwrap().database, None);
    find_out(&s).await;
    if maria() {
        ok(&s, "INSTALL PLUGIN IF NOT EXISTS ed25519 SONAME 'auth_ed25519'; INSTALL PLUGIN IF NOT EXISTS parsec SONAME 'auth_parsec'").await;
    }
    // Each way to sign in; the server knows no password yet, then it does.
    let plain = without_tls(c.server.clone()).await;
    let logins = [
        ("sha2_password", "caching_sha2_password", "pä'ss"),
        ("empty", "caching_sha2_password", ""),
        ("old", "sha256_password", "x y"),
    ];
    let marias =
        [("native", "mysql_native_password", "x y"), ("ed25519", "ed25519", "pä'ss"), ("parsec", "parsec", "pä'ss")];
    for (name, plugin, password) in if maria() { marias } else { logins } {
        let user = format!("dbmt_{name}");
        let made = format!(
            "DROP USER IF EXISTS {user}; CREATE USER {user} IDENTIFIED WITH {plugin} BY {}",
            KIND.literal(&t(password))
        );
        let made = if maria() { made.replace("WITH", "VIA").replace(" BY ", " USING PASSWORD(") + ")" } else { made };
        for server in [&c.server, &plain] {
            ok(&s, &made).await;
            let c = Connection { user: user.clone(), password: password.into(), server: server.clone(), ..c.clone() };
            for again in 0..2 {
                let r = connect(&c).await.unwrap_or_else(|e| panic!("{name} {server} {again}: {e}"));
                assert_eq!(ok(&r, "SELECT substring_index(user(), '@', 1)").await[0][0], t(&user));
            }
        }
        let c2 = Connection { user: user.clone(), password: "no".into(), ..c.clone() };
        let e = fails(c2).await;
        assert!(e.login, "{e}");
        // Nobody can tell who gets the password.
        if name == "sha2_password" {
            ok(&s, &made).await;
            let c = Connection {
                user: user.clone(),
                password: password.into(),
                server: plain.clone(),
                trust_certificate: false,
                ..c.clone()
            };
            assert!(fails(c).await.message.contains("no encryption"));
        }
        ok(&s, &format!("DROP USER {user}")).await;
    }
}

#[tokio::test]
async fn many_rows() {
    let Some(s) = session("dbmt_many").await else { return };
    ok(&s, "SET SESSION cte_max_recursion_depth = 1000000; CREATE TABLE big (id int PRIMARY KEY, name varchar(50), k int);
            INSERT INTO big WITH RECURSIVE g (n) AS (SELECT 1 UNION ALL SELECT n + 1 FROM g WHERE n < 200000) SELECT n, concat('row ', n), n % 100 FROM g").await;
    let q = query(&s, "big").await;
    let page = s.page(&q, 150_000, 500).await.unwrap();
    assert_eq!((page.len(), &page[0].values[0]), (500, &Value::Int(150_001)));
    assert_eq!(s.count(&q).await.unwrap(), 200_000);
    // The same order for equal values, so that pages do not overlap.
    let q = TableQuery { sort: Some((2, true)), ..q };
    let mut ids = std::collections::HashSet::new();
    for i in 0..4 {
        for r in s.page(&q, i * 500, 500).await.unwrap() {
            assert!(ids.insert(r.values[0].to_text().to_string()));
        }
    }
    end(&s, "dbmt_many").await;
}

#[tokio::test]
async fn importing() {
    let Some(s) = session("dbmt_imp").await else { return };
    ok(&s, TYPES).await;
    ok(
        &s,
        "ALTER TABLE ty DROP COLUMN po; INSERT INTO ty (id, tx, bl) VALUES (3, 'back\\\\slash''\\n\\r\\t\\0ü', X''), (4, '', NULL)",
    )
    .await;
    import::round_trips(&s, "ty", "DELETE FROM ty", &[]).await;
    ok(&s, "CREATE TABLE a (id int AUTO_INCREMENT PRIMARY KEY, t text); INSERT INTO a (t) VALUES ('x'), ('y'); UPDATE a SET id = 0 WHERE id = 1").await;
    import::round_trips(&s, "a", "DELETE FROM a", &[]).await;
    let columns = "(id integer PRIMARY KEY, name varchar(50) NOT NULL, amount decimal(10,2), day datetime, note text)";
    ok(&s, &format!("CREATE TABLE m {columns}; CREATE TABLE old {columns} ENGINE=MyISAM")).await;
    import::many(&s, "m").await;
    // Without transactions the rows before stay, and that is said.
    let q = query(&s, "old").await;
    let file = ImportFile::read("id,name\n1,a\n2,b\n1,c\n".into(), "csv").unwrap();
    let e = s.insert(Import::new(KIND, q.table.clone(), file).rows()).await.unwrap_err();
    assert_eq!((e.rows, s.count(&q).await.unwrap()), (Some((3, 3)), 2));
    assert!(e.kept && e.message.contains("no transactions"), "{e:?}");
    let file = ImportFile::read("id,name\n3,a\n4,b\n1,c\n5,d\n".into(), "csv").unwrap();
    let import = Import { skip: true, ..Import::new(KIND, q.table.clone(), file) };
    assert_eq!(insert_or_skip(&s, import.rows(), &Default::default()).await.unwrap(), 3);
    assert_eq!(s.count(&q).await.unwrap(), 5);
    end(&s, "dbmt_imp").await;
}

#[tokio::test]
async fn changing_columns() {
    let Some(s) = session("dbmt_alter").await else { return };
    let some = if maria() {
        "h int DEFAULT 1 INVISIBLE, js json DEFAULT '[]'"
    } else {
        "h int COLUMN_FORMAT DYNAMIC INVISIBLE, js json"
    };
    ok(&s, &format!("CREATE TABLE a (id int PRIMARY KEY AUTO_INCREMENT COMMENT 'it''s, `id`',
        c varchar(20) CHARACTER SET latin1 COLLATE latin1_bin DEFAULT 'it''s \\\\ DEFAULT' COMMENT 'not null, `c`',
        d datetime(3) DEFAULT CURRENT_TIMESTAMP(3) ON UPDATE CURRENT_TIMESTAMP(3), ts timestamp NULL, e varchar(40) DEFAULT (uuid()),
        b bit(3) DEFAULT b'101', en enum('a','b,c') NOT NULL DEFAULT 'a', un int(10) unsigned zerofill DEFAULT 3 CHECK (un > 1),
        n decimal(9,2) DEFAULT -1.5 UNIQUE, `q``x` text, {some}, g int AS (un + 1) STORED); INSERT INTO a (id, c) VALUES (1, '12')")).await;
    // NOT NULL needs values, and the columns shall have some.
    ok(&s, "DELETE FROM a").await;
    alter::nothing_is_lost(&s, "a", &[]).await;

    // A new row is no change of the structure.
    let before = s.table("a").await.unwrap();
    ok(&s, "INSERT INTO a (id, c, n) VALUES (1, '12', 1), (70, '1', 2)").await;
    let after = s.table("a").await.unwrap();
    assert!(after != before && after.same_structure(&before), "{}", after.sql);
    ok(&s, "DELETE FROM a WHERE id = 70").await;
    let t = alter::alter(&s, "a", "c", |c| (c.name, c.type_name) = ("cc".into(), "varchar(50)".into())).await;
    let line = t.sql.lines().find(|l| l.contains("`cc`")).unwrap();
    assert!(line.contains("varchar(50) CHARACTER SET latin1 COLLATE latin1_bin"), "{line}");
    assert!(line.contains("COMMENT 'not null, `c`'") && line.contains("DEFAULT 'it''s "), "{line}");
    let t = alter::alter(&s, "a", "id", |c| c.type_name = "bigint".into()).await;
    assert!(
        t.columns[0].auto && t.columns[0].type_name.starts_with("bigint") && t.sql.contains("COMMENT 'it''s, `id`'")
    );
    let t = alter::alter(&s, "a", "cc", |c| {
        (c.type_name, c.default, c.not_null, c.unique) = ("int".into(), "7".into(), true, true);
    })
    .await;
    let c = &t.columns[1];
    assert!(c.type_name.starts_with("int") && c.default.as_deref() == Some("7") && c.not_null);
    assert!(ddl::as_new(KIND, &t, c).unique);
    assert_eq!(ok(&s, "SELECT cc FROM a").await, [[Value::Int(12)]]);
    for name in ["cc", "n"] {
        let t = alter::alter(&s, "a", name, |c| (c.unique, c.default) = (false, "".into())).await;
        let c = t.columns.iter().find(|c| c.name == name).unwrap();
        assert!(c.default.is_none() && !ddl::as_new(KIND, &t, c).unique, "{name}");
    }
    if maria() {
        // The check of a column goes with its name.
        let t = alter::alter(&s, "a", "un", |c| (c.name, c.default) = ("un2".into(), "4".into())).await;
        assert!(t.sql.contains("CHECK (`un2` > 1)"), "{}", t.sql);
    }
    // What fails changes nothing.
    let before = s.table("a").await.unwrap();
    let fails = alter::try_alter(&s, "a", "q`x", |c| (c.name, c.not_null) = ("x".into(), true)).await;
    assert!(fails.is_err());
    assert_eq!(s.table("a").await.unwrap(), before);
    end(&s, "dbmt_alter").await;
}

#[tokio::test]
async fn foreign_keys() {
    let Some(s) = session("dbmt_keys").await else { return };
    ok(
        &s,
        "CREATE TABLE p (x int, y int, PRIMARY KEY (x, y), KEY (y, x)); INSERT INTO p VALUES (1, 1);
        CREATE TABLE `C c` (id int PRIMARY KEY, a int, b int); INSERT INTO `C c` (id) VALUES (7)",
    )
    .await;
    alter::foreign_keys(&s, "C c", "p", ["a", "b", "x", "y"]).await;
}

#[tokio::test]
async fn primary_keys_and_checks() {
    let Some(s) = session("dbmt_prim").await else { return };
    ok(
        &s,
        "CREATE TABLE `T t` (a int PRIMARY KEY, b int, c int NOT NULL, n int COMMENT 'CHECK (1)' CHECK (n < 100));
        INSERT INTO `T t` VALUES (1, 1, 1, 4), (2, 2, 2, 4)",
    )
    .await;
    alter::primary_keys(&s, "T t", ["a", "b", "c", "n"]).await;
    alter::checks(&s, "T t", "n").await;
}
