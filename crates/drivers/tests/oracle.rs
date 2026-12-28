//! Against a real Oracle server. `DB_MANAGER_TEST_ORACLE` is
//! `host:port/service|user|password`; without it these tests do nothing.
//! Each works on objects with a prefix of its own in the user's schema.

mod alter;
mod import;

use dbm_core::ddl;
use dbm_core::edits::{Edits, NewRow, Origin, Row, RowKey};
use dbm_core::export::Format;
use dbm_core::filter::Filter;
use dbm_core::query::TableQuery;
use dbm_core::replace::{replace, trigger_events};
use dbm_core::schema::{Identity, ObjectKind};
use dbm_core::sql::format::{FormatOptions, format};
use dbm_core::sql::minimize::minimize;
use dbm_core::{Connection, DbKind, Value, conn_string};
use dbm_drivers::{Session, connect};
use std::sync::Arc;
use std::time::{Duration, Instant};

const KIND: DbKind = DbKind::Oracle;

fn server() -> Option<Connection> {
    let all = std::env::var("DB_MANAGER_TEST_ORACLE").ok()?;
    let mut parts = all.splitn(3, '|').map(String::from);
    let mut c = conn_string::parse(&parts.next()?, KIND).unwrap().connection;
    c.user = parts.next()?;
    c.password = parts.next()?;
    Some(c)
}

