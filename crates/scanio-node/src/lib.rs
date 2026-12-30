//! The Node.js addon. `node/index.js` is the public interface; it parses the
//! JSON returned here.

use std::collections::HashMap;
use std::sync::{Arc, LazyLock, Mutex, MutexGuard, PoisonError};

use napi::bindgen_prelude::{FromNapiValue, Unknown};
use napi::ValueType;
use napi_derive::napi;
use scanio_core as core;
use scanio_core::memory::{self, push, reserve_json};
use scanio_core::{
    describe_error, last_column, parallel, parse_where, path_from_bytes, write_float, write_integer, write_json_string,
    write_json_strings, Aggregate, BatchOptions, ColumnNames, Error, Json, OwnedRow, Predicate, Query, QueryOptions, Validator,
};

type Result<T> = napi::Result<T>;

/// The message is all JavaScript sees; `index.js` wraps it in a `ScanError`.
fn fail(message: &str) -> napi::Error {
    napi::Error::from_reason(message)
}

fn scan_error(e: impl Into<Failed>) -> napi::Error {
    fail(&e.into().0)
}

/// The message of a failed scan.
struct Failed(String);

impl From<Error> for Failed {
    fn from(e: Error) -> Failed {
        Failed(e.name().to_owned())
    }
}

/// Names the columns if the scan failed because no record has one of them.
fn named(extra: &[Vec<u8>]) -> impl Fn(Error) -> Failed + '_ {
    |e| Failed(describe_error(e, extra))
}

// ---- Arguments ----
//
// `null` and `undefined` mean "not given". A value of another type counts as
// an empty string, 0 or the default.

fn given(v: Unknown) -> Result<Option<(ValueType, Unknown)>> {
    Ok(match v.get_type()? {
        ValueType::Null | ValueType::Undefined => None,
        t => Some((t, v)),
    })
}

fn optional_text(v: Unknown) -> Result<Option<String>> {
    match given(v)? {
        None => Ok(None),
        Some((ValueType::String, v)) => String::from_unknown(v).map(Some),
        Some(_) => Ok(Some(String::new())),
    }
}

fn text(v: Unknown, missing: &str) -> Result<String> {
    optional_text(v)?.ok_or_else(|| fail(missing))
}

fn int(v: Unknown, default: i64) -> Result<i64> {
    match given(v)? {
        None => Ok(default),
        Some((ValueType::Number, v)) => i64::from_unknown(v),
        Some(_) => Ok(0),
    }
}

fn flag(v: Unknown, default: bool) -> Result<bool> {
    match given(v)? {
        Some((ValueType::Boolean, v)) => bool::from_unknown(v),
        _ => Ok(default),
    }
}

// ---- Shared by the queries ----

fn column_names(path: &str) -> core::Result<ColumnNames> {
    ColumnNames::open(path_from_bytes(path.as_bytes())?)
}

fn open(path: &str, options: QueryOptions) -> core::Result<Query> {
    Query::open(path_from_bytes(path.as_bytes())?, options)
}

fn predicates(names: &mut ColumnNames, text: Option<&str>) -> core::Result<Vec<Predicate>> {
    text.map_or(Ok(Vec::new()), |t| parse_where(names, t.as_bytes()))
}

/// Column numbers from a JSON array of names.
fn projection(names: &mut ColumnNames, wanted: Option<&str>) -> core::Result<Option<Vec<usize>>> {
    let Some(wanted) = wanted.filter(|n| !n.is_empty()) else { return Ok(None) };
    let json = Json::parse(wanted.as_bytes())?;
    let wanted = json.as_array()?.iter().map(Json::as_str).collect::<core::Result<Vec<_>>>()?;
    wanted.iter().map(|n| names.resolve(n.as_bytes())).collect::<core::Result<_>>().map(Some)
}

/// Opens a query for `scan` and `scanArray`.
fn open_projected(path: &str, condition: Option<&str>, columns: Option<&str>, limit: i64, negate: bool) -> core::Result<Query> {
    let mut names = column_names(path)?;
    let predicates = predicates(&mut names, condition)?;
    let columns = projection(&mut names, columns)?;
    let limit = usize::try_from(limit).ok(); // negative: no limit
    open(path, QueryOptions { predicates, columns, limit, negate, extra_columns: names.extra(), ..Default::default() })
}

fn write_names(out: &mut Vec<u8>, q: &Query) {
    write_json_strings(out, q.names());
}

