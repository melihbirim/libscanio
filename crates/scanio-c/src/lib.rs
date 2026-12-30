//! The C ABI. `include/libscanio.h` documents every function.
//!
//! Handles are boxed Rust values behind opaque pointers. Every function that
//! can fail runs inside [`guard`], so a panic becomes an error and never
//! crosses into C.
//!
//! # Safety
//!
//! The caller keeps the promises of the header: pointers are null or valid,
//! strings end in NUL, lengths are right, and a handle is used by one thread at
//! a time and not after it was closed.
#![allow(clippy::missing_safety_doc)]

use std::cell::RefCell;
use std::ffi::{c_char, c_int, CStr, CString};
use std::panic::{catch_unwind, AssertUnwindSafe};
use std::ptr;
use std::slice;

use scanio_core as core;
use scanio_core::memory;
use scanio_core::{parallel, path_from_bytes, Error, Format, Op, Predicate, Query, QueryOptions, Row, Validator};

thread_local! {
    static LAST_ERROR: RefCell<Option<CString>> = const { RefCell::new(None) };
}

fn set_error(message: &str) {
    LAST_ERROR.with(|e| *e.borrow_mut() = CString::new(message.replace("\0", "\\0")).ok());
}

/// Runs `f` and turns an error or a panic into a message and `failed`.
fn guard<T>(failed: T, f: impl FnOnce() -> Result<T, String>) -> T {
    LAST_ERROR.with(|e| *e.borrow_mut() = None);
    let message = match catch_unwind(AssertUnwindSafe(f)) {
        Ok(Ok(v)) => return v,
        Ok(Err(message)) => message,
        Err(_) => "internal error".to_string(),
    };
    set_error(&message);
    failed
}

/// Adds what was being done to an error name.
fn while_doing(what: &str) -> impl Fn(Error) -> String + '_ {
    move |e| format!("{what} failed: {e}")
}

/// Like [`while_doing`], for a check that can fail because no record has one of
/// these columns.
fn while_checking<'a>(what: &'a str, extra: &'a [Vec<u8>]) -> impl Fn(Error) -> String + 'a {
    move |e| format!("{what} failed: {}", core::describe_error(e, extra))
}

unsafe fn handle<'a, T>(p: *mut T, what: &str) -> Result<&'a mut T, String> {
    p.as_mut().ok_or_else(|| format!("{what} is null"))
}

unsafe fn text<'a>(p: *const c_char, what: &str) -> Result<&'a [u8], String> {
    if p.is_null() {
        return Err(format!("{what} is null"));
    }
    Ok(CStr::from_ptr(p).to_bytes())
}

/// A slice from a pointer that may be null when `n` is zero.
unsafe fn items<'a, T>(p: *const T, n: usize) -> Result<&'a [T], String> {
    if n == 0 {
        return Ok(&[]);
    }
    if p.is_null() {
        return Err("array is null".into());
    }
    Ok(slice::from_raw_parts(p, n))
}

unsafe fn put<T>(out: *mut T, value: T) {
    if !out.is_null() {
        out.write(value);
    }
}

unsafe fn close<T>(p: *mut T) {
    if !p.is_null() {
        drop(Box::from_raw(p));
    }
}

fn c_names(header: &[Vec<u8>]) -> Vec<CString> {
    header.iter().map(|h| CString::new(h.split(|&c| c == 0).next().unwrap_or_default()).unwrap_or_default()).collect()
}

/// The current row as C strings, reused from row to row.
#[derive(Default)]
struct CRow {
    text: Vec<u8>,
    fields: Vec<*const c_char>,
}

impl CRow {
    fn set<'a>(&mut self, fields: impl Iterator<Item = &'a [u8]> + Clone) -> Result<(), Error> {
        self.text.clear();
        self.fields.clear();
        // Reserve first: the pointers below must stay valid.
        memory::reserve(&mut self.text, fields.clone().map(|f| f.len() + 1).sum())?;
        memory::reserve(&mut self.fields, fields.clone().count())?;
        let base: *const u8 = self.text.as_ptr();
        for field in fields {
            self.fields.push(base.wrapping_add(self.text.len()).cast());
            self.text.extend_from_slice(field);
            self.text.push(0);
        }
        Ok(())
    }

    fn set_row(&mut self, row: Row<'_>) -> Result<(), Error> {
        self.set(row.iter())
    }

    unsafe fn output(&self, fields: *mut *const *const c_char, n: *mut usize) {
        put(fields, self.fields.as_ptr());
        put(n, self.fields.len());
    }
}