/// A session, without the objects that begin with this prefix.
async fn session(prefix: &str) -> Option<Arc<dyn Session>> {
    let s = connect(&server()?).await.unwrap();
    let drop = format!(
        "BEGIN
           FOR o IN (SELECT object_name n, object_type t FROM user_objects WHERE object_name LIKE '{prefix}\\_%' ESCAPE '\\'
                     AND object_type IN ('VIEW', 'TABLE', 'PROCEDURE', 'FUNCTION', 'PACKAGE', 'MATERIALIZED VIEW', 'TYPE', 'SEQUENCE')
                     ORDER BY DECODE(object_type, 'MATERIALIZED VIEW', 1, 'VIEW', 2, 'TABLE', 3, 4)) LOOP
             BEGIN
               EXECUTE IMMEDIATE 'DROP ' || o.t || ' \"' || o.n || '\"' || CASE o.t WHEN 'TABLE' THEN ' CASCADE CONSTRAINTS PURGE' END;
             EXCEPTION WHEN OTHERS THEN IF SQLCODE NOT IN (-942, -4043, -12003) THEN RAISE; END IF;
             END;
           END LOOP;
         END;"
    );
    ok(&s, &drop).await;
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

fn full(name: &str) -> String {
    format!("{}.{name}", server().unwrap().user.to_uppercase())
}

async fn query(s: &Arc<dyn Session>, name: &str) -> TableQuery {
    TableQuery::all(Arc::new(s.table(&full(name)).await.unwrap()))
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

const TYPES: &str = "CREATE TABLE ty_all (id NUMBER(9) PRIMARY KEY, n38 NUMBER(38), n2 NUMBER(10,2), n NUMBER, f FLOAT,
    bf BINARY_FLOAT, bd BINARY_DOUBLE, v VARCHAR2(20 CHAR), nv NVARCHAR2(20), ch CHAR(5), d DATE, ts TIMESTAMP(3),
    tz TIMESTAMP WITH TIME ZONE, tl TIMESTAMP WITH LOCAL TIME ZONE, ym INTERVAL YEAR TO MONTH,
    ds INTERVAL DAY TO SECOND, r RAW(10), cl CLOB, nc NCLOB, bl BLOB, x XMLTYPE, js JSON, bo BOOLEAN);
  INSERT INTO ty_all VALUES (1, 12345678901234567890123456789012345678, -0.5, 1/3, 1.5, 1.1, 1e300d, 'äöü€', N'日本',
    'ab', DATE '2024-02-29', TIMESTAMP '2024-01-02 03:04:05.678', TIMESTAMP '2024-01-02 03:04:05.6 +02:00',
    TIMESTAMP '2024-01-02 03:04:05', INTERVAL '1-2' YEAR TO MONTH, INTERVAL '-3 04:05:06.7' DAY TO SECOND, 'AB01',
    'text', N'ntext', HEXTORAW('00FF'), XMLTYPE('<a>1</a>'), '{\"a\":[1,true,null,\"x\"]}', TRUE);
  INSERT INTO ty_all (id) VALUES (2);
  COMMIT;";

#[tokio::test]
async fn every_type_is_read_edited_and_filtered() {
    let Some(s) = session("TY").await else { return };
    ok(&s, TYPES).await;
    let q = query(&s, "TY_ALL").await;
    assert_eq!(q.table.identity, Identity::Key(vec![0]));
    let col = |name: &str| q.table.columns.iter().position(|c| c.name == name).unwrap();
    let all = rows(&s, &q).await;
    let first = |c: &str| all[0].values[col(c)].clone();
    assert_eq!(first("N38"), n("12345678901234567890123456789012345678"));
    assert_eq!(first("N2"), n("-0.5"));
    assert!(q.table.columns.iter().all(|c| !c.generated));
    assert_eq!((first("BF"), first("BD")), (Value::Real(1.1), Value::Real(1e300)));
    assert_eq!((first("V"), first("NV"), first("CH")), (t("äöü€"), t("日本"), t("ab   ")));
    assert_eq!((first("D"), first("TS")), (t("2024-02-29 00:00:00"), t("2024-01-02 03:04:05.678")));
    assert_eq!(first("TZ"), t("2024-01-02 03:04:05.600000 +02:00"));
    assert_eq!((first("YM"), first("DS")), (t("+01-02"), t("-03 04:05:06.700000")));
    assert_eq!((first("R"), first("BL")), (Value::Blob(vec![0xAB, 1]), Value::Blob(vec![0, 255])));
    assert_eq!((first("CL"), first("NC"), first("BO")), (t("text"), t("ntext"), t("TRUE")));
    assert_eq!((first("X"), first("JS")), (t("<a>1</a>"), t("{\"a\":[1,true,null,\"x\"]}")));
    assert!(all[1].values[1..].iter().all(Value::is_null));

    // Every value can be found again by its filter, as text and by comparing.
    for (i, c) in q.table.columns.iter().enumerate() {
        let shown = first(&c.name).to_text().to_string();
        // A number without end is shown with more digits than Oracle writes.
        let part = match c.name.as_str() {
            "N" => "0.33333".into(),
            "BD" => "1.0".into(),
            _ => shown.clone(),
        };
        for text in [part, format!("={shown}")] {
            let filter = Filter::parse(&text, c.affinity).unwrap();
            let q = TableQuery { filters: vec![(i, filter.clone())], ..q.clone() };
            let found = s.count(&q).await.unwrap_or_else(|e| panic!("{} {filter:?}: {e}", c.name));
            assert_eq!(found, 1, "{} {filter:?}", c.name);
        }
        let q = TableQuery { filters: vec![(i, Filter::Null)], ..q.clone() };
        assert_eq!(s.count(&q).await.unwrap(), u64::from(i > 0), "{}", c.name);
        if !matches!(c.name.as_str(), "X" | "JS") {
            let q = TableQuery { sort: Some((i, true)), ..q.clone() };
            assert_eq!(rows(&s, &q).await.len(), usize::from(i > 0), "{}", c.name);
        }
    }

    // Each column alone, checked against what was read.
    let new = [
        ("N38", n("-7")),
        ("N2", n("12.25")),
        ("N", n("0.00000000000000000001")),
        ("F", n("2.5")),
        ("BF", Value::Real(0.1)),
        ("BD", Value::Real(-2.5e-9)),
        ("V", t("it's")),
        ("NV", t("語")),
        ("CH", t("xyz")),
        ("D", t("2023-12-31 23:59:58")),
        ("TS", t("2020-02-02 02:02:02.002")),
        ("TZ", t("2020-02-02 02:02:02.5 -05:30")),
        ("TL", t("2020-02-02 02:02:02")),
        ("YM", t("-03-04")),
        ("DS", t("+01 00:00:01.5")),
        ("R", Value::Blob(vec![1, 2, 3])),
        ("CL", t("a longer text")),
        ("NC", t("語")),
        ("BL", Value::Blob(vec![9])),
        ("X", t("<b>ü</b>")),
        ("JS", t("{\"b\":2}")),
        ("BO", t("false")),
    ];
    for row in 0..2 {
        for (name, value) in &new {
            let all = rows(&s, &q).await;
            let mut e = Edits::default();
            e.set(RowKey::of(&q.table, &all[row]).unwrap(), &all[row], col(name), value.clone());
            s.apply(e.statements(KIND, &q.table)).await.unwrap_or_else(|e| panic!("{name}: {}", e.message));
        }
        let now = &rows(&s, &q).await[row].values;
        for (name, value) in &new {
            let got = &now[col(name)];
            let expected = match *name {
                "CH" => t("xyz  "),
                "TZ" => t("2020-02-02 02:02:02.500000 -05:30"),
                "TL" => t("2020-02-02 02:02:02.000000"),
                "DS" => t("+01 00:00:01.500000"),
                "BO" => t("FALSE"),
                _ => value.clone(),
            };
            assert_eq!(*got, expected, "{name}");
            // The whole value, as the cell dialog reads it.
            assert_eq!(s.cell(&q.table, &rows(&s, &q).await[row], col(name)).await.unwrap(), Some(expected), "{name}");
        }
    }
    // And back to nothing; empty text is NULL here.
    let all = rows(&s, &q).await;
    let mut e = Edits::default();
    for (i, _) in q.table.columns.iter().enumerate().skip(1) {
        let nothing = if i % 2 == 0 && q.table.columns[i].type_name.contains("CHAR") { t("") } else { Value::Null };
        e.set(RowKey::of(&q.table, &all[0]).unwrap(), &all[0], i, nothing);
    }
    s.apply(e.statements(KIND, &q.table)).await.unwrap();
    assert!(rows(&s, &q).await[0].values[1..].iter().all(Value::is_null));
}

#[tokio::test]
async fn values_in_free_queries() {
    let Some(s) = session("FQ").await else { return };
    ok(&s, &TYPES.replace("ty_all", "fq_all")).await;
    let r = ok(
        &s,
        "SELECT tz, tl, ym, ds, js, bo, d, ts, bl, cl, 1e125 big, TO_VECTOR('[1,2.5]') ve, CURSOR(SELECT 1 FROM dual) cu,
         ROWID, '' e FROM fq_all WHERE id = 1",
    )
    .await;
    assert_eq!(r[0][0], t("2024-01-02 01:04:05.600000 +00:00"));
    assert!(r[0][1].to_text().ends_with("+00:00"));
    assert_eq!((&r[0][2], &r[0][3]), (&t("+01-02"), &t("-03 04:05:06.700000")));
    assert_eq!((&r[0][4], &r[0][5]), (&t("{\"a\":[1,true,null,\"x\"]}"), &t("TRUE")));
    assert_eq!((&r[0][6], &r[0][7]), (&t("2024-02-29 00:00:00"), &t("2024-01-02 03:04:05.678")));
    assert_eq!((&r[0][8], &r[0][9]), (&Value::Blob(vec![0, 255]), &t("text")));
    assert_eq!(r[0][10].to_text().len(), 126);
    assert_eq!((&r[0][11], &r[0][12], &r[0][14]), (&t("[1,2.5]"), &t("(CURSOR)"), &Value::Null));
    let r = s.run("SELECT * FROM fq_all".into(), 10).await.unwrap();
    let e = r.outcomes[0].error.as_ref().unwrap();
    assert!(e.message.contains("XMLSERIALIZE"), "{e}");
    assert_eq!(ok(&s, "SELECT 1 FROM dual").await, vec![vec![n("1")]], "goes on after it");
}

#[tokio::test]
async fn long_values() {
    let Some(s) = session("LO").await else { return };
    ok(&s, "CREATE TABLE lo_t (id NUMBER PRIMARY KEY, c CLOB, b BLOB, l LONG, e CLOB DEFAULT EMPTY_CLOB())").await;
    let q = query(&s, "LO_T").await;
    let (text, bytes) = ("ä€x".repeat(50_000), vec![7u8; 200_000]);
    let mut e = Edits::default();
    e.new_rows.push(NewRow::from([(0, n("1")), (1, Value::text(&*text)), (2, Value::Blob(bytes.clone()))]));
    e.new_rows.push(NewRow::from([(0, n("2")), (1, Value::text("ü".repeat(40_000)))]));
    s.apply(e.statements(KIND, &q.table)).await.unwrap();
    ok(&s, "UPDATE lo_t SET l = 'old'; COMMIT").await;
    let all = rows(&s, &q).await;
    assert!(matches!(&all[0].values[1], Value::Big { text: true, len: 150_000, .. }), "{:?}", all[0].values[1]);
    assert!(matches!(&all[0].values[2], Value::Big { text: false, len: 200_000, .. }));
    assert_eq!(all[0].values[3], t("(LONG)"));
    assert_eq!(all[0].values[4], t(""), "not NULL");
    assert_eq!(all[1].values[1], Value::text("ü".repeat(40_000)), "counted in characters");
    assert_eq!(s.cell(&q.table, &all[0], 1).await.unwrap(), Some(Value::Text(text.clone())));
    assert_eq!(s.cell(&q.table, &all[0], 2).await.unwrap(), Some(Value::Blob(bytes)));
    // Changing long, empty and NULL values.
    let mut e = Edits::default();
    let key = |i: usize| RowKey::of(&q.table, &all[i]).unwrap();
    e.set(key(0), &all[0], 1, Value::text(format!("{text}!")));
    e.set(key(0), &all[0], 2, Value::Null);
    e.set(key(0), &all[0], 4, t("filled"));
    e.set(key(1), &all[1], 1, t("short"));
    e.set(key(1), &all[1], 2, Value::Blob(vec![1; 70_000]));
    s.apply(e.statements(KIND, &q.table)).await.unwrap();
    let r = ok(&s, "SELECT LENGTH(c), LENGTH(b), DBMS_LOB.SUBSTR(e, 10, 1) FROM lo_t ORDER BY id").await;
    assert_eq!(r, vec![vec![n("150001"), Value::Null, t("filled")], vec![n("5"), n("70000"), Value::Null]]);
}

#[tokio::test]
async fn rows_without_a_key_and_conflicts() {
    let Some(s) = session("NK").await else { return };
    ok(&s, "CREATE TABLE \"NK_my.Table\" (\"a b\" VARCHAR2(20), n NUMBER GENERATED ALWAYS AS (LENGTH(\"a b\")))").await;
    ok(&s, "INSERT INTO \"NK_my.Table\" (\"a b\") SELECT 'same' FROM dual CONNECT BY LEVEL <= 3; COMMIT").await;
    let name = format!("[{}].[NK_my.Table]", server().unwrap().user.to_uppercase());
    let q = TableQuery::all(Arc::new(s.table(&name).await.unwrap()));
    assert_eq!(q.table.identity, Identity::RowId("ROWID".into()));
    assert!(q.table.columns[1].generated);
    let all = rows(&s, &q).await;
    let mut e = Edits::default();
    e.set(RowKey::of(&q.table, &all[1]).unwrap(), &all[1], 0, t("changed"));
    e.set_deleted(RowKey::of(&q.table, &all[2]).unwrap(), &all[2], true);
    e.new_rows.push(NewRow::new());
    s.apply(e.statements(KIND, &q.table)).await.unwrap();
    let now: Vec<Value> = rows(&s, &q).await.into_iter().map(|mut r| r.values.remove(0)).collect();
    assert_eq!(now.iter().filter(|v| **v == t("same")).count(), 1);
    assert_eq!((now.len(), now.contains(&t("changed")), now.contains(&Value::Null)), (3, true, true));

    // Someone else was faster: nothing is changed, and the row is named.
    let all = rows(&s, &q).await;
    ok(&s, "UPDATE \"NK_my.Table\" SET \"a b\" = 'other' WHERE \"a b\" = 'changed'; COMMIT").await;
    let i = all.iter().position(|r| r.values[0] == t("changed")).unwrap();
    let j = all.iter().position(|r| r.values[0] == t("same")).unwrap();
    let mut e = Edits::default();
    e.set(RowKey::of(&q.table, &all[j]).unwrap(), &all[j], 0, t("mine"));
    e.set(RowKey::of(&q.table, &all[i]).unwrap(), &all[i], 0, t("mine"));
    let err = s.apply(e.statements(KIND, &q.table)).await.unwrap_err();
    assert!(err.conflict);
    assert_eq!(err.origin, Some(Origin::Row(RowKey::of(&q.table, &all[i]).unwrap())));
    let left = ok(&s, "SELECT COUNT(*) FROM \"NK_my.Table\" WHERE \"a b\" = 'mine'").await;
    assert_eq!(left[0][0], n("0"));
    // Read only connections change nothing.
    let s = connect(&Connection { read_only: true, ..server().unwrap() }).await.unwrap();
    assert!(s.apply(e.statements(KIND, &q.table)).await.is_err());
    assert!(s.run("DELETE FROM \"NK_my.Table\"".into(), 1).await.is_err());
    assert!(s.run("BEGIN x; END;".into(), 1).await.is_err());
    assert!(s.run("SELECT * FROM \"NK_my.Table\"".into(), 1).await.is_ok());
}

#[tokio::test]
async fn structure_and_replacing() {
    let Some(s) = session("ST").await else { return };
    let script = "CREATE TABLE st_cust (id NUMBER GENERATED BY DEFAULT AS IDENTITY PRIMARY KEY, name VARCHAR2(50 CHAR) DEFAULT 'x' NOT NULL,
             code NUMBER(5) CONSTRAINT st_code UNIQUE, made DATE DEFAULT SYSDATE, CONSTRAINT st_ck CHECK (code > 0));
         CREATE TABLE st_order (a NUMBER(5), b NUMBER(5), cust NUMBER REFERENCES st_cust (id) ON DELETE CASCADE, PRIMARY KEY (b, a));
         CREATE INDEX st_i1 ON st_cust (UPPER(name), made DESC);
         CREATE UNIQUE INDEX st_i2 ON st_cust (name);
         CREATE VIEW st_v AS SELECT id, name AS n FROM st_cust WHERE id > 0;
         CREATE VIEW st_v2 (p, q) AS SELECT id, name FROM st_cust;
         CREATE MATERIALIZED VIEW st_mv AS SELECT COUNT(*) c FROM st_cust;
         CREATE OR REPLACE TRIGGER st_tr BEFORE INSERT OR UPDATE ON st_cust FOR EACH ROW
         BEGIN
           :new.name := TRIM(:new.name);
         END;
         /
         CREATE PROCEDURE st_p (a NUMBER) IS BEGIN DBMS_OUTPUT.PUT_LINE('got ' || a); END;
         /
         CREATE PACKAGE st_k AS FUNCTION f RETURN NUMBER; END st_k;
         /
         CREATE PACKAGE BODY st_k AS
           FUNCTION f RETURN NUMBER IS BEGIN RETURN 42; END f;
         BEGIN
           NULL;
         END st_k;
         /";
    ok(&s, script).await;
    let objects = s.objects().await.unwrap();
    let find =
        |name: &str| objects.iter().filter(|o| o.name == name).map(|o| (o.kind, o.detail.as_str())).collect::<Vec<_>>();
    assert_eq!(find("ST_CUST"), vec![(ObjectKind::Table, "")]);
    assert_eq!(find("ST_MV"), vec![(ObjectKind::View, "materialized")]);
    assert_eq!(find("ST_I2"), vec![(ObjectKind::Index, "unique")]);
    assert_eq!(find("ST_TR"), vec![(ObjectKind::Trigger, "")]);
    assert_eq!(find("ST_P"), vec![(ObjectKind::Procedure, "")]);
    assert_eq!(find("ST_K"), vec![(ObjectKind::Package, "")]);
    assert!(objects.iter().any(|o| o.kind == ObjectKind::Index && o.name == "ST_CODE" && o.automatic));
    assert!(!objects.iter().any(|o| o.schema.as_deref() == Some("SYS")), "Oracle's own schemas are left out");

    let c = s.table(&full("ST_CUST")).await.unwrap();
    assert_eq!(c.columns[0].key, 1);
    assert!(c.columns[0].auto && !c.columns[0].generated && c.columns[0].default.is_none());
    assert_eq!(c.columns[1].type_name, "VARCHAR2(50 CHAR)");
    assert_eq!(c.columns[1].default.as_deref(), Some("'x'"));
    assert_eq!(c.indexes[0].sql.matches("PRIMARY KEY").count(), 1);
    let i1 = c.indexes.iter().find(|i| i.name == "ST_I1").unwrap();
    assert!(i1.exact && i1.columns == ["UPPER(\"NAME\")", "MADE"] && i1.descending == [false, true], "{i1:?}");
    assert_eq!(trigger_events(KIND, &c.triggers[0].sql), "before insert, update");
    let o = s.table(&full("ST_ORDER")).await.unwrap();
    assert_eq!(o.identity, Identity::Key(vec![1, 0]));
    assert_eq!((&*o.foreign_keys[0].table, &*o.foreign_keys[0].on_delete), (&*full("ST_CUST"), "CASCADE"));
    assert_eq!(s.referenced_by(&full("ST_CUST")).await.unwrap(), vec![full("ST_ORDER")]);
    let v = s.table(&full("ST_V")).await.unwrap();
    assert!(v.sql.ends_with("\"ST_V\" AS\nSELECT id, name AS n FROM st_cust WHERE id > 0"), "{}", v.sql);
    assert!(s.table(&full("ST_V2")).await.unwrap().sql.contains("(\"P\", \"Q\")"));
    assert!(s.table(&full("ST_MV")).await.unwrap().sql.starts_with("CREATE MATERIALIZED VIEW"));
    assert!(s.table(&full("NOPE")).await.is_err());

    // The SQL that is shown makes the same table, with all its parts.
    let whole = |t: &dbm_core::schema::TableInfo| {
        let mut sql = t.sql.clone();
        for i in t.indexes.iter().filter(|i| !i.automatic) {
            sql.push_str(&format!(";\n{}", i.sql));
        }
        for t in &t.triggers {
            sql.push_str(&format!(";\n{}\n/\n", t.sql));
        }
        sql
    };
    let sql = whole(&c);
    ok(&s, "DROP TABLE st_order; DROP TABLE st_cust CASCADE CONSTRAINTS PURGE;").await;
    ok(&s, &sql).await;
    assert_eq!(whole(&s.table(&full("ST_CUST")).await.unwrap()), sql);

    // Definitions run as they are.
    for name in ["ST_P", "ST_K"] {
        let text = s.definition(&full(name)).await.unwrap();
        ok(&s, &text).await;
        assert_eq!(s.definition(&full(name)).await.unwrap(), text);
    }
    assert_eq!(ok(&s, "SELECT st_k.f FROM dual").await[0][0], n("42"));

    // View, trigger and index in the place of the old ones.
    let v = s.table(&full("ST_V")).await.unwrap();
    s.change_structure(replace(KIND, &v, None, &v.sql.replace("id > 0", "id > 1")).unwrap()).await.unwrap();
    assert!(s.table(&full("ST_V")).await.unwrap().sql.contains("id > 1"));
    assert!(replace(KIND, &v, None, &v.sql.replace("ST_V", "ST_W")).is_err());
    ok(&s, "ALTER TRIGGER st_tr DISABLE").await;
    let c = s.table(&full("ST_CUST")).await.unwrap();
    let part = Some((ObjectKind::Trigger, "ST_TR"));
    s.change_structure(replace(KIND, &c, part, &c.triggers[0].sql.replace("TRIM", "UPPER")).unwrap()).await.unwrap();
    let now = s.table(&full("ST_CUST")).await.unwrap();
    assert!(now.triggers[0].disabled && now.triggers[0].sql.contains("UPPER"));
    let bad = now.triggers[0].sql.replace(":new.name :=", ":new.nome :=");
    let e = s.change_structure(replace(KIND, &now, part, &bad).unwrap()).await.unwrap_err();
    assert!(e.message.contains("NOME"), "{e}");
    assert!(bad[e.offset.unwrap()..].trim_start().starts_with(":new.nome"), "{:?}", &bad[e.offset.unwrap()..]);
    let part = Some((ObjectKind::Index, "ST_I2"));
    let i2 = now.indexes.iter().find(|i| i.name == "ST_I2").unwrap();
    s.change_structure(replace(KIND, &now, part, &i2.sql.replace("(\"NAME\")", "(\"NAME\", \"ID\")")).unwrap())
        .await
        .unwrap();
    let now = s.table(&full("ST_CUST")).await.unwrap();
    assert_eq!(now.indexes.iter().find(|i| i.name == "ST_I2").unwrap().columns, ["NAME", "ID"]);
}

