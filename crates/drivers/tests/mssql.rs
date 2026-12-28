//! Against a real SQL Server. `DB_MANAGER_TEST_MSSQL` is `server|user|password`;
//! without it these tests do nothing. They work in the database
//! `db_manager_test`, which they create, and touch no other.

mod alter;
mod import;

use dbm_core::ddl;
use dbm_core::edits::{Edits, NewRow, Origin, Row, RowKey};
use dbm_core::export::Format;
use dbm_core::filter::Filter;
use dbm_core::import::{Import, ImportFile};
use dbm_core::query::TableQuery;
use dbm_core::schema::{Identity, ObjectKind};
use dbm_core::sql::format::{FormatOptions, format};
use dbm_core::sql::minimize::minimize;
use dbm_core::value::Affinity;
use dbm_core::{Connection, DbKind, Value};
use dbm_drivers::{Session, connect, insert_or_skip};
use std::cell::RefCell;
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use std::time::{Duration, Instant};

const KIND: DbKind = DbKind::SqlServer;
const DATABASE: &str = "db_manager_test";

fn server() -> Option<Connection> {
    let all = std::env::var("DB_MANAGER_TEST_MSSQL").ok()?;
    let mut parts = all.splitn(3, '|').map(String::from);
    Some(Connection {
        kind: KIND,
        server: parts.next()?,
        user: parts.next()?,
        password: parts.next()?,
        trust_certificate: true,
        ..Default::default()
    })
}