#[no_mangle]
pub extern "C" fn scanio_build_mode() -> *const c_char {
    core::BUILD_MODE.as_ptr()
}

#[no_mangle]
pub extern "C" fn scanio_last_error() -> *const c_char {
    LAST_ERROR.with(|e| e.borrow().as_ref().map_or(ptr::null(), |m| m.as_ptr()))
}

// ---- Queries ----

#[repr(C)]
pub struct CPredicate {
    column: usize,
    op: c_int,
    value: *const c_char,
    values: *const *const c_char,
    n_values: usize,
}

#[repr(C)]
pub struct COptions {
    columns: *const usize,
    n_columns: usize,
    predicates: *const CPredicate,
    n_predicates: usize,
    limit: i64,
    max_column: i64,
    negate: c_int,
}

unsafe fn predicates(p: *const CPredicate, n: usize) -> Result<Vec<Predicate>, String> {
    items(p, n)?
        .iter()
        .map(|p| {
            let op = match p.op {
                1 => Op::Neq,
                2 => Op::Gt,
                3 => Op::Gte,
                4 => Op::Lt,
                5 => Op::Lte,
                6 => {
                    let values = items(p.values, p.n_values)?.iter().map(|&v| text(v, "predicate value"));
                    return Ok(Predicate::is_in(p.column, values.collect::<Result<Vec<_>, _>>()?));
                }
                _ => Op::Eq,
            };
            Ok(Predicate::new(p.column, op, text(p.value, "predicate value")?))
        })
        .collect()
}

pub struct Scanner {
    query: Query,
    names: Vec<CString>,
    row: CRow,
}

#[no_mangle]
pub unsafe extern "C" fn scanio_open(path: *const c_char, options: *const COptions) -> *mut Scanner {
    guard(ptr::null_mut(), || {
        let path = text(path, "path")?;
        let mut o = QueryOptions::default();
        if let Some(c) = options.as_ref() {
            o.predicates = predicates(c.predicates, c.n_predicates)?;
            o.columns = (c.n_columns > 0).then(|| items(c.columns, c.n_columns)).transpose()?.map(<[usize]>::to_vec);
            o.limit = usize::try_from(c.limit).ok();
            o.stop_after_column = usize::try_from(c.max_column).ok();
            o.negate = c.negate != 0;
        }
        let query = path_from_bytes(path).and_then(|p| Query::open(p, o)).map_err(while_doing("open"))?;
        let names = c_names(query.header());
        Ok(Box::into_raw(Box::new(Scanner { query, names, row: CRow::default() })))
    })
}

#[no_mangle]
pub unsafe extern "C" fn scanio_close(scanner: *mut Scanner) {
    close(scanner);
}

#[no_mangle]
pub unsafe extern "C" fn scanio_column_index(scanner: *mut Scanner, name: *const c_char) -> usize {
    match (scanner.as_ref(), text(name, "name")) {
        (Some(s), Ok(name)) => s.query.column_index(name).unwrap_or(usize::MAX),
        _ => usize::MAX,
    }
}

#[no_mangle]
pub unsafe extern "C" fn scanio_n_columns(scanner: *mut Scanner) -> usize {
    scanner.as_ref().map_or(0, |s| s.names.len())
}

#[no_mangle]
pub unsafe extern "C" fn scanio_column_name(scanner: *mut Scanner, index: usize) -> *const c_char {
    scanner.as_ref().and_then(|s| s.names.get(index)).map_or(ptr::null(), |n| n.as_ptr())
}

#[no_mangle]
pub unsafe extern "C" fn scanio_next(scanner: *mut Scanner, out_fields: *mut *const *const c_char, out_n: *mut usize) -> c_int {
    guard(-1, || {
        let s = handle(scanner, "scanner")?;
        if !s.query.advance().map_err(while_doing("next"))? {
            return Ok(0);
        }
        s.row.set_row(s.query.row()).map_err(while_doing("scan"))?;
        s.row.output(out_fields, out_n);
        Ok(1)
    })
}

#[no_mangle]
pub unsafe extern "C" fn scanio_count(scanner: *mut Scanner) -> i64 {
    guard(-1, || {
        let n = handle(scanner, "scanner")?.query.count().map_err(while_doing("count"))?;
        Ok(n as i64)
    })
}