#[tokio::test]
async fn changing_tables() {
    let Some(s) = session("CH").await else { return };
    let new = |name: &str, ty: &str, key: bool| ddl::NewColumn {
        name: name.into(),
        type_name: ty.into(),
        key,
        ..Default::default()
    };
    let run = async |sql: String| s.change_structure(vec![sql]).await.unwrap();
    run(ddl::create_table(KIND, "ch_a", &[new("id", "NUMBER", true), new("\"Text\"", "VARCHAR2(10)", false)]).unwrap())
        .await;
    let c =
        ddl::NewColumn { default: "abc".into(), not_null: true, unique: true, ..new("extra", "VARCHAR2(9)", false) };
    run(ddl::add_column(KIND, &full("CH_A"), &c).unwrap()).await;
    run(ddl::rename_column(KIND, &full("CH_A"), "Text", "words").unwrap()).await;
    run(ddl::create_index(KIND, "ch_i", &full("CH_A"), &["WORDS".into()], false).unwrap()).await;
    run(ddl::rename_table(KIND, &full("CH_A"), "ch_b").unwrap()).await;
    let t = s.table(&full("CH_B")).await.unwrap();
    assert_eq!(t.columns.iter().map(|c| c.name.as_str()).collect::<Vec<_>>(), ["ID", "WORDS", "EXTRA"]);
    let objects = s.objects().await.unwrap();
    let object = |name: &str| objects.iter().find(|o| o.name == name).unwrap();
    run(ddl::drop_object(KIND, object("CH_I"))).await;
    run(ddl::drop_column(KIND, &full("CH_B"), "EXTRA", None)).await;
    run(ddl::drop_object(KIND, object("CH_B"))).await;
    assert!(s.table(&full("CH_B")).await.is_err());
    let e = s.change_structure(vec!["CREATE TABLE ch_c (a NUMBER, b NOPE)".into()]).await.unwrap_err();
    assert!(e.message.starts_with("ORA-"), "{e}");
}