/// The tests take turns: SQL Server ends one of two that change and read the
/// structure of the same database at once (deadlock). The turn ends with the
/// thread, which is the test's own.
fn take_turn() {
    static ONE: Mutex<()> = Mutex::new(());
    thread_local!(static TURN: RefCell<Option<MutexGuard<'static, ()>>> = const { RefCell::new(None) });
    TURN.with_borrow_mut(|turn| {
        // A test that failed is no reason for the others to fail.
        turn.get_or_insert_with(|| ONE.lock().unwrap_or_else(PoisonError::into_inner));
    });
}

/// A session with an empty schema of its own.
async fn session(schema: &str) -> Option<Arc<dyn Session>> {
    static ONCE: tokio::sync::Mutex<bool> = tokio::sync::Mutex::const_new(false);
    let c = server()?;
    take_turn();
    {
        let mut made = ONCE.lock().await;
        if !*made {
            ok(&connect(&c).await.unwrap(), &format!("IF DB_ID('{DATABASE}') IS NULL CREATE DATABASE {DATABASE}"))
                .await;
            *made = true;
        }
    }
    let s = connect(&Connection { database: DATABASE.into(), ..c }).await.unwrap();
    ok(
        &s,
        &format!(
            "DECLARE @s nvarchar(max) = N'';
             SELECT @s += 'ALTER TABLE ' + QUOTENAME('{schema}') + '.' + QUOTENAME(OBJECT_NAME(parent_object_id)) + ' DROP CONSTRAINT ' + QUOTENAME(name) + ';'
             FROM sys.foreign_keys WHERE schema_id = SCHEMA_ID('{schema}');
             SELECT @s += 'DROP VIEW ' + QUOTENAME('{schema}') + '.' + QUOTENAME(name) + ';'
             FROM sys.objects WHERE schema_id = SCHEMA_ID('{schema}') AND type = 'V';
             SELECT @s += 'DROP ' + CASE type WHEN 'P' THEN 'PROCEDURE ' ELSE 'TABLE ' END + QUOTENAME('{schema}') + '.' + QUOTENAME(name) + ';'
             FROM sys.objects WHERE schema_id = SCHEMA_ID('{schema}') AND type IN ('U', 'P');
             EXEC (@s);
             IF SCHEMA_ID('{schema}') IS NULL EXEC ('CREATE SCHEMA {schema}');"
        ),
    )
    .await;
    Some(s)
}

/// Runs SQL that must work; the rows of its first result.
async fn ok(s: &Arc<dyn Session>, sql: &str) -> Vec<Vec<Value>> {
    let r = s.run(sql.into(), 10_000).await.unwrap();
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

fn text(row: &[Value]) -> String {
    row.iter().map(|v| if v.is_null() { "NULL".into() } else { v.to_text().into_owned() }).collect::<Vec<_>>().join("|")
}

const TYPES: &str = "CREATE TABLE ty.[all types] (
    id int IDENTITY(1,1) NOT NULL CONSTRAINT pk_types PRIMARY KEY, a bit, b tinyint, c smallint, d bigint,
    e decimal(38,10), f numeric(10,2), g money, h smallmoney, i float, j real,
    k date, l time(3), m datetime, n datetime2, o smalldatetime, p datetimeoffset(2),
    q char(5), r varchar(20), s varchar(max), t nvarchar(20), u nvarchar(max), v text, w ntext,
    x binary(3), y varbinary(max), z image, aa uniqueidentifier, ab xml, ac sql_variant, ad hierarchyid,
    ae geography, af rowversion, ag AS (b + 1), ah nchar(3) NOT NULL DEFAULT N'ü')";

const VALUES: &str = "INSERT INTO ty.[all types] (a, b, c, d, e, f, g, h, i, j, k, l, m, n, o, p, q, r, s, t, u, v, w, x, y, z, aa, ab, ac, ad, ae)
    VALUES (1, 255, -32768, 9223372036854775807, 1234567890123456789012345678.0123456789, -0.05, -922337203685477.5808, 1.5,
    0.1, 0.1, '0001-01-01', '23:59:59.999', '1753-01-01 00:00:00.003', '9999-12-31 23:59:59.9999999', '2024-02-29 12:34',
    '2024-01-01 00:30:00.25 +02:00', 'ab', 'x', 'long', N'日本 😀', N'ü', 'old', N'öld', 0x010203, 0xFF, 0x00,
    '6F9619FF-8B86-D011-B42D-00C04FC964FF', N'<a>ü</a>', 5, '/1/2/', geography::Point(47.6, -122.3, 4326))";

#[tokio::test]
async fn every_type_is_read_changed_and_deleted() {
    let Some(s) = session("ty").await else { return };
    ok(&s, &format!("{TYPES}\nGO\n{VALUES}\nGO\nINSERT INTO ty.[all types] DEFAULT VALUES")).await;
    let q = query(&s, "ty.all types").await;
    let read = rows(&s, &q).await;
    let first = &read[0];
    let get = |n: &str| {
        let i = q.table.columns.iter().position(|c| c.name == n).unwrap();
        first.values[i].to_text().into_owned()
    };
    for (column, expected) in [
        ("a", "1"),
        ("d", "9223372036854775807"),
        ("e", "1234567890123456789012345678.0123456789"),
        ("f", "-0.05"),
        ("g", "-922337203685477.5808"),
        ("h", "1.5000"),
        ("i", "0.1"),
        ("j", "0.1"),
        ("k", "0001-01-01"),
        ("l", "23:59:59.999"),
        ("m", "1753-01-01 00:00:00.003"),
        ("n", "9999-12-31 23:59:59.9999999"),
        ("o", "2024-02-29 12:34:00"),
        ("p", "2024-01-01 00:30:00.25 +02:00"),
        ("q", "ab   "),
        ("t", "日本 😀"),
        ("v", "old"),
        ("w", "öld"),
        ("x", "0x010203"),
        ("aa", "6F9619FF-8B86-D011-B42D-00C04FC964FF"),
        ("ab", "<a>ü</a>"),
        ("ac", "5"),
        ("ad", "/1/2/"),
        ("ae", "POINT (-122.3 47.6)"),
        ("ag", "256"),
        ("ah", "ü  "),
    ] {
        assert_eq!(get(column), expected, "{column}");
    }
    // Every value written back as typed text into the second, empty row.
    let mut e = Edits::default();
    let second = &read[1];
    let key = RowKey::of(&q.table, second).unwrap();
    for (i, c) in q.table.columns.iter().enumerate().filter(|(_, c)| !c.generated && c.name != "ad") {
        e.set(key.clone(), second, i, Value::parse(&first.values[i].to_text(), c.affinity, None));
    }
    s.apply(e.statements(KIND, &q.table)).await.unwrap_or_else(|e| panic!("{}", e.message));
    let read = rows(&s, &q).await;
    for (i, c) in q.table.columns.iter().enumerate().filter(|(_, c)| !c.generated && c.name != "ad") {
        assert_eq!(read[0].values[i], read[1].values[i], "{} after writing", c.name);
    }
    // Changing each value checks the old one: every comparison must work.
    let mut e = Edits::default();
    let key = RowKey::of(&q.table, &read[1]).unwrap();
    for (i, _) in q.table.columns.iter().enumerate().filter(|(_, c)| !c.generated && !c.not_null) {
        if !read[1].values[i].is_null() {
            e.set(key.clone(), &read[1], i, Value::Null);
        }
    }
    s.apply(e.statements(KIND, &q.table)).await.unwrap_or_else(|e| panic!("{}", e.message));
    // Deleting compares all columns, computed ones too.
    let mut e = Edits::default();
    for r in rows(&s, &q).await {
        e.set_deleted(RowKey::of(&q.table, &r).unwrap(), &r, true);
    }
    s.apply(e.statements(KIND, &q.table)).await.unwrap_or_else(|e| panic!("{}", e.message));
    assert_eq!(s.count(&q).await.unwrap(), 0);
}

#[tokio::test]
async fn the_described_table_can_be_made_again() {
    let Some(s) = session("st").await else { return };
    ok(
        &s,
        "CREATE TABLE st.parent (a int NOT NULL, b varchar(10) NOT NULL, CONSTRAINT pk_parent PRIMARY KEY (b, a DESC));
         CREATE TABLE st.[odd.na]]me] (
            id bigint IDENTITY(100,5) NOT NULL PRIMARY KEY NONCLUSTERED, a int NULL, b varchar(10) NULL DEFAULT ('x'),
            n decimal(9,3) NOT NULL CHECK (n > 0), twice AS (n * 2) PERSISTED, u nvarchar(30) NOT NULL UNIQUE,
            CONSTRAINT fk_parent FOREIGN KEY (b, a) REFERENCES st.parent (b, a) ON DELETE CASCADE);
         CREATE UNIQUE INDEX ix ON st.[odd.na]]me] (n DESC, a) INCLUDE (u) WHERE a IS NOT NULL;
         GO
         CREATE TRIGGER st.tr ON st.[odd.na]]me] AFTER UPDATE AS SELECT 1 AS from_trigger
         GO
         CREATE VIEW st.v AS SELECT id FROM st.[odd.na]]me]
         GO
         CREATE PROCEDURE st.p AS SELECT 1"
            .replace("\n         GO", "\nGO")
            .as_str(),
    )
    .await;
    let name = "[st].[odd.na]]me]";
    let t = s.table(name).await.unwrap();
    assert_eq!(t.full_name(), name);
    assert_eq!(t.identity, Identity::Key(vec![0]));
    assert_eq!(t.columns.iter().filter(|c| c.generated).map(|c| c.name.as_str()).collect::<Vec<_>>(), ["id", "twice"]);
    assert_eq!(t.foreign_keys[0].columns, ["b", "a"]);
    assert_eq!((t.foreign_keys[0].table.as_str(), t.foreign_keys[0].on_delete.as_str()), ("st.parent", "CASCADE"));
    assert_eq!(t.triggers.len(), 1);
    assert_eq!(s.referenced_by("st.parent").await.unwrap(), [name]);
    let ix = t.indexes.iter().find(|i| i.name == "ix").unwrap();
    assert_eq!((ix.columns.clone(), ix.automatic, ix.unique), (vec!["n".to_string(), "a".into()], false, true));
    let parent = s.table("st.parent").await.unwrap();
    assert_eq!(parent.identity, Identity::Key(vec![1, 0]));

    let objects = s.objects().await.unwrap();
    let mine: Vec<_> = objects.iter().filter(|o| o.full_name().contains("st") || o.parent == name).collect();
    for (kind, n) in
        [(ObjectKind::View, "v"), (ObjectKind::Procedure, "p"), (ObjectKind::Index, "ix"), (ObjectKind::Trigger, "tr")]
    {
        assert!(mine.iter().any(|o| o.kind == kind && o.name == n), "{n}");
    }
    let of_table: Vec<_> = mine.iter().filter(|o| o.kind == ObjectKind::Index && o.parent == name).collect();
    assert_eq!(of_table.len(), t.indexes.len());
    let find = |detail: &str| of_table.iter().find(|o| o.detail.starts_with(detail)).unwrap();
    assert!(find("primary key").automatic);
    assert_eq!((find("unique").name.as_str(), find("unique").automatic), ("ix", false));
    assert!(s.definition("st.p").await.unwrap().contains("CREATE PROCEDURE st.p"));

    // The same SQL makes the same table.
    let index = ix.sql.clone();
    ok(&s, &format!("DROP VIEW st.v; DROP TABLE {name}")).await;
    s.change_structure(vec![t.sql.clone(), index]).await.unwrap_or_else(|e| panic!("{e}\n{}", t.sql));
    let again = s.table(name).await.unwrap();
    assert_eq!((again.sql, again.indexes.len()), (t.sql, t.indexes.len()));
}