#[repr(C)]
pub struct CAggregate {
    count: u64,
    sum: f64,
    min: f64,
    max: f64,
    avg: f64,
    has_values: c_int,
}

#[no_mangle]
pub unsafe extern "C" fn scanio_aggregate(scanner: *mut Scanner, column: usize, out: *mut CAggregate) -> c_int {
    guard(-1, || {
        let s = handle(scanner, "scanner")?;
        let out = handle(out, "output pointer")?;
        let a = core::aggregate(&mut s.query, column).map_err(while_doing("aggregate"))?;
        *out = CAggregate {
            count: a.count as u64,
            sum: a.sum,
            min: a.min.unwrap_or(0.0),
            max: a.max.unwrap_or(0.0),
            avg: a.avg().unwrap_or(0.0),
            has_values: (a.count > 0) as c_int,
        };
        Ok(0)
    })
}

// ---- Sorted rows ----

pub struct TopK {
    rows: std::vec::IntoIter<(f64, core::OwnedRow)>,
    row: CRow,
}

#[no_mangle]
pub unsafe extern "C" fn scanio_topk(scanner: *mut Scanner, column: usize, k: usize, descending: c_int) -> *mut TopK {
    guard(ptr::null_mut(), || {
        let s = handle(scanner, "scanner")?;
        let rows = core::top_k(&mut s.query, column, k, descending != 0).map_err(while_doing("topk"))?;
        Ok(Box::into_raw(Box::new(TopK { rows: rows.into_iter(), row: CRow::default() })))
    })
}

#[no_mangle]
pub unsafe extern "C" fn scanio_topk_next(
    topk: *mut TopK,
    out_fields: *mut *const *const c_char,
    out_n: *mut usize,
    out_key: *mut f64,
) -> c_int {
    guard(-1, || {
        let t = handle(topk, "topk context")?;
        let Some((key, row)) = t.rows.next() else { return Ok(0) };
        t.row.set(row.iter()).map_err(while_doing("topk"))?;
        t.row.output(out_fields, out_n);
        put(out_key, key);
        Ok(1)
    })
}

#[no_mangle]
pub unsafe extern "C" fn scanio_topk_close(topk: *mut TopK) {
    close(topk);
}

pub struct OrderBy {
    rows: std::vec::IntoIter<core::OwnedRow>,
    row: CRow,
}

#[no_mangle]
pub unsafe extern "C" fn scanio_order_by(scanner: *mut Scanner, column: usize, descending: c_int) -> *mut OrderBy {
    guard(ptr::null_mut(), || {
        let s = handle(scanner, "scanner")?;
        let rows = core::order_by(&mut s.query, column, descending != 0).map_err(while_doing("order_by"))?;
        Ok(Box::into_raw(Box::new(OrderBy { rows: rows.into_iter(), row: CRow::default() })))
    })
}

#[no_mangle]
pub unsafe extern "C" fn scanio_order_by_next(order: *mut OrderBy, out_fields: *mut *const *const c_char, out_n: *mut usize) -> c_int {
    guard(-1, || {
        let o = handle(order, "order_by context")?;
        let Some(row) = o.rows.next() else { return Ok(0) };
        o.row.set(row.iter()).map_err(while_doing("order_by"))?;
        o.row.output(out_fields, out_n);
        Ok(1)
    })
}

#[no_mangle]
pub unsafe extern "C" fn scanio_order_by_close(order: *mut OrderBy) {
    close(order);
}

// ---- All rows at once ----

#[derive(Default)]
pub struct Collected {
    text: Vec<u8>,
    n_rows: usize,
    n_cols: usize,
}

#[no_mangle]
pub unsafe extern "C" fn scanio_collect(scanner: *mut Scanner) -> *mut Collected {
    guard(ptr::null_mut(), || {
        let s = handle(scanner, "scanner")?;
        let mut c = Collected::default();
        while s.query.advance().map_err(while_doing("collect"))? {
            let row = s.query.row();
            if c.n_rows == 0 {
                c.n_cols = row.len();
            }
            memory::reserve(&mut c.text, row.iter().map(|f| f.len() + 1).sum()).map_err(while_doing("collect"))?;
            for field in row.iter() {
                c.text.extend_from_slice(field);
                c.text.push(0);
            }
            c.n_rows += 1;
        }
        Ok(Box::into_raw(Box::new(c)))
    })
}

