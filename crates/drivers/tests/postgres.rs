//! Against a real PostgreSQL server. `DB_MANAGER_TEST_POSTGRES` is
//! `host:port|user|password|database`, and `|trust` to accept any certificate;
//! without it these tests do nothing.
//! Each works in a schema of its own.

mod alter;
mod import;

use dbm_core::ddl;
use dbm_core::edits::{Edits, NewRow, Origin, Row, RowKey};
use dbm_core::export::Format;
use dbm_core::filter::Filter;
use dbm_core::query::TableQuery;
use dbm_core::replace::{replace, trigger_events};
use dbm_core::schema::{Identity, ObjectInfo, ObjectKind};
use dbm_core::sql::format::{FormatOptions, format};
use dbm_core::sql::minimize::minimize;
use dbm_core::{Connection, DbKind, Value};
use dbm_drivers::{Session, connect};
use std::sync::Arc;
use std::time::{Duration, Instant};

const KIND: DbKind = DbKind::Postgres;

fn server() -> Option<Connection> {
    let all = std::env::var("DB_MANAGER_TEST_POSTGRES").ok()?;
    let mut parts = all.split('|').map(String::from);
    Some(Connection {
        kind: KIND,
        server: parts.next()?,
        user: parts.next()?,
        password: parts.next()?,
        database: parts.next()?,
        trust_certificate: parts.next().is_some(),
        ..Default::default()
    })
}