#[tokio::test]
async fn conflicts_change_nothing() {
    let Some(s) = session("cf").await else { return };
    ok(
        &s,
        "CREATE TABLE cf.t (k varchar(10) PRIMARY KEY, a nvarchar(20), b int NOT NULL);
         INSERT INTO cf.t VALUES ('a', 'x', 1), ('b', 'y', 2);\nGO
         CREATE TRIGGER cf.tr ON cf.t AFTER INSERT, UPDATE AS UPDATE cf.t SET b = b WHERE 1 = 1",
    )
    .await;
    let q = query(&s, "cf.t").await;
    let read = rows(&s, &q).await;
    let key = |i: usize| RowKey::of(&q.table, &read[i]).unwrap();
    let mut e = Edits::default();
    e.set(key(0), &read[0], 2, Value::Int(5));
    e.set(key(1), &read[1], 1, Value::text("mine"));
    // Someone else changes only the case.
    ok(&s, "UPDATE cf.t SET a = 'Y' WHERE k = 'b'").await;
    let err = s.apply(e.statements(KIND, &q.table)).await.unwrap_err();
    assert_eq!((err.conflict, err.origin), (true, Some(Origin::Row(key(1)))));
    assert_eq!(rows(&s, &q).await[0].values[2], Value::Int(1), "rolled back");

    let mut e = Edits::default();
    e.new_rows.push(NewRow::from([(0, Value::text("c")), (2, Value::Int(3))]));
    e.new_rows.push(NewRow::from([(0, Value::text("d"))]));
    let err = s.apply(e.statements(KIND, &q.table)).await.unwrap_err();
    assert_eq!((err.origin, err.conflict), (Some(Origin::New(1)), false));
    assert!(err.message.contains("NULL"), "{}", err.message);
    assert_eq!(s.count(&q).await.unwrap(), 2);
    // The connection is fine afterwards, and triggers do not disturb the count.
    e.new_rows.pop();
    s.apply(e.statements(KIND, &q.table)).await.unwrap();
    assert_eq!(s.count(&q).await.unwrap(), 3);
}