/// Null when there is nothing to point at.
fn data_pointer<T>(v: &[T]) -> *const T {
    if v.is_empty() { ptr::null() } else { v.as_ptr() }
}

#[no_mangle]
pub unsafe extern "C" fn scanio_collect_data(c: *mut Collected, out_len: *mut usize) -> *const c_char {
    let Some(c) = c.as_ref() else { return ptr::null() };
    put(out_len, c.text.len());
    data_pointer(&c.text).cast()
}

#[no_mangle]
pub unsafe extern "C" fn scanio_collect_n_rows(c: *mut Collected) -> usize {
    c.as_ref().map_or(0, |c| c.n_rows)
}

#[no_mangle]
pub unsafe extern "C" fn scanio_collect_n_cols(c: *mut Collected) -> usize {
    c.as_ref().map_or(0, |c| c.n_cols)
}

#[no_mangle]
pub unsafe extern "C" fn scanio_collect_close(c: *mut Collected) {
    close(c);
}

#[no_mangle]
pub unsafe extern "C" fn scanio_collect_columnar(scanner: *mut Scanner) -> *mut parallel::Columns {
    guard(ptr::null_mut(), || {
        let s = handle(scanner, "scanner")?;
        // The first row decides how many columns there are.
        let mut columns = parallel::Columns::new(0);
        while s.query.advance().map_err(while_doing("collect"))? {
            let row = s.query.row();
            if columns.n_rows == 0 {
                columns = parallel::Columns::new(row.len());
            }
            columns.push(row).map_err(while_doing("collect"))?;
        }
        Ok(Box::into_raw(Box::new(columns)))
    })
}

#[no_mangle]
pub unsafe extern "C" fn scanio_parallel_collect_columnar(
    path: *const c_char,
    delimiter: u8,
    where_: *const CPredicate,
    n_where: usize,
    negate: c_int,
    num_threads: usize,
) -> *mut parallel::Columns {
    guard(ptr::null_mut(), || {
        let path = text(path, "path")?;
        let predicates = predicates(where_, n_where)?;
        let columns = path_from_bytes(path)
            .and_then(|p| {
                let options = QueryOptions { delimiter: Some(delimiter), predicates, negate: negate != 0, ..Default::default() };
                parallel::scan_columns(p, &options, num_threads)
            })
            .map_err(while_doing("parallel scan"))?;
        Ok(Box::into_raw(Box::new(columns)))
    })
}

#[no_mangle]
pub unsafe extern "C" fn scanio_collect_columnar_n_rows(c: *mut parallel::Columns) -> usize {
    c.as_ref().map_or(0, |c| c.n_rows)
}

#[no_mangle]
pub unsafe extern "C" fn scanio_collect_columnar_n_cols(c: *mut parallel::Columns) -> usize {
    c.as_ref().map_or(0, |c| c.columns.len())
}

#[no_mangle]
pub unsafe extern "C" fn scanio_collect_columnar_data(c: *mut parallel::Columns, column: usize, out_len: *mut usize) -> *const c_char {
    let Some(column) = c.as_ref().and_then(|c| c.columns.get(column)) else { return ptr::null() };
    put(out_len, column.data.len());
    data_pointer(&column.data).cast()
}

#[no_mangle]
pub unsafe extern "C" fn scanio_collect_columnar_offsets(c: *mut parallel::Columns, column: usize, out_len: *mut usize) -> *const u32 {
    let Some(column) = c.as_ref().and_then(|c| c.columns.get(column)) else { return ptr::null() };
    put(out_len, column.offsets.len());
    data_pointer(&column.offsets)
}

#[no_mangle]
pub unsafe extern "C" fn scanio_collect_columnar_close(c: *mut parallel::Columns) {
    close(c);
}

// ---- Validation ----

/// Zero means the default.
fn max_errors(n: usize) -> usize {
    if n == 0 { 100 } else { n }
}

/// JSON text never contains NUL, so this does not lose anything.
fn c_string(mut text: Vec<u8>) -> Result<CString, Error> {
    memory::reserve(&mut text, 1)?;
    Ok(CString::new(text).unwrap_or_default())
}

pub struct ValidationReport {
    json: CString,
}