#[tokio::test]
async fn scripts() {
    let Some(s) = session("SC").await else { return };
    let r = s
        .run(
            "CREATE TABLE sc_t (a NUMBER);\nINSERT INTO sc_t SELECT LEVEL FROM dual CONNECT BY LEVEL <= 5;\n\
             BEGIN DBMS_OUTPUT.PUT_LINE('hällo'); DBMS_OUTPUT.PUT_LINE('b'); END;\n/\nSELECT * FROM sc_t ORDER BY a;"
                .into(),
            3,
        )
        .await
        .unwrap();
    assert_eq!(r.outcomes.len(), 4, "{:?}", r.outcomes);
    assert_eq!((r.outcomes[0].affected, r.outcomes[1].affected), (None, Some(5)));
    assert_eq!(r.outcomes[2].note.as_deref(), Some("hällo\nb"));
    assert_eq!((r.outcomes[3].rows.len(), r.outcomes[3].truncated, r.outcomes[3].reads_only), (3, true, true));
    assert!(r.in_transaction);
    let r = s.run("ROLLBACK; SELECT COUNT(*) FROM sc_t".into(), 3).await.unwrap();
    assert!(!r.in_transaction);
    assert_eq!(r.outcomes[1].rows[0][0], n("0"));

    // What was not committed goes with the session.
    let other = connect(&server().unwrap()).await.unwrap();
    assert!(other.run("INSERT INTO sc_t VALUES (9)".into(), 1).await.unwrap().in_transaction);
    drop(other);
    assert_eq!(ok(&s, "SELECT COUNT(*) FROM sc_t").await[0][0], n("0"));

    // Where an error is.
    for (sql, at) in [
        ("SELECT 'ä€' FROM dual;\nSELECT 1,\n nope FROM dual", "nope"),
        ("SELECT * FROM sc_nope", "sc_nope"),
        ("SELECT 1 FROM dual;\nBEGIN\n  NULL;\n  nope;\nEND;", "nope"),
        ("SELECT 1 FROM dual;\nDECLARE n NUMBER := 0;\nBEGIN\n  n := 1;\n  n := 1 / (n - 1);\nEND;", "n := 1 /"),
        ("CREATE PROCEDURE sc_p IS\n  a NUMBER;\nBEGIN\n  a := nope;\nEND;", "nope"),
        (
            "-- x\nCREATE OR REPLACE TRIGGER sc_tr BEFORE INSERT ON sc_t\nFOR EACH ROW\nBEGIN\n  :new.a := nope;\nEND;",
            "nope",
        ),
        (
            "CREATE OR REPLACE TRIGGER sc_tr BEFORE INSERT ON sc_t\nFOR EACH ROW\nDECLARE\n  a NUMBER;\nBEGIN\n  a := nope;\nEND;",
            "nope",
        ),
    ] {
        let r = s.run(sql.into(), 10).await.unwrap();
        let e = r.outcomes.last().unwrap().error.clone().unwrap_or_else(|| panic!("{sql}"));
        let there = &sql[e.offset.unwrap_or_else(|| panic!("{sql}: {e}"))..];
        assert!(there.trim_start().starts_with(at), "{sql}\n{e}\n{there}");
    }
    ok(&s, "DROP TRIGGER sc_tr").await;
    let r = s.run(
        "CREATE OR REPLACE PROCEDURE sc_p (a NUMBER) IS BEGIN DBMS_OUTPUT.PUT_LINE(a); END;\n/\nEXEC sc_p(7)".into(),
        1,
    );
    assert_eq!(r.await.unwrap().outcomes[1].note.as_deref(), Some("7"));
    let r = s.run("SELECT :a FROM dual".into(), 1).await.unwrap();
    assert!(r.outcomes[0].error.is_some());
    let r = s.run("UPDATE sc_t SET a = :a".into(), 1).await.unwrap();
    assert!(r.outcomes[0].error.as_ref().unwrap().message.contains("parameters"));
}