#[tokio::test]
async fn pages_filters_and_long_values() {
    let Some(s) = session("pg").await else { return };
    ok(
        &s,
        "CREATE TABLE pg.t (id int PRIMARY KEY, a nvarchar(max), b varbinary(max), d datetime, n decimal(9,2));
         INSERT INTO pg.t SELECT TOP 1200 ROW_NUMBER() OVER (ORDER BY (SELECT 1)), '100%', NULL, '2024-01-31 10:00', 5.5
         FROM sys.all_columns x CROSS JOIN sys.all_columns y;
         UPDATE pg.t SET a = REPLICATE(CAST(N'ä' AS nvarchar(max)), 100000), b = CAST(REPLICATE(CAST('x' AS varchar(max)), 70000) AS varbinary(max)) WHERE id = 1;
         UPDATE pg.t SET a = 'x[1]' WHERE id = 2; UPDATE pg.t SET a = NULL WHERE id = 3",
    )
    .await;
    let q = query(&s, "pg.t").await;
    let second = s.page(&q, 500, 500).await.unwrap();
    assert_eq!((second.len(), &second[0].values[0]), (500, &Value::Int(501)));
    assert_eq!(s.count(&q).await.unwrap(), 1200);
    let row = rows(&s, &q).await.remove(0);
    assert!(matches!(row.values[1], Value::Big { text: true, len: 200_000, .. }), "{:?}", row.values[1]);
    assert!(matches!(row.values[2], Value::Big { text: false, len: 70_000, .. }));
    let whole = s.cell(&q.table, &row, 1).await.unwrap().unwrap();
    assert_eq!(whole.to_text().chars().count(), 100_000);
    let find = async |col: usize, f: &str| {
        let mut q = q.clone();
        q.filters = vec![(col, Filter::parse(f, q.table.columns[col].affinity).unwrap())];
        let n = s.count(&q).await.unwrap();
        assert_eq!(s.page(&q, 0, 2000).await.unwrap().len() as u64, n, "{f}");
        n
    };
    assert_eq!(find(1, "100%").await, 1197);
    assert_eq!(find(1, "[1]").await, 1);
    assert_eq!(find(1, "null").await, 1);
    assert_eq!(find(3, "2024-01").await, 1200);
    assert_eq!(find(3, ">=2024-02-01").await, 0);
    assert_eq!(find(4, "=5.50").await, 1200);
    assert_eq!(find(0, "<=10").await, 10);
    // A long value can be replaced and deleted.
    let mut e = Edits::default();
    e.set(RowKey::of(&q.table, &row).unwrap(), &row, 1, Value::text("short"));
    s.apply(e.statements(KIND, &q.table)).await.unwrap();
    let row = rows(&s, &q).await.remove(0);
    let mut e = Edits::default();
    e.set_deleted(RowKey::of(&q.table, &row).unwrap(), &row, true);
    s.apply(e.statements(KIND, &q.table)).await.unwrap();
    assert_eq!(s.cell(&q.table, &row, 1).await.unwrap(), None);

    let path = std::env::temp_dir().join(format!("dbm-mssql-{}.csv", std::process::id()));
    let sink = Format::Csv.sink(std::fs::File::create(&path).unwrap(), KIND, "pg.t", false);
    assert_eq!(s.export(q.rows(KIND), sink).await.unwrap(), 1199);
    let written = std::fs::read_to_string(&path).unwrap();
    std::fs::remove_file(path).unwrap();
    assert_eq!(written.lines().nth(1), Some("2,x[1],,2024-01-31 10:00:00.000,5.50"));
}

#[tokio::test]
async fn scripts() {
    let Some(s) = session("sc").await else { return };
    let r = s
        .run("SELECT 1 AS a, 'x' AS b; PRINT 'hello'\nSELECT TOP 5 name FROM sys.all_columns\nGO\nCREATE TABLE sc.t (a int)\nINSERT INTO sc.t VALUES (1), (2)".into(), 3)
        .await
        .unwrap();
    let o = &r.outcomes;
    assert_eq!((o[0].columns.len(), text(&o[0].rows[0])), (2, "1|x".into()));
    assert_eq!(o[1].note.as_deref(), Some("hello"));
    assert_eq!((o[2].rows.len(), o[2].truncated), (3, true));
    assert_eq!(o[3].affected, Some(2));
    assert_eq!((o.len(), r.in_transaction, r.database.as_deref()), (4, false, Some(DATABASE)));

    // The place of an error, and what came before and after it.
    let sql = "SELECT 1\n\n  SELECT 1/0\nSELECT 3\nGO\nSELECT 4";
    let r = s.run(sql.into(), 100).await.unwrap();
    let failed: Vec<_> = r.outcomes.iter().filter_map(|o| o.error.as_ref()).collect();
    assert_eq!(failed.len(), 1);
    assert_eq!(failed[0].offset, sql.find("SELECT 1/0"));
    assert!(r.outcomes.iter().any(|o| o.rows == [[Value::Int(3)]]), "the batch goes on");
    assert!(!r.outcomes.iter().any(|o| o.rows == [[Value::Int(4)]]), "the next batch does not run");
    let r = s.run("SELEC 1".into(), 100).await.unwrap();
    assert!(r.outcomes[0].error.is_some());

    let r = s.run("BEGIN TRAN INSERT INTO sc.t VALUES (3)".into(), 100).await.unwrap();
    assert!(r.in_transaction);
    // Stop ends the query, not the connection or its transaction.
    let running = s.clone();
    let start = Instant::now();
    let work = tokio::spawn(async move { running.run("WAITFOR DELAY '00:00:20'".into(), 100).await });
    tokio::time::sleep(Duration::from_millis(400)).await;
    s.cancel();
    let r = work.await.unwrap().unwrap();
    assert!(r.outcomes.last().unwrap().error.as_ref().unwrap().cancelled);
    assert!(start.elapsed() < Duration::from_secs(3), "{:?}", start.elapsed());
    assert!(r.in_transaction, "the transaction is still open");
    assert!(!s.run("ROLLBACK".into(), 100).await.unwrap().in_transaction);
    assert_eq!(ok(&s, "SELECT COUNT(*) FROM sc.t").await, [[Value::Int(2)]]);
    assert_eq!(s.run("USE master".into(), 1).await.unwrap().database.as_deref(), Some("master"));
    // A huge result stops at the limit without reading it all.
    let start = Instant::now();
    let big = "SELECT a.name FROM sys.all_columns a CROSS JOIN sys.all_columns b";
    let r = s.run(big.into(), 100).await.unwrap();
    assert!(r.outcomes[0].truncated && r.outcomes[0].reads_only);
    assert!(start.elapsed() < Duration::from_secs(3), "{:?}", start.elapsed());
}