#[no_mangle]
pub unsafe extern "C" fn scanio_validate(path: *const c_char, schema: *const c_char, errors: usize) -> *mut ValidationReport {
    guard(ptr::null_mut(), || {
        let (path, schema) = (text(path, "path")?, text(schema, "schema_json")?);
        let mut v = path_from_bytes(path).and_then(|p| Validator::open(p, schema)).map_err(while_doing("validate"))?;
        let extra = v.extra_columns().to_vec();
        let report = v.report(max_errors(errors)).map_err(while_checking("validate", &extra))?;
        let mut json = Vec::new();
        let json = report.write_json(&mut json).and_then(|()| c_string(json)).map_err(while_doing("validate"))?;
        Ok(Box::into_raw(Box::new(ValidationReport { json })))
    })
}

#[no_mangle]
pub unsafe extern "C" fn scanio_validate_json(report: *mut ValidationReport) -> *const c_char {
    report.as_ref().map_or(ptr::null(), |r| r.json.as_ptr())
}

#[no_mangle]
pub unsafe extern "C" fn scanio_validate_free(report: *mut ValidationReport) {
    close(report);
}

pub struct CValidator {
    validator: Validator,
    names: Vec<CString>,
    row: CRow,
    errors: CString,
}

#[no_mangle]
pub unsafe extern "C" fn scanio_validator_open(path: *const c_char, schema: *const c_char) -> *mut CValidator {
    guard(ptr::null_mut(), || {
        let (path, schema) = (text(path, "path")?, text(schema, "schema_json")?);
        let validator = path_from_bytes(path)
            .and_then(|p| Validator::open(p, schema))
            .map_err(|e| format!("cannot open validator: {e}"))?;
        let names = c_names(validator.header());
        Ok(Box::into_raw(Box::new(CValidator { validator, names, row: CRow::default(), errors: CString::default() })))
    })
}

#[no_mangle]
pub unsafe extern "C" fn scanio_validator_close(v: *mut CValidator) {
    close(v);
}

#[no_mangle]
pub unsafe extern "C" fn scanio_validator_n_columns(v: *mut CValidator) -> usize {
    v.as_ref().map_or(0, |v| v.names.len())
}

#[no_mangle]
pub unsafe extern "C" fn scanio_validator_column_name(v: *mut CValidator, index: usize) -> *const c_char {
    v.as_ref().and_then(|v| v.names.get(index)).map_or(ptr::null(), |n| n.as_ptr())
}

#[no_mangle]
pub unsafe extern "C" fn scanio_validator_next(
    v: *mut CValidator,
    out_fields: *mut *const *const c_char,
    out_n: *mut usize,
    out_errors: *mut *const c_char,
    out_row_number: *mut u64,
) -> c_int {
    guard(-1, || {
        let v = handle(v, "validator")?;
        let more = v.validator.advance();
        if !more.map_err(while_checking("validate", v.validator.extra_columns()))? {
            return Ok(0);
        }
        v.row.set_row(v.validator.row()).map_err(while_doing("validate"))?;
        v.row.output(out_fields, out_n);
        put(out_row_number, v.validator.row_number());
        if !out_errors.is_null() {
            if v.validator.errors().is_empty() {
                out_errors.write(ptr::null());
            } else {
                let mut json = std::mem::take(&mut v.errors).into_bytes();
                json.clear();
                let json = v.validator.write_errors(&mut json).and_then(|()| c_string(json));
                v.errors = json.map_err(while_doing("validate"))?;
                out_errors.write(v.errors.as_ptr());
            }
        }
        Ok(1)
    })
}

#[no_mangle]
pub unsafe extern "C" fn scanio_validator_rows_total(v: *mut CValidator) -> u64 {
    v.as_ref().map_or(0, |v| v.validator.row_number())
}

#[no_mangle]
pub unsafe extern "C" fn scanio_validator_rows_valid(v: *mut CValidator) -> u64 {
    v.as_ref().map_or(0, |v| v.validator.rows_valid())
}

#[no_mangle]
pub unsafe extern "C" fn scanio_validator_rows_invalid(v: *mut CValidator) -> u64 {
    v.as_ref().map_or(0, |v| v.validator.rows_invalid())
}

#[repr(C)]
#[derive(Default)]
pub struct CImportStats {
    rows_total: u64,
    rows_valid: u64,
    rows_invalid: u64,
    errors_total: u64,
}

