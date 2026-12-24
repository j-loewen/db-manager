//! What importing has to do for every type of database.

use dbm_core::edits::Row;
use dbm_core::export::Format;
use dbm_core::import::{Import, ImportFile, Source};
use dbm_core::query::TableQuery;
use dbm_core::{DbKind, Value};
use dbm_drivers::{InsertError, Session, Skipped, insert_or_skip};
use std::fmt::Write;
use std::sync::atomic::Ordering;
use std::sync::{Arc, Mutex};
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

    // What cannot be added is left out, the rest is not.
    let skipping = async |csv: &str| -> (u64, Skipped) {
        let skipped = Mutex::default();
        let import = Import { skip: true, ..import(csv) };
        let n = insert_or_skip(s, import.rows(), &skipped).await.unwrap();
        (n, skipped.into_inner().unwrap())
    };
    let before = s.count(&q).await.unwrap();
    let mut csv = head.to_string();
    for i in 1..=3000 {
        let _ = match i {
            50 => writeln!(csv, ";{};x;;;;too many", 100_000 + i),
            60 => writeln!(csv, ";{};;;", 100_000 + i),
            100 => writeln!(csv, ";{};{};;", 100_000 + i, "long".repeat(100)),
            2345 => writeln!(csv, ";7;x;;"),
            2346 => writeln!(csv, ";8;x;;"),
            _ => writeln!(csv, ";{};x;;", 100_000 + i),
        };
    }
    let (n, skipped) = skipping(&csv).await;
    assert_eq!((n, skipped.count), (2995, 5), "{skipped:?}");
    assert_eq!(skipped.first.iter().map(|f| f.0).collect::<Vec<_>>(), [50, 60, 100, 2345, 2346]);
    assert_eq!(s.count(&q).await.unwrap(), before + 2995);
    // The same file again: nearly every row fails.
    let start = Instant::now();
    let (n, skipped) = skipping(&csv.lines().take(1001).map(|l| format!("{l}\n")).collect::<String>()).await;
    println!("{:?}: 1000 rows skipped in {:?}", s.kind(), start.elapsed());
    assert_eq!((n, skipped.count), (0, 1000));

    // Stopped while skipping: what was added stays and is counted.
    let mut csv = head.to_string();
    for i in 1..=100_000 {
        let _ = writeln!(csv, ";{};x;;", if i % 5000 == 0 { 7 } else { 2_000_000 + i });
    }
    let before = s.count(&q).await.unwrap();
    let rows = Import { skip: true, ..import(&csv) }.rows();
    let (stop, done, other) = (rows.stop.clone(), rows.done.clone(), s.clone());
    let counter = done.clone();
    let stopper = tokio::spawn(async move {
        while done.load(Ordering::Relaxed) == 0 {
            tokio::time::sleep(Duration::from_millis(1)).await;
        }
        stop.store(true, Ordering::Relaxed);
        other.cancel();
    });
    let e = insert_or_skip(s, rows, &Mutex::default()).await.unwrap_err();
    stopper.await.unwrap();
    assert!(e.cancelled, "{e:?}");
    let (now, counted) = (s.count(&q).await.unwrap(), counter.load(Ordering::Relaxed));
    assert!(counted > 0 && now >= before + counted && now < before + 100_000, "{before} {now} {counted}");

    // Rows before the one they belong to.
    let tree = if s.kind() == DbKind::Oracle { format!("{name}_T") } else { format!("{name}_t") };
    run(
        s,
        &format!(
            "CREATE TABLE {tree} (id INTEGER PRIMARY KEY, parent INTEGER, FOREIGN KEY (parent) REFERENCES {tree} (id))"
        ),
    )
    .await;
    let t = table(s, &tree).await;
    let file = ImportFile::read("id,parent\n4,3\n3,2\n2,1\n1,\n5,9\n".into(), "csv").unwrap();
    let import = Import { skip: true, ..Import::new(s.kind(), t.table.clone(), file) };
    let skipped = Mutex::default();
    assert_eq!(insert_or_skip(s, import.rows(), &skipped).await.unwrap(), 4);
    let skipped = skipped.into_inner().unwrap();
    assert_eq!((skipped.count, skipped.first[0].0, s.count(&t).await.unwrap()), (1, 5, 4));
}