#[tokio::test]
async fn stopping() {
    let Some(s) = session("SP").await else { return };
    ok(&s, "CREATE TABLE sp_t (a NUMBER)").await;
    let long = "SELECT COUNT(*) FROM all_objects a, all_objects b, all_objects c";
    let sleep = "BEGIN DBMS_SESSION.SLEEP(12); END;";
    for (sql, limit) in [
        (long, 3.0),
        (&*format!("DECLARE n NUMBER; BEGIN {} ; END;", long.replace("FROM", "INTO n FROM")), 3.0),
        (sleep, 5.0),
    ] {
        assert!(s.run("INSERT INTO sp_t VALUES (1)".into(), 1).await.unwrap().in_transaction);
        let (other, text) = (s.clone(), sql.to_string());
        let start = Instant::now();
        let running = tokio::spawn(async move { other.run(text, 10).await });
        tokio::time::sleep(Duration::from_millis(700)).await;
        s.cancel();
        let r = running.await.unwrap();
        let e = r.map_or_else(|e| e, |r| r.outcomes[0].error.clone().unwrap());
        assert!(e.cancelled, "{sql}: {e}");
        assert!(start.elapsed().as_secs_f32() < limit, "{sql}: {:?}", start.elapsed());
        // It works at once afterwards, and nothing hits what comes next.
        for _ in 0..3 {
            assert_eq!(ok(&s, "SELECT 1 FROM dual").await[0][0], n("1"));
        }
        ok(&s, "ROLLBACK").await;
    }
    // Stopping nothing does no harm.
    s.cancel();
    assert_eq!(ok(&s, "SELECT 1 FROM dual").await[0][0], n("1"));
}

