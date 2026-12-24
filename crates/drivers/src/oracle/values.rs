//! Oracle's values, as DB Manager shows and sends them.

use dbm_core::Value;
use dbm_core::value::{BIG, hex};
use oracledb::{
    Error, FromDbValue, JsonValue, OracleIntervalDS, OracleIntervalYM, OracleNumber, OracleTimestamp, Row, ToDbValue,
    Vector, VectorData,
};
use serde_json::Value as Json;

fn text(s: String, whole: bool) -> Value {
    if s.len() > BIG && !whole { Value::shortened(true, s.as_bytes()) } else { Value::Text(s) }
}

/// `2024-02-29 13:00:00.123`, with so many decimals.
fn time(t: &OracleTimestamp, decimals: usize) -> String {
    let mut out =
        format!("{:04}-{:02}-{:02} {:02}:{:02}:{:02}", t.year(), t.month(), t.day(), t.hour(), t.minute(), t.second());
    if decimals > 0 {
        out.push('.');
        out.push_str(&format!("{:09}", t.nanoseconds())[..decimals.min(9)]);
    }
    out
}

/// `+03 04:05:06.700000`, as TO_CHAR writes it.
fn interval(i: &OracleIntervalDS) -> String {
    let parts = [i.days(), i.hours().into(), i.minutes().into(), i.seconds().into(), i.nanoseconds()];
    let sign = if parts.iter().any(|p| *p < 0) { '-' } else { '+' };
    let [d, h, m, s, n] = parts.map(i32::unsigned_abs);
    format!("{sign}{d:02} {h:02}:{m:02}:{s:02}.{:06}", n / 1000)
}

fn months(i: &OracleIntervalYM) -> String {
    let sign = if i.years() < 0 || i.months() < 0 { '-' } else { '+' };
    format!("{sign}{:02}-{:02}", i.years().unsigned_abs(), i.months().unsigned_abs())
}

fn number(n: &OracleNumber) -> Json {
    let s = n.to_string();
    // Kept as it is when a double has not all digits.
    s.parse::<i64>().map(Json::from).ok().or_else(|| s.parse::<f64>().map(Json::from).ok()).unwrap_or(Json::String(s))
}

fn json(v: &JsonValue) -> Json {
    match v {
        JsonValue::Null => Json::Null,
        JsonValue::Boolean(b) => (*b).into(),
        JsonValue::BinaryDouble(d) => (*d).into(),
        JsonValue::BinaryFloat(f) => (*f).into(),
        JsonValue::Number(n) => number(n),
        JsonValue::String(s) => s.as_str().into(),
        JsonValue::Raw(b) | JsonValue::JsonId(b) => hex(b).into(),
        JsonValue::Timestamp(t) => time(t, 6).into(),
        JsonValue::IntervalDS(i) => interval(i).into(),
        JsonValue::IntervalYM(i) => months(i).into(),
        JsonValue::JsonArray(a) => a.iter().map(json).collect(),
        JsonValue::JsonObject(o) => {
            // They come in no order.
            let mut all: Vec<_> = o.iter().collect();
            all.sort_by_key(|p| p.0);
            Json::Object(all.into_iter().map(|(k, v)| (k.clone(), json(v))).collect())
        }
        JsonValue::Vector(v) => vector(v).into(),
    }
}

fn vector(v: &Vector) -> String {
    fn list<T: ToString>(v: &[T]) -> String {
        format!("[{}]", v.iter().map(T::to_string).collect::<Vec<_>>().join(","))
    }
    let data = |d: &VectorData| match d {
        VectorData::Float32(v) => list(v),
        VectorData::Float64(v) => list(v),
        VectorData::Int8(v) => list(v),
        VectorData::Binary(v) => list(v),
    };
    match v {
        Vector::Dense(d) => data(d),
        Vector::Sparse(s) => format!("[{},{},{}]", s.num_dimensions(), list(s.indices()), data(s.values())),
    }
}