fn json(result: std::result::Result<Vec<u8>, Failed>) -> Result<String> {
    let bytes = result.map_err(scan_error)?;
    String::from_utf8(bytes).map_err(|_| fail("InvalidUtf8"))
}

/// `"count":1,"sum":2,"min":null,"max":null,"avg":null`
fn write_aggregate(out: &mut Vec<u8>, a: &Aggregate) {
    out.extend(b"\"count\":");
    write_integer(out, a.count as u64);
    for (label, value) in [("sum", Some(a.sum)), ("min", a.min), ("max", a.max), ("avg", a.avg())] {
        out.extend(format!(",\"{label}\":").bytes());
        match value {
            Some(v) if v.is_finite() => write_float(out, v),
            // A sum too large for a number. JSON has no infinity, but this becomes one.
            Some(v) => out.extend(if v > 0.0 { &b"1e999"[..] } else { b"-1e999" }),
            None => out.extend(b"null"),
        }
    }
}

/// More than a number takes as text, and than what [`write_aggregate`] writes.
const NUMBER: usize = 512;
const AGGREGATE: usize = 5 * NUMBER;

fn write_rows<'a>(out: &mut Vec<u8>, rows: impl Iterator<Item = &'a OwnedRow>) -> core::Result<()> {
    push(out, b'[')?;
    for (i, row) in rows.enumerate() {
        reserve_json(out, row.iter(), 2)?;
        if i > 0 {
            out.push(b',');
        }
        write_json_strings(out, row.iter());
    }
    push(out, b']')
}

// ---- One-shot functions ----

#[napi(catch_unwind)]
pub fn build_mode() -> &'static str {
    core::BUILD_MODE.to_str().unwrap_or_default()
}

#[napi(catch_unwind)]
pub fn schema_json(path: Unknown) -> Result<String> {
    let path = text(path, "schemaJson(path): path argument required")?;
    json(column_names(&path).map_err(Failed::from).map(|names| {
        let mut out = Vec::new();
        write_json_strings(&mut out, names.header().iter().map(Vec::as_slice));
        out
    }))
}

#[napi(catch_unwind)]
pub fn count_json(path: Unknown, condition: Unknown, negate: Unknown) -> Result<i64> {
    let path = text(path, "countJson(path): path argument required")?;
    let (condition, negate) = (optional_text(condition)?, flag(negate, false)?);
    let count = || {
        let mut options = QueryOptions { negate, ..Default::default() };
        if let Some(c) = &condition {
            let mut names = column_names(&path)?;
            options.predicates = parse_where(&mut names, c.as_bytes())?;
            options.extra_columns = names.extra();
        }
        parallel::count_rows_where(path_from_bytes(path.as_bytes())?, &options, 0).map_err(named(&options.extra_columns))
    };
    count().map(|n| n as i64).map_err(scan_error)
}

#[napi(catch_unwind)]
pub fn aggregate_json(path: Unknown, column: Unknown, condition: Unknown) -> Result<String> {
    let path = text(path, "aggregateJson(path, column): path required")?;
    let column = text(column, "aggregateJson(path, column): column required")?;
    let condition = optional_text(condition)?;
    let run = || {
        let mut names = column_names(&path)?;
        let column = names.resolve(column.as_bytes())?;
        let predicates = predicates(&mut names, condition.as_deref())?;
        let stop_after_column = last_column(&predicates, [column]);
        let options = QueryOptions { predicates, stop_after_column, extra_columns: names.extra(), ..Default::default() };
        let a = parallel::aggregate(path_from_bytes(path.as_bytes())?, &options, column, 0)
            .map_err(named(&options.extra_columns))?;
        let mut out = vec![b'{'];
        write_aggregate(&mut out, &a);
        out.extend(format!(",\"has_values\":{}}}", a.count > 0).bytes());
        Ok(out)
    };
    json(run())
}