#[tokio::test]
async fn structure_changes() {
    let Some(s) = session("dd").await else { return };
    let col = |name: &str, ty: &str| ddl::NewColumn { name: name.into(), type_name: ty.into(), ..Default::default() };
    let id = ddl::NewColumn { key: true, ..col("id", "int") };
    let at = ddl::NewColumn { not_null: true, default: "GETDATE()".into(), ..col("at", "datetime2") };
    let run = async |sql: String| s.change_structure(vec![sql.clone()]).await.unwrap_or_else(|e| panic!("{e}\n{sql}"));
    run(ddl::create_table(KIND, "dd.my table", &[id, col("n", "nvarchar(100)")]).unwrap()).await;
    run(ddl::add_column(KIND, "dd.my table", &at).unwrap()).await;
    run(ddl::rename_column(KIND, "dd.my table", "n", "it's").unwrap()).await;
    run(ddl::create_index(KIND, "i1", "dd.my table", &["it's".into()], true).unwrap()).await;
    run(ddl::rename_table(KIND, "dd.my table", "new.name").unwrap()).await;
    let t = s.table("[dd].[new.name]").await.unwrap();
    assert_eq!(t.columns.iter().map(|c| c.name.as_str()).collect::<Vec<_>>(), ["id", "it's", "at"]);
    let c = &t.columns[2];
    run(ddl::drop_column(KIND, &t.full_name(), "at", c.default_name.as_deref())).await;
    let objects = s.objects().await.unwrap();
    for name in ["i1", "new.name"] {
        let o = objects
            .iter()
            .find(|o| o.name == name && (o.schema.as_deref() == Some("dd") || o.parent.contains("dd")))
            .unwrap();
        run(ddl::drop_object(KIND, o)).await;
    }
    assert!(s.table("[dd].[new.name]").await.unwrap_err().message.contains("no table"));
    // All or nothing.
    let two = vec!["CREATE TABLE dd.a (x int)".to_string(), "CREATE TABLE dd.a (x int)".into()];
    assert!(s.change_structure(two).await.is_err());
    assert!(s.table("dd.a").await.is_err());
}

#[tokio::test]
async fn read_only_and_logins() {
    let Some(c) = server() else { return };
    let ro = connect(&Connection { read_only: true, ..c.clone() }).await.unwrap();
    assert!(ro.run("CREATE TABLE tempdb..x (a int)".into(), 1).await.unwrap_err().message.contains("read-only"));
    assert_eq!(ro.run("SELECT 1".into(), 1).await.unwrap().outcomes[0].rows, [[Value::Int(1)]]);
    let names = ro.databases().await.unwrap();
    assert!(names.iter().any(|d| d.name == "master" && d.system));
    let refused = |r: dbm_drivers::Result<Arc<dyn Session>>| r.err().unwrap();
    let e = refused(connect(&Connection { password: "wrong".into(), ..c.clone() }).await);
    assert!(e.login, "{e}");
    let e = refused(connect(&Connection { password: String::new(), ..c.clone() }).await);
    assert!(e.login, "{e}");
    let e = refused(connect(&Connection { trust_certificate: false, ..c.clone() }).await);
    assert!(e.message.contains("Trust the server"), "{e}");
}