/// A value of a row; long ones shortened unless `whole`.
pub fn value(row: &Row, i: usize, whole: bool) -> Result<Value, Error> {
    fn get<'a, T: FromDbValue<'a>>(row: &'a Row, i: usize, f: impl FnOnce(T) -> Value) -> Result<Value, Error>
    where
        Option<T>: FromDbValue<'a>,
    {
        Ok(row.get::<Option<T>>(i)?.map_or(Value::Null, f))
    }
    let column = &row.columns()[i];
    let decimals = usize::try_from(column.scale()).unwrap_or_default();
    match column.db_type().name() {
        "DB_TYPE_NUMBER" | "DB_TYPE_BINARY_INTEGER" => get(row, i, |n: OracleNumber| Value::Decimal(n.to_string())),
        // The shortest digits that mean this number, not those of the double.
        "DB_TYPE_BINARY_FLOAT" => get(row, i, |f: f32| Value::Real(f.to_string().parse().unwrap_or(f.into()))),
        "DB_TYPE_BINARY_DOUBLE" => get(row, i, Value::Real),
        "DB_TYPE_BOOLEAN" => get(row, i, |b: bool| Value::text(if b { "TRUE" } else { "FALSE" })),
        "DB_TYPE_DATE" => get(row, i, |t: OracleTimestamp| Value::Text(time(&t, 0))),
        "DB_TYPE_TIMESTAMP" => get(row, i, |t: OracleTimestamp| Value::Text(time(&t, decimals))),
        // They come in UTC.
        "DB_TYPE_TIMESTAMP_TZ" | "DB_TYPE_TIMESTAMP_LTZ" => {
            get(row, i, |t: OracleTimestamp| Value::Text(time(&t, decimals) + " +00:00"))
        }
        "DB_TYPE_INTERVAL_DS" => get(row, i, |v: OracleIntervalDS| Value::Text(interval(&v))),
        "DB_TYPE_INTERVAL_YM" => get(row, i, |v: OracleIntervalYM| Value::Text(months(&v))),
        "DB_TYPE_JSON" => get(row, i, |v: JsonValue| text(json(&v).to_string(), whole)),
        "DB_TYPE_VECTOR" => get(row, i, |v: Vector| text(vector(&v), whole)),
        "DB_TYPE_RAW" | "DB_TYPE_LONG_RAW" | "DB_TYPE_BLOB" => {
            get(row, i, |b: Vec<u8>| if b.len() > BIG && !whole { Value::shortened(false, &b) } else { Value::Blob(b) })
        }
        name if column.db_type().is_string_type() || matches!(name, "DB_TYPE_CLOB" | "DB_TYPE_NCLOB") => {
            get(row, i, |s: String| text(s, whole))
        }
        name => match row.get::<Option<String>>(i) {
            Ok(v) => Ok(v.map_or(Value::Null, |s| text(s, whole))),
            Err(_) => Ok(Value::Text(format!("({})", name.trim_start_matches("DB_TYPE_").replace('_', " ")))),
        },
    }
}

/// A value to send. Numbers and dates go as text, which keeps all digits;
/// the session says how they are written.
pub fn parameter(v: &Value) -> Box<dyn ToDbValue> {
    match v {
        Value::Null | Value::Big { .. } => Box::new(None::<String>),
        Value::Int(i) => Box::new(*i),
        Value::Real(r) => Box::new(*r),
        Value::Decimal(s) | Value::Text(s) => Box::new(s.clone()),
        Value::Blob(b) => Box::new(b.clone()),
    }
}

/// The values of many rows by column, as every row has to send the same
/// type; None when they cannot go together.
pub fn columns(rows: &[Vec<Value>], count: usize) -> Option<Vec<Vec<Box<dyn ToDbValue>>>> {
    fn all<T: ToDbValue + Default + 'static>(
        rows: &[Vec<Value>],
        c: usize,
        f: impl Fn(&Value) -> Option<T>,
    ) -> Vec<Box<dyn ToDbValue>> {
        rows.iter().map(|r| Box::new(f(&r[c])) as Box<dyn ToDbValue>).collect()
    }
    let one = |c: usize| {
        // NULL alone goes as text, which fits every column.
        let any = rows.iter().any(|r| !r[c].is_null());
        let is = |f: fn(&Value) -> bool| any && rows.iter().all(|r| r[c].is_null() || f(&r[c]));
        Some(if is(|v| matches!(v, Value::Int(_))) {
            all(rows, c, |v| if let Value::Int(i) = v { Some(*i) } else { None })
        } else if is(|v| matches!(v, Value::Real(_))) {
            all(rows, c, |v| if let Value::Real(r) = v { Some(*r) } else { None })
        } else if is(|v| matches!(v, Value::Blob(b) if b.len() <= 2000)) {
            all(rows, c, |v| if let Value::Blob(b) = v { Some(b.clone()) } else { None })
        // Longer text goes to the server in another way.
        } else if rows.iter().all(|r| !r[c].is_blob() && r[c].to_text().len() <= 4000) {
            all(rows, c, |v| if v.is_null() { None } else { Some(v.to_text().into_owned()) })
        } else {
            return None;
        })
    };
    (0..count).map(one).collect()
}