#[tokio::test]
async fn formatted_sql_does_the_same() {
    let Some(s) = session("FO").await else { return };
    ok(&s, "CREATE TABLE fo_e (id NUMBER, boss NUMBER, name VARCHAR2(20), pay NUMBER, hired DATE); CREATE SEQUENCE fo_s_x;")
        .await;
    ok(&s, "INSERT INTO fo_e SELECT LEVEL, NULLIF(TRUNC(LEVEL / 2), 0), 'n' || LEVEL, LEVEL * 10, DATE '2024-01-01' + LEVEL FROM dual CONNECT BY LEVEL < 9; COMMIT").await;
    let all = [
        "select e.name, sysdate - sysdate, rownum, user from fo_e e where rownum < 5",
        "select level, lpad(' ', level) || name, connect_by_isleaf, prior name, sys_connect_by_path(name, '/') from fo_e start with boss is null connect by nocycle prior id = boss order siblings by name",
        "select * from fo_e where hired > date '2024-01-03' and hired < timestamp '2024-01-06 00:00:00' + interval '1' day",
        "select id, pay from fo_e order by pay desc nulls last offset 2 rows fetch next 3 rows only",
        "select boss, listagg(name, ', ') within group (order by id) l, max(pay) keep (dense_rank first order by hired) m from fo_e group by boss having count(*) > 0 order by boss",
        "with a as (select id from fo_e where id < 4), b (x) as (select id from a) select * from b minus select 1 from dual",
        "select * from (select boss, pay from fo_e) pivot (sum(pay) for boss in (1 as a, 2 as b))",
        "select name, row_number() over (partition by boss order by pay) r, q'[it's]' from fo_e where name like 'n%' escape '\\'",
        "select case when e.pay > 30 then 'x' else 'y' end c, (select count(*) from fo_e x where x.boss = e.id) n from fo_e e left join fo_e b on b.id = e.boss",
        "select to_char(systimestamp at time zone 'UTC', 'YYYY') y, extract(year from hired) from fo_e where rowid is not null",
        "select id from fo_e where id = 1 for update nowait",
        "select trim(leading 'n' from name), trim(both ' ' from ' x '), cast(pay as varchar2(10)), cast(hired as timestamp with time zone) from fo_e order by id",
        "select /*+ full(e) */ e.* from fo_e e, fo_e b where e.boss = b.id (+) and e.id in (select column_value from table(sys.odcinumberlist(1, 2, 3))) order by 1",
        "select id, sum(pay) over (order by id rows between unbounded preceding and current row) s, lag(pay, 1) over (order by id) l from fo_e order by id",
        "select boss, id, sum(pay) from fo_e group by grouping sets ((boss), (id)) order by 1, 2",
        "select * from fo_e unpivot (amount for kind in (id as 'i', pay as 'p')) order by name, amount",
        "select n.x from fo_e e cross join lateral (select e.id + 1 x from dual) n order by 1 fetch first 2 rows with ties",
        "select id from fo_e sample (99.9) where 1 = 0",
    ];
    let options = FormatOptions::default();
    for sql in all {
        let before = ok(&s, sql).await;
        let nice = format(sql, KIND, &options).unwrap_or_else(|e| panic!("{sql}\n{e}"));
        assert_eq!(ok(&s, &nice).await, before, "{nice}");
        assert_eq!(ok(&s, &minimize(&nice, KIND).unwrap()).await, before, "{nice}");
    }
    for sql in [
        "merge into fo_e t using (select 1 id, 'm' name from dual) s on (t.id = s.id) when matched then update set t.name = s.name when not matched then insert (id, name) values (s.id, s.name)",
        "update fo_e set (name, pay) = (select 'q', 5 from dual) where id = 2",
        "insert all into fo_e (id) values (100) into fo_e (id) values (101) select 1 from dual",
        "delete from fo_e where id between 100 and 101",
    ] {
        let nice = format(sql, KIND, &options).unwrap_or_else(|e| panic!("{sql}\n{e}"));
        ok(&s, &nice).await;
    }
    let insert = "insert into fo_e (id, name) values (fo_s_x.nextval, 'z')";
    ok(&s, &format(insert, KIND, &options).unwrap()).await;
    ok(&s, "ROLLBACK; DROP SEQUENCE fo_s_x").await;
}