#[napi(catch_unwind)]
pub fn group_by_json(path: Unknown, group_column: Unknown, agg_column: Unknown, condition: Unknown) -> Result<String> {
    let path = text(path, "groupByJson(path, groupColumn, aggColumn): path required")?;
    let group_column = text(group_column, "groupByJson(path, groupColumn, aggColumn): groupColumn required")?;
    let agg_column = text(agg_column, "groupByJson(path, groupColumn, aggColumn): aggColumn required")?;
    let condition = optional_text(condition)?;
    let run = || {
        let mut names = column_names(&path)?;
        let group = names.resolve(group_column.as_bytes())?;
        let agg = names.resolve(agg_column.as_bytes())?;
        let predicates = predicates(&mut names, condition.as_deref())?;
        let options = QueryOptions { predicates, extra_columns: names.extra(), ..Default::default() };
        let groups = parallel::group_by(path_from_bytes(path.as_bytes())?, &options, group, agg, 0)
            .map_err(named(&options.extra_columns))?;
        let mut out = vec![b'{'];
        for (i, (key, a)) in groups.entries().iter().enumerate() {
            reserve_json(&mut out, [key.as_slice()].into_iter(), AGGREGATE)?;
            if i > 0 {
                out.push(b',');
            }
            write_json_string(&mut out, key);
            out.extend(b":{");
            write_aggregate(&mut out, a);
            out.push(b'}');
        }
        push(&mut out, b'}')?;
        Ok(out)
    };
    json(run())
}

#[napi(catch_unwind)]
pub fn scan_array_json(path: Unknown, condition: Unknown, columns: Unknown, limit: Unknown, negate: Unknown) -> Result<String> {
    let path = text(path, "scanArrayJson(path): path required")?;
    let (condition, columns) = (optional_text(condition)?, optional_text(columns)?);
    let (limit, negate) = (int(limit, -1)?, flag(negate, false)?);
    let run = || {
        let mut q = open_projected(&path, condition.as_deref(), columns.as_deref(), limit, negate)?;
        let mut out = b"{\"names\":".to_vec();
        write_names(&mut out, &q);
        out.extend(b",\"rows\":[");
        let mut first = true;
        while q.advance().map_err(|e| named(q.extra_columns())(e))? {
            reserve_json(&mut out, q.row().iter(), 2)?;
            if !first {
                out.push(b',');
            }
            first = false;
            write_json_strings(&mut out, q.row().iter());
        }
        memory::append(&mut out, b"]}")?;
        Ok(out)
    };
    json(run())
}

/// The options for an unprojected query, and the number of `column` in it.
fn sorted_options(path: &str, column: &str, condition: Option<&str>) -> core::Result<(QueryOptions, usize)> {
    let mut names = column_names(path)?;
    let column = names.resolve(column.as_bytes())?;
    let predicates = predicates(&mut names, condition)?;
    Ok((QueryOptions { predicates, extra_columns: names.extra(), ..Default::default() }, column))
}

#[napi(catch_unwind)]
pub fn topk_json(path: Unknown, column: Unknown, k: Unknown, condition: Unknown, descending: Unknown) -> Result<String> {
    let path = text(path, "topkJson(path, column, k): path required")?;
    let column = text(column, "topkJson(path, column, k): column required")?;
    let k = usize::try_from(int(k, 10)?).map_err(|_| fail("topkJson(path, column, k): k must not be negative"))?;
    let (condition, descending) = (optional_text(condition)?, flag(descending, true)?);
    let run = || {
        let (options, column) = sorted_options(&path, &column, condition.as_deref())?;
        let top = parallel::top_k(path_from_bytes(path.as_bytes())?, &options, column, k, descending, 0)
            .map_err(named(&options.extra_columns))?;
        let q = open(&path, options)?;
        let mut out = b"{\"names\":".to_vec();
        write_names(&mut out, &q);
        out.extend(b",\"rows\":");
        write_rows(&mut out, top.iter().map(|(_, row)| row))?;
        memory::append(&mut out, b",\"keys\":[")?;
        for (i, (key, _)) in top.iter().enumerate() {
            memory::reserve(&mut out, NUMBER)?;
            if i > 0 {
                out.push(b',');
            }
            write_float(&mut out, *key);
        }
        memory::append(&mut out, b"]}")?;
        Ok(out)
    };
    json(run())
}

#[napi(catch_unwind)]
pub fn order_by_json(path: Unknown, column: Unknown, condition: Unknown, descending: Unknown) -> Result<String> {
    let path = text(path, "orderByJson(path, column): path required")?;
    let column = text(column, "orderByJson(path, column): column required")?;
    let (condition, descending) = (optional_text(condition)?, flag(descending, false)?);
    let run = || {
        let (options, column) = sorted_options(&path, &column, condition.as_deref())?;
        let rows = parallel::order_by(path_from_bytes(path.as_bytes())?, &options, column, descending, 0)
            .map_err(named(&options.extra_columns))?;
        let q = open(&path, options)?;
        let mut out = b"{\"names\":".to_vec();
        write_names(&mut out, &q);
        out.extend(b",\"rows\":");
        write_rows(&mut out, rows.iter())?;
        push(&mut out, b'}')?;
        Ok(out)
    };
    json(run())
}