/// A session, with this schema new and first in the search path.
async fn session(schema: &str) -> Option<Arc<dyn Session>> {
    let s = connect(&server()?).await.unwrap();
    ok(
        &s,
        &format!(
            "SET client_min_messages = warning; DROP SCHEMA IF EXISTS {schema} CASCADE; CREATE SCHEMA {schema};
             SET search_path = {schema}; RESET client_min_messages"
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

fn t(s: &str) -> Value {
    Value::text(s)
}

fn n(s: &str) -> Value {
    Value::Decimal(s.into())
}

const TYPES: &str = "CREATE DOMAIN d_int AS integer CHECK (value > -100); CREATE TYPE mood AS ENUM ('sad', 'so so', 'happy');
  CREATE DOMAIN d_bytes AS bytea; CREATE TYPE pair AS (a integer, b text);
  CREATE TABLE ty (id integer PRIMARY KEY, i2 smallint, i8 bigint, nu numeric, n2 numeric(10,2), f4 real, f8 double precision,
    bo boolean, v varchar(20), ch char(5), tx text, by bytea, d date, ts timestamp(3), tz timestamptz, ti time,
    iv interval, u uuid, j json, jb jsonb, x xml, a integer[], ta text[], m mood, di d_int, db d_bytes, p pair, po point,
    ip inet, mo money, r int4range, bi bit(4), tv tsvector, na name, ci circle);
  INSERT INTO ty VALUES (1, -5, 9223372036854775807, 12345678901234567890.123456789, -0.5, 1.1, 1e300, true, 'äöü€', 'ab',
    'a%b_c', '\\x00ff', '2024-02-29', '2024-01-02 03:04:05.678', '2024-01-02 03:04:05.6+02', '23:59:58', '1 year 2 days 03:00',
    'a0eebc99-9c0b-4ef8-bb6d-6bb9bd380a11', '{\"a\": [1, null]}', '{\"b\":1,  \"a\":2}', '<a>1</a>', '{1,2,NULL}', '{x,\"y z\"}',
    'so so', 7, '\\x01', '(1,\"x y\")', '(1,2)', '10.0.0.1', '12.50', '[1,5)', '1010', 'cat dog', 'nam', '<(1,2),3>');
  INSERT INTO ty (id) VALUES (2);";

#[tokio::test]
async fn every_type_is_read_edited_and_filtered() {
    let Some(s) = session("t_types").await else { return };
    ok(&s, TYPES).await;
    let q = query(&s, "t_types.ty").await;
    assert_eq!(q.table.identity, Identity::Key(vec![0]));
    let col = |name: &str| q.table.columns.iter().position(|c| c.name == name).unwrap();
    let all = rows(&s, &q).await;
    let first = |c: &str| all[0].values[col(c)].clone();
    assert_eq!((first("i2"), first("i8"), first("di")), (Value::Int(-5), Value::Int(i64::MAX), Value::Int(7)));
    assert_eq!((first("nu"), first("n2")), (n("12345678901234567890.123456789"), n("-0.50")));
    assert_eq!((first("f4"), first("f8")), (Value::Real(1.1), Value::Real(1e300)));
    assert_eq!((first("bo"), first("v"), first("ch")), (t("true"), t("äöü€"), t("ab   ")));
    assert_eq!((first("by"), first("db")), (Value::Blob(vec![0, 255]), Value::Blob(vec![1])));
    assert_eq!((first("d"), first("ts")), (t("2024-02-29"), t("2024-01-02 03:04:05.678")));
    assert_eq!((first("j"), first("jb")), (t("{\"a\": [1, null]}"), t("{\"a\": 2, \"b\": 1}")));
    assert_eq!((first("a"), first("ta"), first("m")), (t("{1,2,NULL}"), t("{x,\"y z\"}"), t("so so")));
    assert_eq!((first("x"), first("po"), first("p")), (t("<a>1</a>"), t("(1,2)"), t("(1,\"x y\")")));
    assert!(all[1].values[1..].iter().all(Value::is_null));

    // Every value can be found again by its filter, as text and by comparing.
    for (i, c) in q.table.columns.iter().enumerate() {
        let shown = first(&c.name).to_text().to_string();
        let part = if c.name == "f8" { "1e+300".into() } else { shown.clone() };
        for text in [part, format!("= {shown}")] {
            // "<(1,2),3>" would be a comparison.
            let filter = match text.starts_with('<') {
                true => Filter::Contains(text),
                false => Filter::parse(&text, c.affinity).unwrap(),
            };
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
    assert_eq!(count(col("i2"), Filter::Compare("<", Value::Int(1 << 40))).await, Ok(1), "larger than the column");
    assert_eq!(count(col("i2"), Filter::Compare("<", Value::Real(-4.5))).await, Ok(1));
    assert_eq!(count(col("tx"), Filter::Contains("A%B".into())).await, Ok(1), "whatever the case");
    assert_eq!(count(col("tx"), Filter::Contains("a_b".into())).await, Ok(0));

    // Each column alone, checked against what was read.
    let new = [
        ("i2", Value::Int(12)),
        ("i8", Value::Int(i64::MIN)),
        ("nu", n("0.00000000000000000001")),
        ("n2", n("12.25")),
        ("f4", Value::Real(0.1)),
        ("f8", Value::Real(f64::NEG_INFINITY)),
        ("bo", t("false")),
        ("v", t("it's")),
        ("ch", t("xyz")),
        ("tx", t("")),
        ("by", Value::Blob(vec![1, 2, 3])),
        ("d", t("0044-03-15 BC")),
        ("ts", t("2020-02-02 02:02:02.002")),
        ("tz", t("2020-02-02 02:02:02.5+00")),
        ("ti", t("01:02:03.5")),
        ("iv", t("-00:00:01.5")),
        ("u", t("00000000-0000-0000-0000-000000000001")),
        ("j", t("{\"b\" : 2}")),
        ("jb", t("[1, \"ü\"]")),
        ("x", t("<b>ü</b>")),
        ("a", t("{}")),
        ("ta", t("{it's,NULL}")),
        ("m", t("happy")),
        ("di", Value::Int(-99)),
        ("db", Value::Blob(vec![])),
        ("p", t("(,)")),
        ("po", t("(0.5,-1)")),
        ("ip", t("10.0.0.0/8")),
        ("mo", t("$1,000.00")),
        ("r", t("empty")),
        ("bi", t("0001")),
        ("tv", t("'a' 'b':1")),
        ("na", t("N")),
        ("ci", t("<(0,0),1>")),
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
            let expected = if *name == "ch" { t("xyz  ") } else { value.clone() };
            assert_eq!(now.values[col(name)], expected, "{name}");
            // The whole value, as the cell dialog reads it.
            assert_eq!(s.cell(&q.table, &now, col(name)).await.unwrap(), Some(expected), "{name}");
        }
    }
    // The preview is SQL that works.
    let all = rows(&s, &q).await;
    let mut e = Edits::default();
    for i in 1..q.table.columns.len() {
        e.set(RowKey::of(&q.table, &all[0]).unwrap(), &all[0], i, Value::Null);
    }
    let r = s.run(e.preview(KIND, &q.table), 10).await.unwrap();
    assert_eq!((r.outcomes[0].affected, &r.outcomes[0].error), (Some(1), &None));
    assert!(rows(&s, &q).await[0].values[1..].iter().all(Value::is_null));
}

#[tokio::test]
async fn long_values() {
    let Some(s) = session("t_long").await else { return };
    ok(&s, "CREATE TABLE lo (id bigserial PRIMARY KEY, c text, b bytea, j jsonb, a integer[], v varchar)").await;
    let q = query(&s, "t_long.lo").await;
    let (text, bytes) = ("ä€x".repeat(50_000), vec![7u8; 200_000]);
    let json = format!("{{\"k\": \"{}\"}}", "ö".repeat(60_000));
    let array = format!("{{{}1}}", "1,".repeat(50_000));
    let mut e = Edits::default();
    e.new_rows.push(NewRow::from([
        (1, Value::text(&*text)),
        (2, Value::Blob(bytes.clone())),
        (3, Value::text(&*json)),
        (4, Value::text(&*array)),
        (5, Value::text(&*text)),
    ]));
    s.apply(e.statements(KIND, &q.table)).await.unwrap();
    let all = rows(&s, &q).await;
    assert!(matches!(&all[0].values[1], Value::Big { text: true, len: 300_000, .. }), "{:?}", all[0].values[1]);
    assert!(matches!(&all[0].values[2], Value::Big { text: false, len: 200_000, .. }));
    assert!(all[0].values[1..].iter().all(|v| matches!(v, Value::Big { .. })));
    for (i, v) in [(1, &text), (3, &json), (4, &array), (5, &text)] {
        assert_eq!(s.cell(&q.table, &all[0], i).await.unwrap(), Some(Value::text(v)), "{i}");
    }
    assert_eq!(s.cell(&q.table, &all[0], 2).await.unwrap(), Some(Value::Blob(bytes)));
    for i in 1..6 {
        let q = TableQuery { sort: Some((i, false)), ..q.clone() };
        assert_eq!(rows(&s, &q).await, all);
    }
    let mut e = Edits::default();
    let key = RowKey::of(&q.table, &all[0]).unwrap();
    e.set(key.clone(), &all[0], 1, Value::text(format!("{text}!")));
    e.set(key.clone(), &all[0], 2, Value::Null);
    for i in 3..5 {
        e.set(key.clone(), &all[0], i, t(if i == 3 { "1" } else { "{1}" }));
    }
    s.apply(e.statements(KIND, &q.table)).await.unwrap();
    let r = ok(&s, "SELECT length(c), b, j, a FROM lo").await;
    assert_eq!(r, vec![vec![Value::Int(150_001), Value::Null, t("1"), t("{1}")]]);
    // It was changed since.
    let e2 = s.apply(e.statements(KIND, &q.table)).await.unwrap_err();
    assert!(e2.conflict, "{}", e2.message);
}

#[tokio::test]
async fn rows_without_a_key_and_conflicts() {
    let Some(s) = session("\"t_No key\"").await else { return };
    ok(&s, "CREATE TABLE \"my.Table\" (\"a b\" text, n integer GENERATED ALWAYS AS (length(\"a b\")) STORED, f real)")
        .await;
    ok(&s, "INSERT INTO \"my.Table\" SELECT 'same' FROM generate_series(1, 3)").await;
    let q = query(&s, "[t_No key].[my.Table]").await;
    assert_eq!(q.table.identity, Identity::RowId("ctid".into()));
    assert!(q.table.columns[1].generated);
    let all = rows(&s, &q).await;
    let mut e = Edits::default();
    e.set(RowKey::of(&q.table, &all[1]).unwrap(), &all[1], 0, t("changed"));
    e.set_deleted(RowKey::of(&q.table, &all[2]).unwrap(), &all[2], true);
    e.new_rows.push(NewRow::new());
    s.apply(e.statements(KIND, &q.table)).await.unwrap();
    let now: Vec<Value> = rows(&s, &q).await.into_iter().map(|mut r| r.values.remove(0)).collect();
    assert_eq!((now.len(), &now[0]), (3, &t("same")));
    assert!(now.contains(&t("changed")) && now.contains(&Value::Null));

    // Someone else was faster: nothing is changed, and the row is named.
    let all = rows(&s, &q).await;
    ok(&s, "UPDATE \"my.Table\" SET f = 1 WHERE \"a b\" = 'changed'").await;
    let at = |v: &str| all.iter().position(|r| r.values[0] == t(v)).unwrap();
    let mut e = Edits::default();
    for i in [at("same"), at("changed")] {
        e.set(RowKey::of(&q.table, &all[i]).unwrap(), &all[i], 0, t("mine"));
    }
    let err = s.apply(e.statements(KIND, &q.table)).await.unwrap_err();
    assert!(err.conflict);
    assert_eq!(err.origin, Some(Origin::Row(RowKey::of(&q.table, &all[at("changed")]).unwrap())));
    assert_eq!(ok(&s, "SELECT * FROM \"my.Table\" WHERE \"a b\" = 'mine'").await.len(), 0);
    // An error of the server too, and the connection goes on.
    ok(&s, "ALTER TABLE \"my.Table\" ADD CHECK (\"a b\" <> 'bad')").await;
    let all = rows(&s, &q).await;
    let mut e = Edits::default();
    e.set(RowKey::of(&q.table, &all[0]).unwrap(), &all[0], 0, t("bad"));
    let err = s.apply(e.statements(KIND, &q.table)).await.unwrap_err();
    assert!(!err.conflict && err.origin.is_some() && err.message.contains("check constraint"), "{}", err.message);
    assert_eq!(rows(&s, &q).await, all);
    // Read only connections change nothing.
    let s = connect(&Connection { read_only: true, ..server().unwrap() }).await.unwrap();
    assert!(s.apply(e.statements(KIND, &q.table)).await.is_err());
    let r = s.run("DELETE FROM \"t_No key\".\"my.Table\"".into(), 1).await.unwrap();
    assert!(r.outcomes[0].error.as_ref().unwrap().message.contains("read-only"));
    assert_eq!(ok(&s, "SELECT * FROM \"t_No key\".\"my.Table\"").await.len(), 3);
}

#[tokio::test]
async fn structure_and_replacing() {
    let Some(s) = session("t_str").await else { return };
    ok(
        &s,
        "CREATE TABLE cust (id integer GENERATED ALWAYS AS IDENTITY PRIMARY KEY, name varchar(50) NOT NULL UNIQUE, city text COLLATE \"C\" DEFAULT 'x');
         CREATE TABLE ord (a integer, b integer, cust integer NOT NULL REFERENCES cust ON DELETE CASCADE, no serial,
           total numeric(10,2) DEFAULT 0 CHECK (total >= 0), PRIMARY KEY (b, a));
         CREATE INDEX ix_city ON cust (lower(city), id DESC) INCLUDE (name) WHERE city IS NOT NULL;
         CREATE UNIQUE INDEX ix_no ON ord USING btree (no);
         CREATE VIEW top WITH (security_barrier=true) AS SELECT c.name, sum(o.total) AS total FROM cust c JOIN ord o ON o.cust = c.id GROUP BY c.name;
         CREATE MATERIALIZED VIEW mat AS SELECT 1 AS one; CREATE UNIQUE INDEX ix_mat ON mat (one);
         CREATE FUNCTION tr() RETURNS trigger LANGUAGE plpgsql AS $$ BEGIN RETURN NEW; END; $$;
         CREATE FUNCTION add(a integer, b integer DEFAULT 1) RETURNS integer LANGUAGE sql AS 'SELECT a + b';
         CREATE FUNCTION add(a text[]) RETURNS integer LANGUAGE sql AS 'SELECT 1';
         CREATE PROCEDURE doit(x integer) LANGUAGE plpgsql AS $$ BEGIN RAISE NOTICE 'x is %', x; END; $$;
         CREATE TRIGGER t1 BEFORE INSERT OR UPDATE OF total ON ord FOR EACH ROW WHEN (NEW.total > 5) EXECUTE FUNCTION tr();
         ALTER TABLE ord DISABLE TRIGGER t1;
         CREATE TABLE parts (id integer, d date) PARTITION BY RANGE (d);
         CREATE TABLE parts_1 PARTITION OF parts FOR VALUES FROM ('2024-01-01') TO ('2025-01-01');
         CREATE TABLE uq (a integer NOT NULL, b integer UNIQUE, c integer NOT NULL UNIQUE)",
    )
    .await;
    let all: Vec<ObjectInfo> =
        s.objects().await.unwrap().into_iter().filter(|o| o.schema.as_deref() == Some("t_str")).collect();
    let find =
        |kind, name: &str| all.iter().find(|o| o.kind == kind && o.name == name).unwrap_or_else(|| panic!("{name}"));
    assert_eq!(find(ObjectKind::View, "mat").detail, "materialized");
    assert_eq!(find(ObjectKind::Table, "parts_1").detail, "partition");
    let i = find(ObjectKind::Index, "ix_city");
    assert_eq!((i.parent.as_str(), i.automatic, i.detail.as_str()), ("t_str.cust", false, "filtered"));
    assert!(find(ObjectKind::Index, "cust_pkey").automatic);
    assert_eq!(find(ObjectKind::Trigger, "t1").detail, "disabled");
    for name in ["add(integer, integer)", "add(text[])", "tr()"] {
        let f = find(ObjectKind::Function, name);
        let sql = s.definition(&f.full_name()).await.unwrap();
        assert!(sql.starts_with("CREATE OR REPLACE FUNCTION t_str."), "{sql}");
        ok(&s, &sql).await;
    }
    assert!(s.definition("t_str.doit(integer)").await.unwrap().contains("RAISE NOTICE"));
    assert_eq!(s.referenced_by("t_str.cust").await.unwrap(), ["t_str.ord"]);

    let cust = s.table("t_str.cust").await.unwrap();
    assert!(cust.columns[0].auto && cust.columns[0].generated && cust.columns[1].not_null);
    assert_eq!(cust.columns[1].type_name, "varchar(50)");
    let ix = cust.indexes.iter().find(|i| i.name == "ix_city").unwrap();
    assert_eq!((&ix.columns[..], &ix.included[..]), (&["lower(city)".into(), "id".into()][..], &["name".into()][..]));
    assert_eq!((&ix.descending[..], ix.exact), (&[false, true][..], true));
    assert_eq!(ix.filter.as_deref(), Some("(city IS NOT NULL)"));
    let ord = s.table("t_str.ord").await.unwrap();
    assert_eq!(ord.identity, Identity::Key(vec![1, 0]));
    assert_eq!((ord.foreign_keys[0].table.as_str(), &*ord.foreign_keys[0].on_delete), ("t_str.cust", "CASCADE"));
    assert_eq!(s.table("t_str.uq").await.unwrap().identity, Identity::Key(vec![2]));
    assert!(matches!(s.table("t_str.parts").await.unwrap().identity, Identity::None(_)));
    assert_eq!(s.table("t_str.parts_1").await.unwrap().identity, Identity::RowId("ctid".into()));
    let parts = s.table("t_str.parts").await.unwrap().sql;
    assert!(parts.ends_with("PARTITION BY RANGE (d)"), "{parts}");

    // The CREATE statements make the same table again.
    ok(&s, "ALTER SCHEMA t_str RENAME TO t_str_old; CREATE SCHEMA t_str").await;
    for old in [&cust, &ord] {
        ok(&s, &old.sql).await;
        for i in old.indexes.iter().filter(|i| i.exact) {
            ok(&s, &i.sql).await;
        }
        let new = s.table(&old.full_name()).await.unwrap();
        assert_eq!((&new.sql, &new.columns), (&old.sql, &old.columns));
        assert_eq!((&new.indexes, &new.foreign_keys), (&old.indexes, &old.foreign_keys));
    }
    ok(&s, "DROP SCHEMA t_str CASCADE; ALTER SCHEMA t_str_old RENAME TO t_str").await;

    // Views, triggers and indexes by their SQL.
    let view = s.table("t_str.top").await.unwrap();
    assert!(view.sql.contains("WITH (security_barrier=true)"), "{}", view.sql);
    let new = view.sql.replacen("sum(", "2 * sum(", 1);
    s.change_structure(replace(KIND, &view, None, &new).unwrap()).await.unwrap();
    assert!(s.table("t_str.top").await.unwrap().sql.contains("* sum("));
    // A view cannot lose a column; it stays as it is.
    let bad = "CREATE VIEW t_str.top AS SELECT 1 AS a";
    let e = s.change_structure(replace(KIND, &view, None, bad).unwrap()).await.unwrap_err();
    assert!(e.message.contains("cannot"), "{e}");
    let mat = s.table("t_str.mat").await.unwrap();
    assert!(replace(KIND, &mat, None, &mat.sql).unwrap_err().contains("materialized"));

    let trigger = &ord.triggers[0];
    assert_eq!(trigger_events(KIND, &trigger.sql), "before insert, update");
    let sql = trigger.sql.replace("5", "6");
    let part = Some((ObjectKind::Trigger, "t1"));
    s.change_structure(replace(KIND, &ord, part, &sql).unwrap()).await.unwrap();
    let now = s.table("t_str.ord").await.unwrap();
    assert!(now.triggers[0].disabled && now.triggers[0].sql.contains("6"), "{:?}", now.triggers);
    let part = Some((ObjectKind::Index, "ix_no"));
    let old = ord.indexes.iter().find(|i| i.name == "ix_no").unwrap();
    let sql = old.sql.replace("UNIQUE ", "").replace("(no)", "(no, total)");
    s.change_structure(replace(KIND, &ord, part, &sql).unwrap()).await.unwrap();
    let e = s.change_structure(replace(KIND, &now, part, &sql.replace("total", "nope")).unwrap()).await.unwrap_err();
    assert!(e.message.contains("nope"), "{e}");
    let now = s.table("t_str.ord").await.unwrap();
    assert_eq!(now.indexes.iter().find(|i| i.name == "ix_no").unwrap().columns, ["no", "total"], "taken back");

    // Everything can be dropped by its entry in the tree.
    let kinds = [ObjectKind::Trigger, ObjectKind::Index, ObjectKind::View, ObjectKind::Procedure, ObjectKind::Function];
    for kind in kinds {
        for o in all.iter().filter(|o| o.kind == kind && !o.automatic) {
            s.change_structure(vec![ddl::drop_object(KIND, o)]).await.unwrap_or_else(|e| panic!("{o:?}: {e}"));
        }
    }
}

#[tokio::test]
async fn changing_tables() {
    let Some(s) = session("t_chg").await else { return };
    let col = |name: &str, t: &str| ddl::NewColumn { name: name.into(), type_name: t.into(), ..Default::default() };
    let mut all: Vec<ddl::NewColumn> = KIND.types().iter().enumerate().map(|(i, t)| col(&format!("C{i}"), t)).collect();
    all[0].key = true;
    all[3].default = "it's".into();
    all[7].default = "true".into();
    all[10].default = "now()".into();
    all[12].default = "'{}'::jsonb".into();
    let created = ddl::create_table(KIND, "t_chg.New", &all).unwrap();
    s.change_structure(vec![created]).await.unwrap();
    let t1 = "t_chg.new";
    assert_eq!(s.table(t1).await.unwrap().columns.len(), all.len());
    let extra = ddl::NewColumn { not_null: true, unique: true, default: "5".into(), ..col("\"Extra\"", "integer") };
    s.change_structure(vec![ddl::add_column(KIND, t1, &extra).unwrap()]).await.unwrap();
    s.change_structure(vec![ddl::rename_column(KIND, t1, "Extra", "more").unwrap()]).await.unwrap();
    s.change_structure(vec![ddl::create_index(KIND, "ix", t1, &["more".into(), "c1".into()], true).unwrap()])
        .await
        .unwrap();
    s.change_structure(vec![ddl::drop_column(KIND, t1, "c2", None)]).await.unwrap();
    s.change_structure(vec![ddl::rename_table(KIND, t1, "newer").unwrap()]).await.unwrap();
    let t2 = s.table("t_chg.newer").await.unwrap();
    assert_eq!((t2.columns.len(), t2.columns.last().unwrap().name.as_str()), (all.len(), "more"));
    // All or none.
    let two = vec!["DROP TABLE t_chg.newer".into(), "DROP TABLE t_chg.nope".into()];
    assert!(s.change_structure(two).await.is_err());
    assert!(s.table("t_chg.newer").await.is_ok());
}

#[tokio::test]
async fn scripts() {
    let Some(s) = session("t_scr").await else { return };
    let r = s
        .run(
            "CREATE TABLE a (x integer, y text);
             INSERT INTO a SELECT g, 'n' || g FROM generate_series(1, 20) g;
             SELECT * FROM a ORDER BY x; UPDATE a SET y = NULL WHERE x < 4 RETURNING x;
             DO $$ BEGIN RAISE NOTICE 'one'; RAISE WARNING 'two'; END $$;
             SELECT 'ö', nope FROM a; SELECT 1"
                .into(),
            10,
        )
        .await
        .unwrap();
    let o = &r.outcomes;
    assert_eq!((o.len(), o[1].affected, o[2].rows.len(), o[2].truncated), (7, Some(20), 10, true));
    assert_eq!((&o[2].columns[..], o[2].reads_only), (&["x".into(), "y".into()][..], true));
    assert_eq!((o[3].rows.len(), o[3].affected, o[3].reads_only), (3, Some(3), false));
    assert_eq!(o[4].note.as_deref(), Some("one\ntwo"));
    let e = o[6].error.as_ref().unwrap();
    assert!(e.message.contains("nope"));
    let sql = "SELECT 'ö', nope FROM a";
    let r1 = s.run(sql.into(), 10).await.unwrap();
    assert_eq!(r1.outcomes[0].error.as_ref().unwrap().offset, Some(sql.find("nope").unwrap()), "in bytes");
    assert!(!r.in_transaction);
    assert_eq!(r.database, server().map(|c| c.database));

    // Transactions, also those that failed.
    assert!(s.run("BEGIN; DELETE FROM a".into(), 10).await.unwrap().in_transaction);
    assert!(!s.run("ROLLBACK".into(), 10).await.unwrap().in_transaction);
    assert_eq!(ok(&s, "SELECT count(*) FROM a").await[0][0], Value::Int(20));
    assert!(s.run("BEGIN; DELETE FROM a; SELECT 1/0".into(), 10).await.unwrap().in_transaction);
    let r = s.run("SELECT 1".into(), 10).await.unwrap();
    assert!(r.outcomes[0].error.as_ref().unwrap().message.contains("Roll back"));
    let r = s.run("COMMIT".into(), 10).await.unwrap();
    assert!(r.outcomes[0].error.as_ref().unwrap().message.contains("taken back"));
    assert!(!r.in_transaction);
    assert_eq!(ok(&s, "SELECT count(*) FROM a").await[0][0], Value::Int(20));

    // COPY, functions with errors, statements that cannot be in a transaction.
    assert_eq!(
        ok(&s, "COPY (SELECT x, y FROM a WHERE x < 3 ORDER BY x) TO STDOUT").await,
        [[t("1\t\\N")], [t("2\t\\N")]]
    );
    let r = s.run("COPY a FROM STDIN".into(), 10).await.unwrap();
    assert!(r.outcomes[0].error.as_ref().unwrap().message.contains("STDIN"));
    ok(&s, "VACUUM a").await;
    ok(&s, "CREATE FUNCTION f() RETURNS void LANGUAGE plpgsql AS $$ BEGIN\n  RAISE EXCEPTION 'own' USING HINT = 'h';\nEND $$").await;
    let r = s.run("SELECT f()".into(), 10).await.unwrap();
    let e = r.outcomes[0].error.as_ref().unwrap();
    assert!(e.message.starts_with("own\nHint: h\nPL/pgSQL function f() line 2"), "{e}");
    let r =
        ok(&s, "SELECT 'NaN'::float8, 'NaN'::numeric, true, NULL, 1.50, ARRAY[1,2], row(1, 'x'), 'x'::bytea, ''").await;
    let Value::Real(nan) = r[0][0] else { panic!() };
    assert!(nan.is_nan());
    let others =
        [t("NaN"), t("true"), Value::Null, n("1.50"), t("{1,2}"), t("(1,x)"), Value::Blob(b"x".to_vec()), t("")];
    assert_eq!(r[0][1..], others);
    let r = s.run("SELECT 1 FROM generate_series(1, 3000000)".into(), 5).await.unwrap();
    assert!(r.outcomes[0].truncated && r.outcomes[0].rows.len() == 5);
    assert_eq!(s.run("  -- nothing\n".into(), 5).await.unwrap().outcomes.len(), 0);
}

#[tokio::test]
async fn stopping() {
    let Some(s) = session("t_stop").await else { return };
    ok(&s, "CREATE TABLE sp (a integer)").await;
    let locks = connect(&server().unwrap()).await.unwrap();
    ok(&locks, "BEGIN; LOCK TABLE t_stop.sp").await;
    let endless = "SELECT a FROM generate_series(1, 2000000000) a";
    for (sql, limit) in [
        ("SELECT pg_sleep(20)", 10),
        ("SELECT count(*) FROM generate_series(1, 2000000000)", 10),
        (endless, 100_000_000),
        ("SELECT * FROM t_stop.sp", 10),
        ("DO $$ BEGIN LOOP PERFORM 1; END LOOP; END $$; SELECT 1", 10),
    ] {
        ok(&s, "BEGIN").await;
        let (other, text) = (s.clone(), sql.to_string());
        let start = Instant::now();
        let running = tokio::spawn(async move { other.run(text, limit).await });
        tokio::time::sleep(Duration::from_millis(400)).await;
        // As the window does it, outside of tokio.
        let other = s.clone();
        std::thread::spawn(move || other.cancel()).join().unwrap();
        let r = running.await.unwrap().unwrap();
        assert!(r.in_transaction);
        let e = r.outcomes.last().unwrap().error.clone().unwrap();
        assert!(e.cancelled, "{sql}: {e}");
        assert!(start.elapsed().as_secs_f32() < 3.0, "{sql}: {:?}", start.elapsed());
        ok(&s, "ROLLBACK").await;
        // It works at once afterwards, and nothing hits what comes next.
        for _ in 0..5 {
            assert_eq!(ok(&s, "SELECT 1").await[0][0], Value::Int(1));
        }
    }
    // A call that nobody waits for any more.
    let _ = tokio::time::timeout(Duration::from_millis(200), s.run("SELECT pg_sleep(5)".into(), 1)).await;
    assert_eq!(ok(&s, "SELECT 1").await[0][0], Value::Int(1));
    // Stopping nothing does no harm.
    s.cancel();
    assert_eq!(ok(&s, "SELECT 1").await[0][0], Value::Int(1));
    // The server ends the connection: it says why, and the next call works.
    let r = s.run("BEGIN; SELECT pg_terminate_backend(pg_backend_pid())".into(), 1).await.unwrap();
    assert!(r.outcomes.last().unwrap().error.as_ref().unwrap().message.contains("terminating"), "{:?}", r.outcomes);
    assert!(!r.in_transaction);
    assert_eq!(ok(&s, "SELECT 1").await[0][0], Value::Int(1));
}

/// The SQL as a server of this version knows it; `None` when it does not at all.
fn own(sql: &str, version: i64) -> Option<String> {
    let since = [("with ties", 13), ("begin atomic", 14), ("merge into", 15)];
    if since.iter().any(|(part, first)| version < *first && sql.contains(part)) {
        return None;
    }
    let mut sql = sql.to_string();
    for (part, first) in [(", j['l'][0]", 14), (" nulls not distinct", 15)] {
        if version < first {
            sql = sql.replace(part, "");
        }
    }
    Some(sql)
}

#[tokio::test]
async fn formatted_sql_does_the_same() {
    let Some(s) = session("t_fmt").await else { return };
    ok(&s, "CREATE TABLE e (id integer, boss integer, name text, pay integer, hired date, \"Tag\" text[], j jsonb)")
        .await;
    ok(&s, "INSERT INTO e SELECT g, NULLIF(g / 2, 0), 'n' || g, g * 10, DATE '2024-01-01' + g, ARRAY['a', 'b' || g], jsonb_build_object('k', g, 'l', jsonb_build_array(g, 2)) FROM generate_series(1, 8) g").await;
    let version = ok(&s, "SELECT current_setting('server_version_num')::int / 10000").await;
    let version: i64 = version[0][0].to_text().parse().unwrap();
    let all = [
        "select e.name, current_date - current_date, user = current_user, \"Tag\"[1], \"Tag\"[1:2], e.\"Tag\" from e where e.id < 5 order by id",
        "select j->'k', j ->> 'k', j #>> '{l,0}', j @> '{\"k\":1}', j ? 'k', j - 'k', j['l'][0] from e order by id",
        "select id::text, pay::numeric(10,2), hired::timestamp with time zone at time zone 'UTC', cast(id as double precision), '5'::character varying(3) from e order by 1",
        "select distinct on (boss) boss, id from e order by boss nulls first, id desc limit 3 offset 1",
        "with recursive t (id, depth) as (select id, 1 from e where boss is null union all select e.id, depth + 1 from e join t on e.boss = t.id) select * from t order by id",
        "with a as materialized (select 1 x) select * from a union all select 2 except select 3 order by 1",
        "select boss, count(*) filter (where pay > 20) n, string_agg(name, ', ' order by id desc) s, array_agg(distinct boss) from e group by boss having count(*) > 0 order by boss",
        "select percentile_cont(0.5) within group (order by pay), sum(pay) over w from e group by pay window w as (partition by pay order by pay rows between unbounded preceding and current row exclude no others) order by 1",
        "select extract(year from hired), extract(epoch from interval '1 day'), date_trunc('month', hired), hired + interval '1' day, hired + interval '2 days' from e order by id",
        "select substring(name from 1 for 1), position('n' in name), trim(both 'n' from name), overlay(name placing 'x' from 1 for 1), left(name, 1), right(name, 1) from e order by id",
        "select * from e, lateral (select e.id * 2 as d) l cross join generate_series(1, 2) with ordinality as g (v, o) where e.id < 3 order by 1, g.o",
        "select boss, id, sum(pay), grouping(boss) from e group by grouping sets ((boss), (id), ()) order by 1, 2, 3",
        "select boss, count(*) from e group by rollup (boss) order by 1, 2",
        "select name from e where name similar to 'n(1|2)' or name ~* '^N3$' or name !~ 'n' or name ilike 'N4' escape '\\' order by name",
        "select id from e where id = any (array[1, 2, 3]) and boss is distinct from 1 and not (id between symmetric 9 and 7) order by id",
        "select id from e where (id, boss) in ((2, 1), (3, 1)) and exists (select from e x where x.id = 1) order by 1",
        "select id from e order by id for update skip locked",
        "select id from e order by id for no key update of e nowait",
        "select case when e.pay > 30 then 'x' else 'y' end c, (select count(*) from e x where x.boss = e.id) n from e left join e b using (boss) order by 1, 2",
        "select $$it's; a$$, $x$ $$ $x$, E'a\\'b\\n', U&'d\\0061t', B'101', X'1F', 1.5e3, -1, - -1, 5 % 3, 2 ^ 3, @ -5, |/ 16, 7 & 3 | 8 # 1, ~1 << 2",
        "select row(1, 'a'), (row(1, 'a'::text)).*, array[[1, 2], [3, 4]], array(select id from e order by id), int4range(1, 5) && int4range(4, 9)",
        "select * from e tablesample bernoulli (100) repeatable (1) order by id fetch first 2 rows only",
        "select id from e order by boss nulls first fetch first 1 rows with ties",
        "values (1, 'a'), (2, 'b')",
        "table e order by id",
        "select x.* from jsonb_to_record('{\"a\":1}') as x (a integer, b text)",
        "select coalesce(null, 1), nullif(1, 2), greatest(1, 2), current_schema, localtimestamp is not null, (timestamp '2024-01-01', interval '1 hour') overlaps (date '2024-01-01', date '2024-01-02')",
        "select max(hired) - min(hired) as day, count(*) as value, 1 as \"Mixed Case\", 2 as \"select\" from e",
        "select * from rows from (generate_series(1, 2), generate_series(1, 3)) as t (a, b)",
        "select name collate \"C\", id operator(pg_catalog.+) 1 from e order by name collate \"C\" using <",
    ];
    let options = FormatOptions::default();
    let mut wrong = Vec::new();
    for sql in all.iter().filter_map(|sql| own(sql, version)) {
        let sql = sql.as_str();
        let before = ok(&s, sql).await;
        let nice = format(sql, KIND, &options).unwrap_or_else(|e| panic!("{sql}\n{e}"));
        for text in [nice.clone(), minimize(&nice, KIND).unwrap(), minimize(sql, KIND).unwrap()] {
            let r = s.run(text.clone(), 10_000).await.unwrap();
            match &r.outcomes[0] {
                o if o.error.is_some() => wrong.push(format!("{text}\n=> {}", o.error.as_ref().unwrap())),
                o if o.rows != before => wrong.push(format!("{text}\n=> other rows")),
                _ => {}
            }
        }
        if format(&nice, KIND, &options).ok().as_ref() != Some(&nice) {
            wrong.push(format!("{nice}\n=> changes when formatted again"));
        }
    }
    let writes = [
        "merge into e t using (select 1 id, 'm' as name) s on t.id = s.id when matched and t.pay > 0 then update set name = s.name when not matched then insert (id, name) values (s.id, s.name)",
        "insert into e (id, name) values (1, 'z'), (2, default) on conflict do nothing returning id, name as n",
        "update e set (name, pay) = (select 'q', 5), \"Tag\"[1] = 'c' from e b where e.boss = b.id and e.id = 2",
        "delete from e using e b where e.boss = b.id and e.id = 8 returning e.*",
        "create table if not exists k (id bigint generated by default as identity primary key, a timestamp without time zone default now(), b character varying(5) check (b <> ''), c integer references k on delete set null deferrable initially deferred, unique nulls not distinct (a, b))",
        "create unique index concurrently if not exists ki on k using btree (lower(b) text_pattern_ops, a desc nulls last) include (c) where a is not null",
        "create or replace view kv as select id from k with check option",
        "create type tt as enum ('a', 'b'); create type cc as (a integer, b text); create domain dd as text check (value like 'a%')",
        "alter table k alter column b type text using b::text, add column z integer not null default 0, add constraint zz check (z >= 0) not valid",
        "comment on column k.b is 'it''s'; grant select, insert on k to public; revoke all on k from public",
        "begin isolation level repeatable read read only; select 1; commit",
        "create function ff(a integer, out b integer) returns integer language plpgsql stable as $$ begin b := a + 1; end; $$; select ff(1)",
        "create function f2(a integer) returns integer language sql begin atomic select a; end; select f2(1)",
        "create procedure pp() language sql as 'select 1'; call pp()",
        "create function trf() returns trigger language plpgsql as 'begin return null; end'; select 1",
        "create trigger kt after insert on k referencing new table as nt for each statement execute function trf(); select count(*) from k",
        "create rule kr as on insert to kv do instead (select 1; select 2)",
        "explain (analyze, costs off) select 1; set local search_path to t_fmt, public; show search_path",
        "truncate k restart identity cascade; drop view kv cascade; drop table k",
    ];
    for sql in writes.iter().filter_map(|sql| own(sql, version)) {
        let sql = sql.as_str();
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
            s.run(sql.into(), 100).await.unwrap();
        }
    }
    assert!(wrong.is_empty(), "{}", wrong.join("\n\n"));
}

#[tokio::test]
async fn exports_can_be_read_back() {
    let Some(s) = session("t_exp").await else { return };
    ok(&s, TYPES).await;
    ok(&s, "INSERT INTO ty (id, f8, f4, nu, tx) VALUES (3, 'NaN', '-Infinity', 'NaN', E'back\\\\slash''\\n')").await;
    let q = query(&s, "t_exp.ty").await;
    let path = std::env::temp_dir().join(format!("dbm-postgres-{}.sql", std::process::id()));
    let sink = Format::Sql.sink(std::fs::File::create(&path).unwrap(), KIND, "t_exp.ty", false);
    assert_eq!(s.export(q.rows(KIND), sink).await.unwrap(), 3);
    let sql = std::fs::read_to_string(&path).unwrap();
    std::fs::remove_file(&path).unwrap();
    // NaN is not equal to itself here.
    let text = |rows: &[Row]| format!("{rows:?}");
    let before = text(&rows(&s, &q).await);
    ok(&s, &format!("DELETE FROM ty; {sql}")).await;
    assert_eq!(text(&rows(&s, &q).await), before);
}

#[tokio::test]
async fn signing_in() {
    let Some(c) = server() else { return };
    let fails = async |c: Connection| connect(&c).await.err().unwrap();
    assert!(fails(Connection { password: "wrong".into(), ..c.clone() }).await.login);
    assert!(fails(Connection { password: String::new(), ..c.clone() }).await.login);
    let e = fails(Connection { database: "nope".into(), ..c.clone() }).await;
    assert!(!e.login && e.message.contains("nope"), "{e}");
    let e = fails(Connection { server: "127.0.0.1:1".into(), ..c.clone() }).await;
    assert!(e.message.contains("port 1"), "{e}");
    // All databases of the server.
    let s = connect(&Connection { database: String::new(), ..c.clone() }).await.unwrap();
    let all = s.databases().await.unwrap();
    assert!(all.iter().any(|d| d.name == c.database && !d.system));
    assert!(all.iter().any(|d| d.name == "template1" && d.system));
    assert!(s.run("SELECT 1".into(), 1).await.unwrap().database.is_some());
}

#[tokio::test]
async fn many_rows() {
    let Some(s) = session("t_many").await else { return };
    ok(&s, "CREATE TABLE big AS SELECT g AS id, 'row ' || g AS name, g % 100 AS k FROM generate_series(1, 200000) g; ALTER TABLE big ADD PRIMARY KEY (id)").await;
    let q = query(&s, "t_many.big").await;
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
}

#[tokio::test]
async fn importing() {
    let Some(s) = session("t_imp").await else { return };
    ok(&s, TYPES).await;
    ok(&s, "INSERT INTO ty (id, f8, f4, nu, tx) VALUES (3, 'NaN', '-Infinity', 'NaN', E'back\\\\slash''\\n'), (4, 0, 0, 0, '')").await;
    import::round_trips(&s, "t_imp.ty", "DELETE FROM ty", &[]).await;
    // Own numbers, after which the server's go on.
    ok(&s, "CREATE TABLE a (id int GENERATED ALWAYS AS IDENTITY PRIMARY KEY, \"No\" serial, t text); INSERT INTO a (t) VALUES ('x'), ('y')").await;
    import::round_trips(&s, "t_imp.a", "TRUNCATE a RESTART IDENTITY", &[]).await;
    ok(&s, "INSERT INTO a (t) VALUES ('z')").await;
    let last = rows(&s, &query(&s, "t_imp.a").await).await.pop().unwrap();
    assert_eq!(last.values, [Value::Int(3), Value::Int(3), t("z")]);
    ok(&s, "CREATE TABLE m (id integer PRIMARY KEY, name varchar(50) NOT NULL, amount numeric(10,2), day timestamp, note text)").await;
    import::many(&s, "t_imp.m").await;
}

#[tokio::test]
async fn changing_columns() {
    let Some(s) = session("t_alter").await else { return };
    ok(&s, "CREATE DOMAIN dom AS integer; CREATE TABLE a (id integer GENERATED ALWAYS AS IDENTITY, k integer PRIMARY KEY, s serial,
        c varchar(20) COLLATE \"C\" DEFAULT '5', b boolean DEFAULT true, n numeric(9,3) UNIQUE, d dom DEFAULT 3,
        l text[] DEFAULT '{}', ts timestamp DEFAULT now(), \"Up\" text, g integer GENERATED ALWAYS AS (k * 2) STORED);
        CREATE UNIQUE INDEX ub ON a (ts); COMMENT ON COLUMN a.c IS 'note';
        INSERT INTO a (k, c, n, \"Up\") VALUES (1, '12', 1.5, 'abcdef')").await;
    alter::nothing_is_lost(&s, "t_alter.a", &[]).await;

    let t = alter::alter(&s, "t_alter.a", "c", |c| c.type_name = "varchar(50)".into()).await;
    assert!(t.sql.contains("\"c\" varchar(50) COLLATE pg_catalog.\"C\" DEFAULT '5'::character varying"), "{}", t.sql);
    let t = alter::alter(&s, "t_alter.a", "c", |c| c.type_name = "integer".into()).await;
    assert!(t.columns[3].type_name == "integer" && t.columns[3].default.is_some());
    ok(&s, "INSERT INTO a (k) VALUES (2)").await;
    assert_eq!(ok(&s, "SELECT c FROM a ORDER BY k").await, [[Value::Int(12)], [Value::Int(5)]]);
    for name in ["id", "s"] {
        let t = alter::alter(&s, "t_alter.a", name, |c| c.type_name = "bigint".into()).await;
        assert_eq!(t.columns.iter().find(|c| c.name == name).unwrap().type_name, "bigint");
    }
    ok(&s, "INSERT INTO a (k, ts) VALUES (3, '2024-01-01')").await;
    assert_eq!(ok(&s, "SELECT id, s FROM a WHERE k = 3").await, [[Value::Int(3), Value::Int(3)]]);

    // A text that is too long is an error, and is not cut.
    let e = alter::try_alter(&s, "t_alter.a", "Up", |c| c.type_name = "varchar(3)".into()).await.unwrap_err();
    assert!(e.message.contains("too long"), "{e}");
    let t = alter::alter(&s, "t_alter.a", "Up", |c| {
        (c.name, c.type_name, c.default) = ("low".into(), "varchar(30)".into(), "it's".into());
        c.unique = true;
    })
    .await;
    let c = &t.columns[9];
    assert_eq!((c.name.as_str(), c.default.as_deref()), ("low", Some("'it''s'::character varying")));
    for name in ["low", "n", "ts"] {
        let t = alter::alter(&s, "t_alter.a", name, |c| (c.unique, c.default) = (false, "".into())).await;
        let c = t.columns.iter().find(|c| c.name == name).unwrap();
        assert!(c.default.is_none() && !ddl::as_new(KIND, &t, c).unique, "{name}");
    }
    let before = s.table("t_alter.a").await.unwrap();
    let fails = alter::try_alter(&s, "t_alter.a", "low", |c| (c.not_null, c.unique) = (true, true)).await;
    assert!(fails.is_err());
    assert_eq!(s.table("t_alter.a").await.unwrap(), before);
}

#[tokio::test]
async fn foreign_keys() {
    let Some(s) = session("t_keys").await else { return };
    ok(
        &s,
        "CREATE TABLE t_keys.p (x int, y int, PRIMARY KEY (x, y)); INSERT INTO t_keys.p VALUES (1, 1);
        CREATE TABLE t_keys.\"C c\" (id int PRIMARY KEY, a int, b int); INSERT INTO t_keys.\"C c\" (id) VALUES (7)",
    )
    .await;
    alter::foreign_keys(&s, "t_keys.C c", "t_keys.p", ["a", "b", "x", "y"]).await;
}

#[tokio::test]
async fn primary_keys_and_checks() {
    let Some(s) = session("t_prim").await else { return };
    ok(&s, "CREATE TABLE t_prim.\"T t\" (a int, b int, c int NOT NULL, n int CHECK (n < 100) NOT NULL, CONSTRAINT \"my key\" PRIMARY KEY (a));
        INSERT INTO t_prim.\"T t\" VALUES (1, 1, 1, 4); INSERT INTO t_prim.\"T t\" VALUES (2, 2, 2, 4)").await;
    alter::primary_keys(&s, "t_prim.T t", ["a", "b", "c", "n"]).await;
    alter::checks(&s, "t_prim.T t", "n").await;
}