#[tokio::test]
async fn exports_can_be_read_back() {
    let Some(s) = session("EX").await else { return };
    ok(&s, &TYPES.replace("ty_all", "ex_all")).await;
    ok(&s, "UPDATE ex_all SET cl = TO_CLOB(RPAD('it''s ü', 3000, 'x')) || RPAD('y', 3000, 'z') WHERE id = 1; UPDATE ex_all SET x = NULL, bl = NULL; COMMIT").await;
    let q = query(&s, "EX_ALL").await;
    let path = std::env::temp_dir().join(format!("dbm-oracle-{}.sql", std::process::id()));
    let sink = Format::Sql.sink(std::fs::File::create(&path).unwrap(), KIND, &full("EX_ALL"), false);
    assert_eq!(s.export(q.rows(KIND), sink).await.unwrap(), 2);
    let sql = std::fs::read_to_string(&path).unwrap();
    std::fs::remove_file(&path).unwrap();
    let before = rows(&s, &q).await;
    ok(&s, "DELETE FROM ex_all; COMMIT").await;
    // Also in a session that writes dates in another way.
    let other = connect(&server().unwrap()).await.unwrap();
    ok(&other, "ALTER SESSION SET NLS_DATE_FORMAT = 'DD-MON-RR'").await;
    ok(&other, &format!("{sql}COMMIT;")).await;
    assert_eq!(rows(&s, &q).await, before);
}

#[tokio::test]
async fn signing_in() {
    let Some(c) = server() else { return };
    let e = connect(&Connection { password: "wrong".into(), ..c.clone() }).await.err().unwrap();
    assert!(e.login, "{e}");
    let e = connect(&Connection { database: "nope".into(), ..c.clone() }).await.err().unwrap();
    assert!(!e.login && e.message.contains("no service or SID named nope"), "{e}");
    let e = connect(&Connection { server: "127.0.0.1:1".into(), ..c.clone() }).await.err().unwrap();
    assert!(e.message.contains("does not answer"), "{e}");
    let e = connect(&Connection { password: String::new(), ..c }).await.err().unwrap();
    assert!(e.login);
}