#[no_mangle]
pub unsafe extern "C" fn scanio_validate_to_files(
    path: *const c_char,
    schema: *const c_char,
    accepted: *const c_char,
    rejected: *const c_char,
    out: *mut CImportStats,
) -> c_int {
    guard(-1, || {
        put(out, CImportStats::default());
        let arguments = || Ok::<_, String>((text(path, "")?, text(schema, "")?, text(accepted, "")?, text(rejected, "")?, handle(out, "")?));
        let (path, schema, accepted, rejected, out) =
            arguments().map_err(|_| "validate_to_files requires input, schema, two outputs and stats".to_string())?;
        let mut v = path_from_bytes(path).and_then(|p| Validator::open(p, schema)).map_err(while_doing("validate_to_files"))?;
        let extra = v.extra_columns().to_vec();
        let mut run = || core::write_to_files(&mut v, &path_from_bytes(accepted)?, &path_from_bytes(rejected)?);
        let s = run().map_err(while_checking("validate_to_files", &extra))?;
        *out = CImportStats {
            rows_total: s.rows_total,
            rows_valid: s.rows_valid,
            rows_invalid: s.rows_invalid,
            errors_total: s.errors_total,
        };
        Ok(0)
    })
}

#[no_mangle]
pub unsafe extern "C" fn scanio_validate_outcome(
    input: *const c_char,
    input_len: usize,
    schema: *const c_char,
    format: c_int,
    full: c_int,
) -> *mut c_char {
    guard(ptr::null_mut(), || {
        if input.is_null() {
            return Err("input is null".into());
        }
        let input = items(input.cast::<u8>(), input_len)?;
        let schema = text(schema, "schema")?;
        if !(0..=1).contains(&full) {
            return Err("invalid validation options".into());
        }
        let validator = match format {
            0 => path_from_bytes(input).and_then(|p| Validator::open(p, schema)),
            1 => memory::copy(input).and_then(|text| Validator::from_bytes(text, Format::Csv, schema)),
            2 => memory::copy(input).and_then(|text| Validator::from_bytes(text, Format::Ndjson, schema)),
            _ => return Err("invalid validation options".into()),
        };
        let mut json = Vec::new();
        let mut v = validator.map_err(while_doing("validate"))?;
        let extra = v.extra_columns().to_vec();
        v.write_outcome(&mut json, full == 1).map_err(while_checking("validate", &extra))?;
        Ok(c_string(json).map_err(while_doing("validate"))?.into_raw())
    })
}

#[no_mangle]
pub unsafe extern "C" fn scanio_outcome_free(result: *mut c_char) {
    if !result.is_null() {
        drop(CString::from_raw(result));
    }
}

// ---- Batches ----

pub struct Batch {
    json: Vec<u8>,
}

/// `null_handle` is the message when `source` is null.
unsafe fn next_batch<T>(
    source: *mut T,
    null_handle: &str,
    out: *mut *mut Batch,
    read: impl FnOnce(&mut T) -> Result<Option<Vec<u8>>, String>,
) -> c_int {
    guard(-1, || {
        put(out, ptr::null_mut());
        let source = handle(source, null_handle)?;
        let out = handle(out, "batch output")?;
        let Some(json) = read(source)? else { return Ok(0) };
        *out = Box::into_raw(Box::new(Batch { json }));
        Ok(1)
    })
}

#[no_mangle]
pub unsafe extern "C" fn scanio_next_batch(scanner: *mut Scanner, max_rows: usize, target_bytes: usize, out: *mut *mut Batch) -> c_int {
    let options = core::BatchOptions { max_rows, target_bytes };
    next_batch(scanner, "scanner", out, |s| core::read_rows(&mut s.query, options).map_err(while_doing("batch")))
}

#[no_mangle]
pub unsafe extern "C" fn scanio_validator_next_batch(v: *mut CValidator, max_rows: usize, target_bytes: usize, out: *mut *mut Batch) -> c_int {
    let options = core::BatchOptions { max_rows, target_bytes };
    next_batch(v, "validator", out, |v| {
        core::read_validated_rows(&mut v.validator, options).map_err(while_checking("batch", v.validator.extra_columns()))
    })
}

#[no_mangle]
pub unsafe extern "C" fn scanio_batch_json(batch: *const Batch, out_len: *mut usize) -> *const c_char {
    let batch = batch.as_ref();
    put(out_len, batch.map_or(0, |b| b.json.len()));
    batch.map_or(ptr::null(), |b| b.json.as_ptr().cast())
}

#[no_mangle]
pub unsafe extern "C" fn scanio_batch_free(batch: *mut Batch) {
    close(batch);
}