#[napi(catch_unwind)]
pub fn validate_json(path: Unknown, schema: Unknown, max_errors: Unknown) -> Result<String> {
    let path = text(path, "validateJson(path, schema): path required")?;
    let schema = text(schema, "validateJson(path, schema): schema required")?;
    let max_errors = usize::try_from(int(max_errors, 100)?).ok().filter(|&n| n > 0).unwrap_or(100);
    let run = || {
        let mut v = Validator::open(path_from_bytes(path.as_bytes())?, schema.as_bytes())?;
        let extra = v.extra_columns().to_vec();
        let report = v.report(max_errors).map_err(named(&extra))?;
        let mut out = Vec::new();
        report.write_json(&mut out)?;
        Ok(out)
    };
    json(run())
}

#[napi(catch_unwind)]
pub fn validate_to_files(path: Unknown, schema: Unknown, accepted: Unknown, rejected: Unknown) -> Result<String> {
    let path = text(path, "input path required")?;
    let schema = text(schema, "schema required")?;
    let accepted = text(accepted, "accepted path required")?;
    let rejected = text(rejected, "rejected path required")?;
    let run = || {
        let mut v = Validator::open(path_from_bytes(path.as_bytes())?, schema.as_bytes())?;
        let extra = v.extra_columns().to_vec();
        let (accepted, rejected) = (path_from_bytes(accepted.as_bytes())?, path_from_bytes(rejected.as_bytes())?);
        core::write_to_files(&mut v, &accepted, &rejected).map_err(named(&extra))
    };
    let s = run().map_err(scan_error)?;
    Ok(format!(
        "{{\"rowsTotal\":{},\"rowsValid\":{},\"rowsInvalid\":{},\"errorsTotal\":{}}}",
        s.rows_total, s.rows_valid, s.rows_invalid, s.errors_total
    ))
}

// ---- Handles ----

/// Open scans by id. JavaScript only ever holds the id, so a stale or made-up
/// handle is an error, never a bad pointer. Closing one that another thread is
/// using frees it when that call returns.
struct Registry<T> {
    open: Mutex<(i64, HashMap<i64, Arc<Mutex<T>>>)>,
}

/// A panic elsewhere leaves the value usable, or its handle closed.
fn lock<T>(m: &Mutex<T>) -> MutexGuard<'_, T> {
    m.lock().unwrap_or_else(PoisonError::into_inner)
}

impl<T> Registry<T> {
    fn new() -> Self {
        Registry { open: Mutex::new((0, HashMap::new())) }
    }

    fn insert(&self, value: T) -> i64 {
        let (last, open) = &mut *lock(&self.open);
        *last += 1;
        open.insert(*last, Arc::new(Mutex::new(value)));
        *last
    }

    fn with<R>(&self, id: i64, unknown: &str, f: impl FnOnce(&mut T) -> R) -> Result<R> {
        let value = lock(&self.open).1.get(&id).cloned().ok_or_else(|| fail(unknown))?;
        let mut value = value.try_lock().map_err(|_| fail(unknown))?;
        Ok(f(&mut value))
    }

    fn close(&self, id: i64) {
        // Freed after the registry is unlocked.
        let closed = lock(&self.open).1.remove(&id);
        drop(closed);
    }
}

static SCANS: LazyLock<Registry<Query>> = LazyLock::new(Registry::new);
static VALIDATORS: LazyLock<Registry<Validator>> = LazyLock::new(Registry::new);

#[napi(object)]
pub struct Opened {
    pub handle: i64,
    pub names_json: String,
}

fn handle(v: Unknown, invalid: &str) -> Result<i64> {
    Some(int(v, 0)?).filter(|&id| id > 0).ok_or_else(|| fail(invalid))
}

/// The only element of a JSON array, without its brackets.
fn unwrap_single(batch: std::result::Result<Option<Vec<u8>>, Failed>) -> Result<Option<String>> {
    batch_text(batch.map(|rows| {
        rows.map(|mut r| {
            r.pop();
            r.remove(0);
            r
        })
    }))
}

fn batch_text(batch: std::result::Result<Option<Vec<u8>>, Failed>) -> Result<Option<String>> {
    batch.map_err(scan_error)?.map(|b| json(Ok(b))).transpose()
}

fn read_rows(q: &mut Query, options: BatchOptions) -> std::result::Result<Option<Vec<u8>>, Failed> {
    core::read_rows(q, options).map_err(|e| named(q.extra_columns())(e))
}