#[tokio::test]
async fn importing() {
    let Some(s) = session("IM").await else { return };
    ok(&s, &TYPES.replace("ty_all", "im_all")).await;
    ok(&s, "UPDATE im_all SET cl = TO_CLOB(RPAD('it''s ü', 3000, 'x')) || RPAD('y', 3000, 'z') WHERE id = 1; COMMIT")
        .await;
    import::round_trips(&s, &full("IM_ALL"), "DELETE FROM im_all; COMMIT", &[]).await;
    ok(&s, "CREATE TABLE im_many (id NUMBER(9) PRIMARY KEY, name VARCHAR2(50) NOT NULL, amount NUMBER(10,2), day DATE, note CLOB)").await;
    import::many(&s, &full("IM_MANY")).await;
}

#[tokio::test]
async fn changing_columns() {
    let Some(s) = session("AL").await else { return };
    ok(&s, "CREATE TABLE al_t (id NUMBER(9) GENERATED BY DEFAULT AS IDENTITY, k NUMBER PRIMARY KEY, v VARCHAR2(10 CHAR) DEFAULT 'it''s',
        o NUMBER DEFAULT ON NULL 3, n NUMBER(9,2) CONSTRAINT al_u UNIQUE, d DATE DEFAULT SYSDATE NOT NULL, c CLOB, \"Low\" CHAR(3),
        g NUMBER AS (k * 2));
        CREATE UNIQUE INDEX al_i ON al_t (d); INSERT INTO al_t (k, n) VALUES (1, 5); COMMIT").await;
    let table = full("AL_T");
    ok(&s, "DELETE FROM al_t; COMMIT").await;
    // Without NULL, the default counts for it too: that is a change of its own.
    alter::nothing_is_lost(&s, &table, &["O"]).await;
    let t = alter::alter(&s, &table, "O", |c| c.default = "4".into()).await;
    assert!(t.columns[3].kept.on_null && t.columns[3].not_null, "{:?}", t.columns[3]);
    let t = alter::alter(&s, &table, "O", |c| c.type_name = "NUMBER(5)".into()).await;
    assert!(t.columns[3].kept.on_null && t.columns[3].type_name == "NUMBER(5)");
    let t = alter::alter(&s, &table, "O", |c| c.default = "".into()).await;
    assert!(!t.columns[3].kept.on_null && t.columns[3].not_null && t.columns[3].default.is_none());
    ok(&s, "ALTER TABLE al_t MODIFY (o DEFAULT ON NULL 1)").await;
    let t = alter::alter(&s, &table, "O", |c| c.not_null = false).await;
    assert!(!t.columns[3].not_null && t.columns[3].default.as_deref() == Some("1"));

    let t = alter::alter(&s, &table, "ID", |c| c.type_name = "NUMBER(12)".into()).await;
    assert!(t.columns[0].auto && t.columns[0].type_name == "NUMBER(12)");
    let t = alter::alter(&s, &table, "V", |c| {
        (c.name, c.type_name, c.default) = ("words".into(), "VARCHAR2(50 CHAR)".into(), "x".into());
        (c.not_null, c.unique) = (true, true);
    })
    .await;
    let c = &t.columns[2];
    assert_eq!(
        (c.name.as_str(), c.type_name.as_str(), c.default.as_deref()),
        ("WORDS", "VARCHAR2(50 CHAR)", Some("'x'"))
    );
    assert!(c.not_null && ddl::as_new(KIND, &t, c).unique);
    for name in ["WORDS", "N", "D"] {
        let t = alter::alter(&s, &table, name, |c| (c.unique, c.default) = (false, "".into())).await;
        let c = t.columns.iter().find(|c| c.name == name).unwrap();
        assert!(c.default.is_none() && !ddl::as_new(KIND, &t, c).unique, "{name}");
    }
    // What fails changes nothing.
    ok(&s, "INSERT INTO al_t (k, words, d) VALUES (1, 'a', SYSDATE); COMMIT").await;
    let before = s.table(&table).await.unwrap();
    let fails =
        alter::try_alter(&s, &table, "WORDS", |c| (c.default, c.type_name) = ("1".into(), "NUMBER".into())).await;
    assert!(fails.is_err());
    assert_eq!(s.table(&table).await.unwrap(), before);
}

#[tokio::test]
async fn foreign_keys() {
    let Some(s) = session("FK").await else { return };
    ok(&s, "CREATE TABLE fk_p (x NUMBER, y NUMBER, PRIMARY KEY (x, y)); INSERT INTO fk_p VALUES (1, 1);
        CREATE TABLE \"FK_C c\" (id NUMBER PRIMARY KEY, a NUMBER, b NUMBER); INSERT INTO \"FK_C c\" (id) VALUES (7); COMMIT").await;
    alter::foreign_keys(&s, &full("FK_C c"), &full("FK_P"), ["A", "B", "X", "Y"]).await;
}

#[tokio::test]
async fn primary_keys_and_checks() {
    let Some(s) = session("PK").await else { return };
    ok(&s, "CREATE TABLE \"PK_T t\" (a NUMBER, b NUMBER, c NUMBER NOT NULL, n NUMBER CHECK (n < 100) NOT NULL, CONSTRAINT \"PK it's\" PRIMARY KEY (a));
        INSERT INTO \"PK_T t\" VALUES (1, 1, 1, 4); INSERT INTO \"PK_T t\" VALUES (2, 2, 2, 4); COMMIT").await;
    alter::primary_keys(&s, &full("PK_T t"), ["A", "B", "C", "N"]).await;
    alter::checks(&s, &full("PK_T t"), "N").await;
}