/// What the formatter and the minimizer write must be valid for the server.
#[tokio::test]
async fn rewritten_sql_is_accepted() {
    let Some(s) = session("fm").await else { return };
    let mut all: Vec<FormatOptions> = vec![FormatOptions::default()];
    all.push(FormatOptions { quotes: dbm_core::sql::format::Quotes::No, ..Default::default() });
    let mut wrong = Vec::new();
    for sql in [
        "select top (10) percent with ties a, count(*) over (partition by b order by a rows between 1 preceding and current row) n from dbo.t with (nolock, index(1)) order by a option (recompile, maxdop 1)",
        "select distinct top 5 t.a from t cross apply (select top 1 x from u where u.id = t.id order by x) q outer apply string_split(t.s, ',') w",
        "select a, [1], [2] from (select a, b, c from t) s pivot (sum(c) for b in ([1], [2])) p",
        "declare @x table (id int, a int) update top (5) t set a = u.a output inserted.id, deleted.a into @x (id, a) from t inner join u on u.id = t.id where t.a is null",
        "delete t from t left join u on u.id = t.id where u.id is null",
        "insert into t (a, b) output inserted.id select a, b from u",
        "insert into t exec dbo.p @a = 1, @b = N'x'",
        "merge into t as target using u as source on (target.id = source.id) when matched and source.x = 1 then update set a = source.a when not matched by target then insert (a, b) values (source.a, source.b) when not matched by source then delete output $action, inserted.id;",
        "with a (x) as (select 1), b as (select x from a) select * from b where x like N'%[a-z]%' escape '!'",
        "select a.b, a.c from dbo.a for xml path('row'), root('all'), elements",
        "select a from t for json path, without_array_wrapper",
        "select id from t order by id offset 10 rows fetch next 5 rows only",
        "select case when a = 1 then 'x' else cast(b as nvarchar(max)) end collate Latin1_General_CI_AS as c, try_convert(decimal(10, 2), d) from t where a in (select b from u) and exists (select 1 from v)",
        "create table dbo.x (id int identity(1,1) not null constraint pk_x primary key clustered, a nvarchar(max) null default (N''), b as (id * 2) persisted, constraint fk_x foreign key (id) references dbo.y (id) on delete cascade)",
        "create nonclustered index ix on dbo.t (a desc, b) include (c) where a is not null with (online = on, fillfactor = 80)",
        "create view dbo.v with schemabinding as select a, b from dbo.t",
        "alter table dbo.t add c int not null constraint df default 0 with values",
        "alter table t drop constraint df, column c",
        "declare @x int = 5; declare @t table (id int primary key, a varchar(5)); set @x += 1; set nocount on; select @x = max(a) from t; print @x",
        "begin tran truncate table t commit tran",
        "select sum(a) from t group by grouping sets ((a), (b), ()) having sum(a) > 1 union all select 1 except select 2",
        "select t.name, x.value('(/a/b)[1]', 'int') from t cross apply t.doc.nodes('/a') n(x)",
        "declare @j nvarchar(max) = N'[]'; select a from openjson(@j) with (a int '$.a', b nvarchar(max) as json)",
        "select a from t at_alias where a >= 0x1F and b = $1.5 and c = 1e5 and d <> -1",
        "select * from t tablesample (10 percent)",
        "select * from t for system_time as of '2024-01-01'",
        "alter database current set recovery simple",
        "grant select on dbo.t to public",
        "waitfor delay '00:00:01'",
        "drop table if exists dbo.t, #tmp",
    ] {
        for (what, new) in
            all.iter().map(|o| ("format", format(sql, KIND, o))).chain([("minimize", minimize(sql, KIND))])
        {
            let new = new.unwrap_or_else(|e| panic!("{what}: {e}\n{sql}"));
            for (which, text) in [("before", sql), (what, new.as_str())] {
                let r = s.run(format!("SET PARSEONLY ON\nGO\n{text}\nGO\nSET PARSEONLY OFF"), 1).await.unwrap();
                let e = r.outcomes.iter().find_map(|o| o.error.clone());
                // Parsing stops the script before it is switched off again.
                if e.is_some() {
                    ok(&s, "SET PARSEONLY OFF").await;
                }
                if let Some(e) = e {
                    wrong.push(format!("{which}: {}\n{text}\n", e.message));
                }
            }
        }
    }
    wrong.dedup();
    assert!(wrong.is_empty(), "{}", wrong.join("\n"));
}

#[tokio::test]
async fn affinities_match() {
    let Some(s) = session("af").await else { return };
    ok(&s, "IF TYPE_ID('af_text') IS NULL CREATE TYPE af_text FROM nvarchar(20)").await;
    ok(&s, "CREATE TABLE af.t (a af_text NOT NULL UNIQUE, b sysname, c time)").await;
    let t = s.table("af.t").await.unwrap();
    assert_eq!(t.columns[0].affinity, Affinity::Text);
    assert_eq!((t.columns[0].type_name.as_str(), t.columns[2].type_name.as_str()), ("nvarchar(20)", "time"));
    assert_eq!(t.identity, Identity::Key(vec![0]), "a unique index without NULL will do");
}

#[tokio::test]
async fn views_triggers_and_indexes_can_be_replaced() {
    use dbm_core::replace::replace;
    let Some(s) = session("rp").await else { return };
    ok(
        &s,
        "CREATE TABLE rp.t (a int NOT NULL PRIMARY KEY, b int NOT NULL, c nvarchar(20) NULL);
         INSERT INTO rp.t VALUES (1, 2, 'x');
         CREATE INDEX ix ON rp.t (b DESC) INCLUDE (c) WHERE b > 1
            WITH (FILLFACTOR = 80, PAD_INDEX = ON, ALLOW_PAGE_LOCKS = OFF, DATA_COMPRESSION = PAGE, STATISTICS_NORECOMPUTE = ON);
         CREATE NONCLUSTERED COLUMNSTORE INDEX cs ON rp.t (a, c);\nGO
         CREATE TRIGGER rp.tr ON rp.t AFTER INSERT AS SELECT 1 AS x;\nGO
         DISABLE TRIGGER rp.tr ON rp.t;\nGO
         CREATE VIEW rp.v WITH SCHEMABINDING AS SELECT a, b FROM rp.t;\nGO
         CREATE UNIQUE CLUSTERED INDEX vc ON rp.v (a);
         CREATE INDEX va ON rp.v (b);",
    )
    .await;
    let t = s.table("rp.t").await.unwrap();
    let v = s.table("rp.v").await.unwrap();
    let find = |t: &dbm_core::schema::TableInfo, n: &str| t.indexes.iter().find(|i| i.name == n).unwrap().clone();
    let ix = find(&t, "ix");
    assert_eq!((ix.exact, ix.descending.clone(), ix.included.clone()), (true, vec![true], vec!["c".to_string()]));
    // Every index is the same after it was made again.
    for (table, name) in [(&t, "ix"), (&t, "cs"), (&v, "vc"), (&v, "va")] {
        let i = find(table, name);
        let sql = replace(KIND, table, Some((ObjectKind::Index, name)), &i.sql).unwrap();
        s.change_structure(sql).await.unwrap_or_else(|e| panic!("{e}\n{}", i.sql));
        assert_eq!(&s.table(&table.full_name()).await.unwrap(), table, "{name}");
    }
    // A disabled trigger stays disabled.
    let trigger = Some((ObjectKind::Trigger, "tr"));
    let sql = replace(KIND, &t, trigger, "CREATE TRIGGER rp.tr ON rp.t AFTER DELETE AS SELECT 2 AS x").unwrap();
    s.change_structure(sql).await.unwrap();
    let now = &s.table("rp.t").await.unwrap().triggers[0];
    assert!(now.disabled && now.sql.contains("AFTER DELETE"), "{now:?}");
    // The view keeps its indexes.
    let sql = v.sql.replace("a, b", "a, b, c");
    s.change_structure(replace(KIND, &v, None, &sql).unwrap()).await.unwrap();
    let now = s.table("rp.v").await.unwrap();
    assert_eq!((now.columns.len(), &now.indexes), (3, &v.indexes));
    // An error names its line and leaves everything as it was.
    let bad = "CREATE VIEW rp.v WITH SCHEMABINDING AS\nSELECT a, b,\n  nothing FROM rp.t";
    let sql = replace(KIND, &v, None, bad).unwrap();
    let e = s.change_structure(sql.clone()).await.unwrap_err();
    assert!(e.offset.is_some_and(|o| sql[0][..o].contains('\n')), "{e:?}");
    assert_eq!(s.table("rp.v").await.unwrap(), now);
}