const ONE_ROW: BatchOptions = BatchOptions { max_rows: 1, target_bytes: usize::MAX };

fn batch_options(rows: Unknown, bytes: Unknown) -> Result<BatchOptions> {
    let (rows, bytes) = (int(rows, 1024)?, int(bytes, 1024 * 1024)?);
    if !(1..=65536).contains(&rows) || bytes < 1 {
        return Err(fail("invalid batch size"));
    }
    Ok(BatchOptions { max_rows: rows as usize, target_bytes: usize::try_from(bytes).unwrap_or(usize::MAX) })
}

#[napi(catch_unwind)]
pub fn open_scan(path: Unknown, condition: Unknown, columns: Unknown, limit: Unknown, negate: Unknown) -> Result<Opened> {
    let path = text(path, "openScan(path): path required")?;
    let (condition, columns) = (optional_text(condition)?, optional_text(columns)?);
    let (limit, negate) = (int(limit, -1)?, flag(negate, false)?);
    let q = open_projected(&path, condition.as_deref(), columns.as_deref(), limit, negate).map_err(scan_error)?;
    let mut names = Vec::new();
    write_names(&mut names, &q);
    Ok(Opened { names_json: json(Ok(names))?, handle: SCANS.insert(q) })
}

#[napi(catch_unwind)]
pub fn next_row_json(id: Unknown) -> Result<Option<String>> {
    let id = handle(id, "nextRowJson(handle): invalid handle")?;
    let unknown = "nextRowJson(handle): unknown, already-closed, or concurrently-in-use handle";
    unwrap_single(SCANS.with(id, unknown, |q| read_rows(q, ONE_ROW))?)
}

#[napi(catch_unwind)]
pub fn next_batch_json(id: Unknown, rows: Unknown, bytes: Unknown) -> Result<Option<String>> {
    let id = handle(id, "invalid handle")?;
    let options = batch_options(rows, bytes);
    batch_text(SCANS.with(id, "unknown or busy handle", |q| options.map(|o| read_rows(q, o)))??)
}

#[napi(catch_unwind)]
pub fn close_scan(id: Unknown) -> Result<()> {
    SCANS.close(int(id, 0)?);
    Ok(())
}

#[napi(catch_unwind)]
pub fn open_validator(path: Unknown, schema: Unknown) -> Result<Opened> {
    let path = text(path, "openValidator(path, schema): path required")?;
    let schema = text(schema, "openValidator(path, schema): schema required")?;
    let v = path_from_bytes(path.as_bytes()).and_then(|p| Validator::open(p, schema.as_bytes())).map_err(scan_error)?;
    let mut names = Vec::new();
    write_json_strings(&mut names, v.header().iter().map(Vec::as_slice));
    Ok(Opened { names_json: json(Ok(names))?, handle: VALIDATORS.insert(v) })
}

fn read_checked(v: &mut Validator, options: BatchOptions) -> std::result::Result<Option<Vec<u8>>, Failed> {
    core::read_validated_rows(v, options).map_err(named(v.extra_columns()))
}

#[napi(catch_unwind)]
pub fn validator_next_json(id: Unknown) -> Result<Option<String>> {
    let id = handle(id, "validatorNextJson(handle): invalid handle")?;
    let unknown = "validatorNextJson(handle): unknown, already-closed, or concurrently-in-use handle";
    unwrap_single(VALIDATORS.with(id, unknown, |v| read_checked(v, ONE_ROW))?)
}

#[napi(catch_unwind)]
pub fn validator_batch_json(id: Unknown, rows: Unknown, bytes: Unknown) -> Result<Option<String>> {
    let id = handle(id, "invalid handle")?;
    let options = batch_options(rows, bytes);
    batch_text(VALIDATORS.with(id, "unknown or busy handle", |v| options.map(|o| read_checked(v, o)))??)
}

#[napi(catch_unwind)]
pub fn validator_totals_json(id: Unknown) -> Result<String> {
    let id = handle(id, "validatorTotalsJson(handle): invalid handle")?;
    VALIDATORS.with(id, "validatorTotalsJson(handle): unknown or already-closed handle", |v| {
        format!(
            "{{\"rowsTotal\":{},\"rowsValid\":{},\"rowsInvalid\":{}}}",
            v.row_number(),
            v.rows_valid(),
            v.rows_invalid()
        )
    })
}

#[napi(catch_unwind)]
pub fn close_validator(id: Unknown) -> Result<()> {
    VALIDATORS.close(int(id, 0)?);
    Ok(())
}
