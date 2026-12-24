//! Adding the rows that can be added, and leaving out the others.

use crate::{BATCH, InsertError, InsertResult, Session};
use dbm_core::Value;
use dbm_core::import::{NewRows, size_of};
use std::collections::VecDeque;
use std::sync::atomic::Ordering;
use std::sync::{Arc, Mutex};

/// The rows that were left out.
#[derive(Debug, Default)]
pub struct Skipped {
    pub count: u64,
    /// The first of them: the number in the file, from 1, and why.
    pub first: Vec<(u64, String)>,
}

impl Skipped {
    /// So many are kept with their reason.
    pub const MAX: usize = 10_000;

    fn add(&mut self, number: u64, why: String) {
        self.count += 1;
        if self.first.len() < Skipped::MAX {
            self.first.push((number, why));
        }
    }
}

/// The most rows of one transaction.
const MOST: usize = 1000;

struct Waiting {
    number: u64,
    values: Vec<Value>,
}

/// So many are tried one by one after a failure, and the most.
const FEW: usize = 20;
const MANY: usize = 200;

/// Adds the rows in many small transactions, so that a row that fails takes
/// no others with it. What was added stays, also when it is stopped; `done`
/// of the rows says how many that are.
pub async fn insert_or_skip(s: &Arc<dyn Session>, mut rows: NewRows, skipped: &Mutex<Skipped>) -> InsertResult {
    let skip = |number, why| skipped.lock().unwrap_or_else(|e| e.into_inner()).add(number, why);
    let ends = |e: &InsertError| e.fatal || e.cancelled;
    let table = rows.table.clone();
    // A row may belong to one that comes later in the file.
    let own = |t: &str| t.eq_ignore_ascii_case(&table.full_name()) || t.eq_ignore_ascii_case(&table.name);
    let again = table.foreign_keys.iter().any(|k| own(&k.table));
    let mut later: Vec<(Waiting, String)> = Vec::new();
    let mut queue: VecDeque<Waiting> = VecDeque::new();
    let (mut number, mut ended) = (0, false);
    // How many of the next rows go one by one; where one fails, the next
    // ones often do too.
    let mut single = 0;
    loop {
        if rows.stop.load(Ordering::Relaxed) {
            return Err(InsertError::reading(&rows, "Cancelled.".into()));
        }
        let mut bytes: usize = queue.iter().map(|w| size_of(&w.values)).sum();
        while !ended && queue.len() < MOST && bytes < BATCH {
            number += 1;
            match rows.rows.next() {
                Some(Ok(values)) => {
                    bytes += size_of(&values);
                    queue.push_back(Waiting { number, values });
                }
                Some(Err(e)) if e.last => return Err(InsertError { message: e.to_string(), ..Default::default() }),
                Some(Err(e)) => skip(number, e.message),
                None => ended = true,
            }
        }
        if queue.is_empty() {
            break;
        }
        if single > 0 {
            let count = single.min(queue.len());
            match s.insert_each(part(&rows, queue.iter().take(count), true)).await {
                Ok(results) => {
                    let failed = results.iter().flatten().count();
                    rows.wrote(results.len() - failed);
                    for (row, why) in queue.drain(..results.len()).zip(results) {
                        match why {
                            Some(why) if again => later.push((row, why)),
                            Some(why) => skip(row.number, why),
                            None => {}
                        }
                    }
                    single = if failed * 2 >= count { (count * 2).min(MANY) } else { 0 };
                }
                Err(e) if ends(&e) => return Err(e),
                Err(e) if count == 1 => {
                    if let Some(row) = queue.pop_front() {
                        skip(row.number, e.message);
                    }
                    single = FEW;
                }
                // Only the end of the transaction showed that one is wrong.
                Err(_) => single = count / 2,
            }
            continue;
        }
        let count = queue.len();
        let Err(e) = add(s, &rows, queue.iter()).await else {
            queue.clear();
            continue;
        };
        if ends(&e) {
            return Err(e);
        }
        let (from, to) = e.rows.map_or((0, count), |(from, to)| (from as usize - 1, to as usize));
        if e.kept {
            rows.wrote(from);
        } else if from > 0
            && let Err(e) = add(s, &rows, queue.iter().take(from)).await
        {
            if ends(&e) || e.kept {
                return Err(e);
            }
            single = count.min(MANY);
            continue;
        }
        queue.drain(..from);
        single = (to - from).clamp(FEW, MANY);
    }
    // As long as it helps: the rows that these belong to may be there now.
    loop {
        let before = later.len();
        let mut left = Vec::new();
        while !later.is_empty() {
            let some: Vec<_> = later.drain(..later.len().min(MANY)).collect();
            let mut results = s.insert_each(part(&rows, some.iter().map(|(w, _)| w), true)).await?;
            rows.wrote(results.iter().filter(|r| r.is_none()).count());
            // Stopped in between.
            results.resize(some.len(), Some("Cancelled.".into()));
            left.extend(some.into_iter().zip(results).filter_map(|((w, _), why)| Some((w, why?))));
            if rows.stop.load(Ordering::Relaxed) {
                return Err(InsertError::reading(&rows, "Cancelled.".into()));
            }
        }
        later = left;
        if later.is_empty() || later.len() == before {
            break;
        }
    }
    for (row, why) in later {
        skip(row.number, why);
    }
    // Without rows it only sets where the server's own numbers go on.
    s.insert(part(&rows, std::iter::empty(), false)).await?;
    Ok(rows.done.load(Ordering::Relaxed))
}

fn part<'a>(all: &NewRows, rows: impl Iterator<Item = &'a Waiting>, more: bool) -> NewRows {
    let rows: Vec<_> = rows.map(|w| Ok(w.values.clone())).collect();
    NewRows {
        table: all.table.clone(),
        columns: all.columns.clone(),
        rows: Box::new(rows.into_iter()),
        stop: all.stop.clone(),
        done: Arc::default(),
        more,
    }
}

async fn add<'a>(
    s: &Arc<dyn Session>,
    all: &NewRows,
    rows: impl Iterator<Item = &'a Waiting>,
) -> std::result::Result<(), InsertError> {
    let n = s.insert(part(all, rows, true)).await?;
    all.wrote(n as usize);
    Ok(())
}