#[tokio::test]
async fn importing() {
    let Some(s) = session("imp").await else { return };
    let make = |s: &str| s.replace("ty.[all types]", "imp.[all types]").replace("pk_types", "pk_imp");
    ok(&s, &make(TYPES)).await;
    ok(&s, &make(VALUES)).await;
    ok(&s, "INSERT INTO imp.[all types] (r) VALUES ('')").await;
    import::round_trips(&s, "imp.[all types]", "DELETE FROM imp.[all types]", &["af", "ac", "ae"]).await;
    let columns =
        "(id int PRIMARY KEY, name nvarchar(50) NOT NULL, amount decimal(10,2), day datetime, note nvarchar(max))";
    ok(&s, &format!("CREATE TABLE imp.m {columns}")).await;
    import::many(&s, "imp.m").await;
    // An error in a trigger only tells about where it was.
    ok(&s, &format!("CREATE TABLE imp.t {columns}")).await;
    ok(&s, "CREATE TRIGGER imp.tr ON imp.t AFTER INSERT AS IF EXISTS (SELECT 1 FROM inserted WHERE id = 3) THROW 50000, 'no three', 1").await;
    let q = query(&s, "imp.t").await;
    let file = ImportFile::read("id,name\n1,a\n2,b\n3,c\n".into(), "csv").unwrap();
    let e = s.insert(Import::new(s.kind(), q.table.clone(), file).rows()).await.unwrap_err();
    assert_eq!((e.rows, s.count(&q).await.unwrap()), (Some((1, 3)), 0), "{e:?}");
    assert!(e.message.contains("no three"));
    let file = ImportFile::read("id,name\n1,a\n2,b\n3,c\n4,d\n".into(), "csv").unwrap();
    let import = Import { skip: true, ..Import::new(s.kind(), q.table.clone(), file) };
    let skipped = Default::default();
    assert_eq!(insert_or_skip(&s, import.rows(), &skipped).await.unwrap(), 3);
    assert_eq!(skipped.lock().unwrap().first[0].0, 3);
}

#[tokio::test]
async fn importing_with_and_without_identity_insert() {
    let Some(s) = session("ident").await else { return };
    ok(&s, "CREATE TABLE ident.t (Id int IDENTITY(1,1) PRIMARY KEY, Name nvarchar(20) NOT NULL)").await;
    let q = query(&s, "ident.t").await;
    let file = ImportFile::read("Id,Name\n10,a\n20,b\n".into(), "csv").unwrap();
    let keep = Import::new(s.kind(), q.table.clone(), file);
    assert_eq!(s.insert(keep.clone().rows()).await.unwrap(), 2);
    // New numbers go on after the highest; IDENTITY_INSERT is off again.
    let mut new = keep.clone();
    new.maps[0].source = Default::default();
    assert_eq!(s.insert(new.rows()).await.unwrap(), 2);
    ok(&s, "INSERT INTO ident.t (Name) VALUES ('c')").await;
    let all: Vec<String> = rows(&s, &q).await.iter().map(|r| text(&r.values)).collect();
    assert_eq!(all, ["10|a", "20|b", "21|a", "22|b", "23|c"]);
    // Also after a failure.
    assert_eq!(s.insert(keep.rows()).await.unwrap_err().rows, Some((1, 1)));
    ok(&s, "INSERT INTO ident.t (Name) VALUES ('d')").await;
    let file = ImportFile::read("Id,Name\n10,a\n30,b\n20,b\n40,\n50,e\n".into(), "csv").unwrap();
    let some = Import { skip: true, ..Import::new(s.kind(), q.table.clone(), file) };
    let skipped = Default::default();
    assert_eq!(insert_or_skip(&s, some.rows(), &skipped).await.unwrap(), 2);
    assert_eq!(skipped.lock().unwrap().first.iter().map(|f| f.0).collect::<Vec<_>>(), [4, 1, 3]);
    ok(&s, "INSERT INTO ident.t (Name) VALUES ('f')").await;
    assert_eq!(rows(&s, &q).await.last().unwrap().values[0], Value::Int(51));
}

