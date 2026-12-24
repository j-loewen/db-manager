//! What importing has to do for every type of database.

use dbm_core::edits::Row;
use dbm_core::export::Format;
use dbm_core::import::{Import, ImportFile, Source};
use dbm_core::query::TableQuery;
use dbm_core::{DbKind, Value};
use dbm_drivers::{InsertError, Session};
use std::fmt::Write;
use std::sync::Arc;
use std::sync::atomic::Ordering;
use std::time::{Duration, Instant};

async fn all(s: &Arc<dyn Session>, q: &TableQuery) -> Vec<Row> {
    s.page(q, 0, 500).await.unwrap()
}

async fn table(s: &Arc<dyn Session>, name: &str) -> TableQuery {
    TableQuery::all(Arc::new(s.table(name).await.unwrap()))
}

async fn run(s: &Arc<dyn Session>, sql: &str) {
    for o in s.run(sql.into(), 1).await.unwrap().outcomes {
        assert_eq!(o.error, None, "{sql}");
    }
}

/// Exports a table in every format, clears it and imports it again. `but`
/// are columns that the database fills by itself.
pub async fn round_trips(s: &Arc<dyn Session>, name: &str, clear: &str, but: &[&str]) {
    let q = table(s, name).await;
    // NaN is not equal to itself.
    let shown = |rows: Vec<Row>| {
        let keep = |i: &usize| !but.contains(&&*q.table.columns[*i].name);
        let row = |r: &Row| (0..r.values.len()).filter(keep).map(|i| format!("{:?}", r.values[i])).collect::<Vec<_>>();
        rows.iter().map(row).collect::<Vec<_>>()
    };
    let before = shown(all(s, &q).await);
    for format in [Format::Csv, Format::Json, Format::Sql] {
        let file = std::env::temp_dir().join(format!("dbm-{name}-{}.{}", std::process::id(), format.extension()));
        let sink = format.sink(std::fs::File::create(&file).unwrap(), s.kind(), name, true);
        assert_eq!(s.export(q.rows(s.kind()), sink).await.unwrap(), before.len() as u64);
        let read = ImportFile::open(&file).unwrap();
        std::fs::remove_file(&file).unwrap();
        run(s, clear).await;
        let import = Import::new(s.kind(), q.table.clone(), read);
        for m in &import.maps {
            assert!(matches!(m.source, Source::File(_)), "{format:?} {}", q.table.columns[m.column].name);
        }
        let n = s.insert(import.rows()).await.unwrap_or_else(|e| panic!("{format:?}: {e:?}"));
        assert_eq!(n, before.len() as u64);
        let after = shown(all(s, &q).await);
        for (a, b) in after.iter().flatten().zip(before.iter().flatten()) {
            assert_eq!(a, b, "{format:?}");
        }
        assert_eq!(after.len(), before.len());
    }
}

/// `name` has the columns id (key), name (needed, short), amount (decimals),
/// day (date and time) and note (long text).
pub async fn many(s: &Arc<dyn Session>, name: &str) {
    let q = table(s, name).await;
    let import = |csv: &str| Import::new(s.kind(), q.table.clone(), ImportFile::read(csv.into(), "csv").unwrap());
    let fails = async |csv: &str| -> InsertError { s.insert(import(csv).rows()).await.unwrap_err() };
    let head = "Day;ID;Name;Amount;Note\n";

    // German dates and numbers, NULL, and text that would break SQL.
    let mut csv = head.to_string();
    for i in 1..=30_000 {
        let _ = match i % 3 {
            0 => writeln!(csv, ";{i};it's ü {i};;"),
            1 => writeln!(csv, "31.01.2024 10:30:00;{i};\"a;\"\"b\\\";1.234,50;'$1 :1 ? @P1\\"),
            _ => writeln!(csv, "2024-02-29 00:00:00;{i};x;-0,25;{}", "long ".repeat(i % 50)),
        };
    }
    let start = Instant::now();
    let rows = import(&csv).rows();
    let done = rows.done.clone();
    assert_eq!(s.insert(rows).await.unwrap(), 30_000);
    println!("{:?}: 30000 rows in {:?}", s.kind(), start.elapsed());
    assert_eq!((done.load(Ordering::Relaxed), s.count(&q).await.unwrap()), (30_000, 30_000));
    let shown = |r: &Row| r.values.iter().map(|v| v.to_text().into_owned()).collect::<Vec<_>>();
    let first = all(s, &q).await;
    assert_eq!(
        shown(&first[0])[..3],
        ["1", "a;\"b\\", if matches!(s.kind(), DbKind::Sqlite | DbKind::Oracle) { "1234.5" } else { "1234.50" }]
    );
    // SQLite has no type for dates and keeps the text.
    let day = if s.kind() == DbKind::Sqlite { "31.01.2024 10:30:00" } else { "2024-01-31 10:30:00" };
    assert!(shown(&first[0])[3].starts_with(day), "{:?}", first[0]);
    assert_eq!(shown(&first[0])[4], "'$1 :1 ? @P1\\");
    assert_eq!(
        (&*shown(&first[2])[1], &first[2].values[2], &first[2].values[4]),
        ("it's ü 3", &Value::Null, &Value::Null)
    );

    // The row that fails is named, and nothing stays.
    let mut csv = head.to_string();
    for i in 1..=3000 {
        let _ = writeln!(csv, ";{};x;;", if i == 2345 { 7 } else { 100_000 + i });
    }
    let e = fails(&csv).await;
    assert_eq!(e.rows, Some((2345, 2345)), "{e:?}");
    let e = fails(&format!("{head};200001;x;;\n;200002;x;abc;\n")).await;
    assert_eq!(e.rows, Some((2, 2)), "{e:?}");
    let e = fails(&format!("{head};200001;x;;\n;200002;{};;\n;200003;x;;\n", "long".repeat(100))).await;
    assert_eq!(e.rows, Some((2, 2)), "{e:?}");
    assert_eq!(s.count(&q).await.unwrap(), 30_000);

    // Stopped in the middle.
    let mut csv = head.to_string();
    for i in 1..=200_000 {
        let _ = writeln!(csv, ";{};x;;", 1_000_000 + i);
    }
    let rows = import(&csv).rows();
    let (stop, done) = (rows.stop.clone(), rows.done.clone());
    let other = s.clone();
    let stopper = tokio::spawn(async move {
        while done.load(Ordering::Relaxed) == 0 {
            tokio::time::sleep(Duration::from_millis(2)).await;
        }
        stop.store(true, Ordering::Relaxed);
        other.cancel();
    });
    let e = s.insert(rows).await.unwrap_err();
    stopper.await.unwrap();
    assert!(e.cancelled, "{e:?}");
    assert_eq!(s.count(&q).await.unwrap(), 30_000);
    // The session works on.
    assert_eq!(s.insert(import(&format!("{head};40000;x;;\n")).rows()).await.unwrap(), 1);
}