#[tokio::test]
async fn changing_columns() {
    let Some(s) = session("al").await else { return };
    ok(&s, "DROP TYPE IF EXISTS al.nm; CREATE TYPE al.nm FROM varchar(20)").await;
    let made = "CREATE TABLE al.t (id int IDENTITY(1,1) NOT NULL, k int NOT NULL PRIMARY KEY,
         m varchar(20) COLLATE Latin1_General_BIN MASKED WITH (FUNCTION = 'partial(1,\"x\",1)') NULL CONSTRAINT dm DEFAULT 'it''s',
         sp nvarchar(20) SPARSE NULL, own al.nm NULL, n decimal(9,2) NOT NULL DEFAULT 1.5, x xml NULL,
         u varchar(9) NOT NULL CONSTRAINT uu UNIQUE, d datetime2(3) NULL DEFAULT getdate(), twice AS (k * 2));
         CREATE UNIQUE INDEX ui ON al.t (n)";
    ok(&s, made).await;
    let kept =
        "SELECT c.name, c.is_sparse, c.is_masked, c.collation_name, t.name, d.name, d.definition FROM sys.columns c
         JOIN sys.types t ON t.user_type_id = c.user_type_id
         LEFT JOIN sys.default_constraints d ON d.object_id = c.default_object_id
         WHERE c.object_id = OBJECT_ID('al.t') ORDER BY c.column_id";
    let before = ok(&s, kept).await;
    // A sparse column cannot forbid NULL and stay sparse.
    alter::nothing_is_lost(&s, "al.t", &["sp", "n", "u"]).await;
    assert_eq!(ok(&s, kept).await, before);

    ok(&s, "INSERT INTO al.t (k, m, n, u) VALUES (1, '12', 3, 'a')").await;
    let t = alter::alter(&s, "al.t", "m", |c| c.type_name = "varchar(50)".into()).await;
    let c = &t.columns[2];
    assert_eq!((c.type_name.as_str(), c.default_name.as_deref()), ("varchar(50)", Some("dm")));
    assert!(c.kept.mask.is_some() && c.kept.collation.as_deref() == Some("Latin1_General_BIN"));
    let t = alter::alter(&s, "al.t", "sp", |c| c.type_name = "nvarchar(50)".into()).await;
    assert!(t.columns[3].kept.sparse);
    let t = alter::alter(&s, "al.t", "id", |c| c.type_name = "bigint".into()).await;
    assert!(t.columns[0].auto && t.columns[0].type_name == "bigint");
    let t = alter::alter(&s, "al.t", "m", |c| {
        (c.name, c.type_name, c.default) = ("it's".into(), "int".into(), "7".into());
        (c.not_null, c.unique) = (true, true);
    })
    .await;
    let c = &t.columns[2];
    assert_eq!((c.name.as_str(), c.type_name.as_str(), c.default.as_deref()), ("it's", "int", Some("((7))")));
    assert!(c.not_null && ddl::as_new(KIND, &t, c).unique && c.kept.mask.as_deref() == Some("default()"));
    assert_eq!(ok(&s, "SELECT [it's] FROM al.t").await, [[Value::Int(12)]]);
    for name in ["u", "n", "it's"] {
        let t = alter::alter(&s, "al.t", name, |c| (c.unique, c.default) = (false, "".into())).await;
        let c = t.columns.iter().find(|c| c.name == name).unwrap();
        assert!(c.default.is_none() && !ddl::as_new(KIND, &t, c).unique, "{name}");
    }
    // What fails changes nothing.
    let before = s.table("al.t").await.unwrap();
    let fails = alter::try_alter(&s, "al.t", "u", |c| (c.default, c.type_name) = ("x".into(), "int".into())).await;
    assert!(fails.is_err());
    assert_eq!(s.table("al.t").await.unwrap(), before);
}

#[tokio::test]
async fn foreign_keys() {
    let Some(s) = session("fk").await else { return };
    ok(
        &s,
        "CREATE TABLE fk.p (x int, y int, PRIMARY KEY (x, y)); INSERT INTO fk.p VALUES (1, 1);
        CREATE TABLE fk.[C c] (id int PRIMARY KEY, a int, b int); INSERT INTO fk.[C c] (id) VALUES (7)",
    )
    .await;
    alter::foreign_keys(&s, "fk.C c", "fk.p", ["a", "b", "x", "y"]).await;
}

#[tokio::test]
async fn primary_keys_and_checks() {
    let Some(s) = session("pk").await else { return };
    ok(&s, "CREATE TABLE pk.[T t] (a int, b int, c int NOT NULL, n int CHECK (n < 100) NOT NULL, CONSTRAINT [my key] PRIMARY KEY NONCLUSTERED (a));
        INSERT INTO pk.[T t] VALUES (1, 1, 1, 4), (2, 2, 2, 4)").await;
    alter::primary_keys(&s, "pk.T t", ["a", "b", "c", "n"]).await;
    alter::checks(&s, "pk.T t", "n").await;
}
