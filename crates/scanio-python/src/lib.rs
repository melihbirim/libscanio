//! What `python/libscanio/_native.c` and `_api.c` call.
//!
//! The C files own everything about Python objects; this file only knows
//! bytes. Rows are handed over through a callback, as slices that are valid
//! during the call.
//!
//! # Safety
//!
//! The only caller is the extension. It passes valid pointers with their
//! lengths, 256-byte error buffers, and handles it has not closed.
#![allow(clippy::missing_safety_doc)]

use std::ffi::{c_char, c_int, c_void};
use std::panic::{catch_unwind, AssertUnwindSafe};
use std::path::PathBuf;
use std::{ptr, slice};

use scanio_core as core;
use scanio_core::memory;
use scanio_core::{
    parallel, path_from_bytes, Aggregate, Error, ErrorKind, Format, Groups, Json, Op, Predicate, Query, QueryOptions,
    Result, RowError, Validator,
};

#[repr(C)]
#[derive(Clone, Copy)]
pub struct Slice {
    ptr: *const u8,
    len: usize,
}

impl From<&[u8]> for Slice {
    fn from(s: &[u8]) -> Slice {
        Slice { ptr: s.as_ptr(), len: s.len() }
    }
}

const ERROR_BUFFER: usize = 256;

unsafe fn bytes<'a>(p: *const c_char, len: usize) -> &'a [u8] {
    if len == 0 { &[] } else { slice::from_raw_parts(p.cast(), len) }
}

/// Runs `f`. An error or a panic is written to `error` and `failed` returned.
unsafe fn guard<T>(failed: T, error: *mut c_char, size: usize, f: impl FnOnce() -> Result<T>) -> T {
    guard_named(failed, error, size, &[], f)
}

/// Like [`guard`], for a scan with extra columns: if one of them is in no record,
/// the message has their names.
unsafe fn guard_named<T>(failed: T, error: *mut c_char, size: usize, extra: &[Vec<u8>], f: impl FnOnce() -> Result<T>) -> T {
    let mut message = match catch_unwind(AssertUnwindSafe(f)) {
        Ok(Ok(v)) => return v,
        Ok(Err(e)) => core::describe_error(e, extra),
        Err(_) => "InternalError".to_owned(),
    };
    while message.len() >= size {
        message.pop();
    }
    ptr::copy_nonoverlapping(message.as_ptr(), error.cast(), message.len());
    error.add(message.len()).write(0);
    failed
}

unsafe fn close<T>(p: *mut T) {
    if !p.is_null() {
        drop(Box::from_raw(p));
    }
}

fn boxed<T>(v: T) -> *mut T {
    Box::into_raw(Box::new(v))
}

// ---- validate_csv and friends: only the invalid rows ----

#[repr(C)]
pub struct InvalidValue {
    column: usize,
    name: Slice,
    rule: Slice,
    value: Slice,
}

type EmitInvalid = extern "C" fn(*mut c_void, *const Slice, usize, *const InvalidValue, usize) -> c_int;
type Poll = extern "C" fn(*mut c_void) -> c_int;

/// 1 valid, 0 invalid, -1 error, -2 the callback failed.
#[no_mangle]
pub unsafe extern "C" fn scanio_python_validate(
    input: *const c_char,
    input_len: usize,
    schema: *const c_char,
    schema_len: usize,
    format: c_int,
    full: c_int,
    context: *mut c_void,
    emit: EmitInvalid,
    poll: Poll,
    error: *mut c_char,
    error_len: usize,
) -> c_int {
    let mut v = None;
    let opened = guard(-1, error, error_len, || {
        let (input, schema) = (bytes(input, input_len), bytes(schema, schema_len));
        v = Some(match format {
            0 => Validator::open(path_from_bytes(input)?, schema)?,
            1 => Validator::from_bytes(memory::copy(input)?, Format::Csv, schema)?,
            _ => Validator::from_bytes(memory::copy(input)?, Format::Ndjson, schema)?,
        });
        Ok(0)
    });
    let Some(mut v) = v else { return opened };
    let extra = v.extra_columns().to_vec();
    guard_named(-1, error, error_len, &extra, || {
        v.check_header_utf8()?;
        let header = v.header().to_vec();
        let mut interrupted = false;
        let options = core::CheckOptions {
            keep_errors: if full == 0 { 0 } else { usize::MAX },
            utf8: true,
            stop_at_invalid: full == 0,
            ..Default::default()
        };
        v.check_all(options, |run| {
            // Lets Python handle Ctrl-C.
            interrupted = poll(context) != 0;
            for invalid in &run.invalid {
                if interrupted {
                    break;
                }
                let mut fields = memory::with_room(invalid.row.len())?;
                fields.extend(invalid.row.iter().map(Slice::from));
                let errors = invalid.errors.iter().map(|e| InvalidValue {
                    column: e.column.unwrap_or(usize::MAX),
                    name: e.column_name(&header).into(),
                    rule: e.kind.name().as_bytes().into(),
                    value: invalid.value(e).into(),
                });
                let errors = memory::collect(errors)?;
                interrupted = emit(context, fields.as_ptr(), fields.len(), errors.as_ptr(), errors.len()) != 0;
            }
            Ok(!interrupted && (full != 0 || run.rows_invalid == 0))
        })?;
        if interrupted {
            return Ok(-2);
        }
        Ok((v.rows_invalid() == 0) as c_int)
    })
}

#[no_mangle]
pub extern "C" fn scanio_python_build_mode() -> *const c_char {
    core::BUILD_MODE.as_ptr()
}

// ---- Everything else ----

#[repr(C)]
pub struct Failure {
    column: usize,
    name: Slice,
    rule: Slice,
    value: Slice,
    row: u64,
}

impl Failure {
    fn new(row: u64, e: &RowError, header: &[Vec<u8>], value: &[u8]) -> Failure {
        Failure {
            column: e.column.unwrap_or(usize::MAX),
            name: e.column_name(header).into(),
            rule: e.kind.name().as_bytes().into(),
            value: value.into(),
            row,
        }
    }
}

/// Fields, errors, row number, sort key and what to build from them.
type Emit = extern "C" fn(*mut c_void, *const Slice, usize, *const Failure, usize, u64, f64, c_int) -> c_int;

const ROW: c_int = 0;
const VALIDATED_ROW: c_int = 1;
const KEYED_ROW: c_int = 2;
const ERRORS: c_int = 3;

/// Hands rows to the callback, reusing its buffers.
struct Emitter {
    context: *mut c_void,
    emit: Emit,
    fields: Vec<Slice>,
}

impl Emitter {
    fn new(context: *mut c_void, emit: Emit) -> Emitter {
        Emitter { context, emit, fields: Vec::new() }
    }

    fn send<'a>(&mut self, fields: impl ExactSizeIterator<Item = &'a [u8]>, errors: &[Failure], number: u64, key: f64, kind: c_int) -> Result<()> {
        self.fields.clear();
        memory::reserve(&mut self.fields, fields.len())?;
        self.fields.extend(fields.map(Slice::from));
        let failed = (self.emit)(
            self.context,
            self.fields.as_ptr(),
            self.fields.len(),
            errors.as_ptr(),
            errors.len(),
            number,
            key,
            kind,
        );
        if failed != 0 { Err(Error::CallbackFailed) } else { Ok(()) }
    }
}

/// `{"columns":[0],"where":[{"column":0,"op":0,"value":"x"}],"limit":1,"max_column":2,"negate":false}`
fn parse_options(text: &[u8]) -> Result<QueryOptions> {
    let mut o = QueryOptions::default();
    for (key, value) in Json::parse(text)?.as_object()? {
        match key.as_str() {
            "negate" => o.negate = value.as_bool()?,
            "where" => o.predicates = value.as_array()?.iter().map(parse_predicate).collect::<Result<_>>()?,
            "columns" | "limit" | "max_column" if value.is_null() => {}
            "columns" => o.columns = Some(value.as_array()?.iter().map(Json::as_usize).collect::<Result<_>>()?),
            "limit" => o.limit = Some(value.as_usize()?),
            "extra_columns" => {
                let names = value.as_array()?.iter().map(|n| Ok(n.as_str()?.as_bytes().to_vec()));
                o.extra_columns = names.collect::<Result<_>>()?;
            }
            "max_column" => o.stop_after_column = Some(value.as_usize()?),
            _ => return Err(Error::UnknownField),
        }
    }
    Ok(o)
}

fn parse_predicate(json: &Json) -> Result<Predicate> {
    let (mut column, mut op, mut value, mut values) = (None, None, "", Vec::new());
    for (key, v) in json.as_object()? {
        match key.as_str() {
            "column" => column = Some(v.as_usize()?),
            "op" => op = Some(v.as_usize()?),
            "value" => value = v.as_str()?,
            "values" => values = v.as_array()?.iter().map(Json::as_str).collect::<Result<_>>()?,
            _ => return Err(Error::UnknownField),
        }
    }
    let column = column.ok_or(Error::MissingField)?;
    let op = match op.ok_or(Error::MissingField)? {
        0 => Op::Eq,
        1 => Op::Neq,
        2 => Op::Gt,
        3 => Op::Gte,
        4 => Op::Lt,
        5 => Op::Lte,
        6 => return Ok(Predicate::is_in(column, values)),
        _ => return Err(Error::BadPredicate),
    };
    Ok(Predicate::new(column, op, value))
}

pub struct QueryHandle {
    query: Query,
    path: PathBuf,
    options: QueryOptions,
}

#[no_mangle]
pub unsafe extern "C" fn py_query_open(path: *const c_char, n: usize, options: *const c_char, m: usize, error: *mut c_char) -> *mut QueryHandle {
    guard(ptr::null_mut(), error, ERROR_BUFFER, || {
        let options = parse_options(bytes(options, m))?;
        let path = path_from_bytes(bytes(path, n))?;
        let query = Query::open(&path, options.clone())?;
        let columns = query.columns().unwrap_or_default().iter().copied();
        if core::last_column(&options.predicates, columns).is_some_and(|c| c >= query.header().len()) {
            return Err(Error::UnknownColumn);
        }
        Ok(boxed(QueryHandle { query, path, options }))
    })
}

#[no_mangle]
pub unsafe extern "C" fn py_query_close(q: *mut QueryHandle) {
    close(q);
}

#[no_mangle]
pub unsafe extern "C" fn py_query_ncols(q: *mut QueryHandle) -> usize {
    (*q).query.names().len()
}

#[no_mangle]
pub unsafe extern "C" fn py_query_name(q: *mut QueryHandle, i: usize) -> Slice {
    (*q).query.names().get(i).copied().unwrap_or_default().into()
}

/// The size of `s` as JSON text. Batches are cut by this, so that they hold the
/// same rows as the JSON batches of the C ABI.
fn string_size(s: &[u8]) -> usize {
    let size = |c: &u8| match c {
        b'"' | b'\\' | b'\n' | b'\r' | b'\t' | 8 | 12 => 2,
        0..=31 => 6,
        _ => 1,
    };
    2 + s.iter().map(size).sum::<usize>()
}

fn digits(n: u64) -> usize {
    n.checked_ilog10().unwrap_or(0) as usize + 1
}

fn fields_size<'a>(fields: impl ExactSizeIterator<Item = &'a [u8]>) -> usize {
    2 + fields.len().saturating_sub(1) + fields.map(string_size).sum::<usize>()
}

fn errors_size(v: &Validator) -> usize {
    let one = |e: &RowError| {
        r#"{"row":,"column":,"column_name":,"rule":,"value":}"#.len()
            + digits(v.row_number())
            + e.column.map_or(4, |c| digits(c as u64))
            + string_size(e.column_name(v.header()))
            + string_size(e.kind.name().as_bytes())
            + string_size(e.value(v.row()))
    };
    2 + v.errors().len().saturating_sub(1) + v.errors().iter().map(one).sum::<usize>()
}

/// 1 there may be more rows, 0 that was the last batch, -1 error.
#[no_mangle]
pub unsafe extern "C" fn py_query_next(q: *mut QueryHandle, max_rows: usize, target: usize, context: *mut c_void, emit: Emit, error: *mut c_char) -> c_int {
    let QueryHandle { query: q, options, .. } = &mut *q;
    guard_named(-1, error, ERROR_BUFFER, &options.extra_columns, || {
        let mut out = Emitter::new(context, emit);
        let mut size = 1;
        for i in 0..max_rows {
            if !q.advance()? {
                return Ok(0);
            }
            let row = q.row();
            out.send(row.iter(), &[], 0, 0.0, ROW)?;
            size += (i > 0) as usize + fields_size(row.iter());
            if size >= target {
                break;
            }
        }
        Ok(1)
    })
}

#[no_mangle]
pub unsafe extern "C" fn py_count_rows_parallel(path: *const c_char, n: usize, out: *mut u64, error: *mut c_char) -> c_int {
    guard(-1, error, ERROR_BUFFER, || {
        *out = parallel::count_rows(path_from_bytes(bytes(path, n))?, 0)? as u64;
        Ok(0)
    })
}

#[no_mangle]
pub unsafe extern "C" fn py_count_rows_where_parallel(path: *const c_char, n: usize, options: *const c_char, m: usize, out: *mut u64, error: *mut c_char) -> c_int {
    let mut o = QueryOptions::default();
    let parsed = guard(-1, error, ERROR_BUFFER, || {
        o = parse_options(bytes(options, m))?;
        Ok(0)
    });
    if parsed != 0 {
        return parsed;
    }
    guard_named(-1, error, ERROR_BUFFER, &o.extra_columns, || {
        *out = parallel::count_rows_where(path_from_bytes(bytes(path, n))?, &o, 0)? as u64;
        Ok(0)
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

impl From<&Aggregate> for CAggregate {
    fn from(a: &Aggregate) -> CAggregate {
        CAggregate {
            count: a.count as u64,
            sum: a.sum,
            min: a.min.unwrap_or(0.0),
            max: a.max.unwrap_or(0.0),
            avg: a.avg().unwrap_or(0.0),
            has_values: (a.count > 0) as c_int,
        }
    }
}

fn check_column(q: &Query, column: usize) -> Result<()> {
    if column < q.header().len() { Ok(()) } else { Err(Error::UnknownColumn) }
}

#[no_mangle]
pub unsafe extern "C" fn py_query_aggregate(q: *mut QueryHandle, column: usize, out: *mut CAggregate, error: *mut c_char) -> c_int {
    let QueryHandle { query: q, options, path } = &mut *q;
    guard_named(-1, error, ERROR_BUFFER, &options.extra_columns, || {
        check_column(q, column)?;
        *out = (&parallel::aggregate(path, options, column, 0)?).into();
        Ok(0)
    })
}

#[no_mangle]
pub unsafe extern "C" fn py_group_by(q: *mut QueryHandle, group_column: usize, agg_column: usize, error: *mut c_char) -> *mut Groups {
    let QueryHandle { query: q, options, path } = &mut *q;
    guard_named(ptr::null_mut(), error, ERROR_BUFFER, &options.extra_columns, || {
        check_column(q, group_column)?;
        check_column(q, agg_column)?;
        Ok(boxed(parallel::group_by(path, options, group_column, agg_column, 0)?))
    })
}

#[no_mangle]
pub unsafe extern "C" fn py_group_by_parallel(path: *const c_char, n: usize, group_column: usize, agg_column: usize, error: *mut c_char) -> *mut Groups {
    guard(ptr::null_mut(), error, ERROR_BUFFER, || {
        Ok(boxed(parallel::group_by(path_from_bytes(bytes(path, n))?, &QueryOptions::default(), group_column, agg_column, 0)?))
    })
}

#[no_mangle]
pub unsafe extern "C" fn py_group_by_count(g: *mut Groups) -> usize {
    (*g).entries().len()
}

#[no_mangle]
pub unsafe extern "C" fn py_group_by_key(g: *mut Groups, i: usize) -> Slice {
    let groups: &Groups = &*g;
    groups.entries().get(i).map_or(&[][..], |(key, _)| key).into()
}

#[no_mangle]
pub unsafe extern "C" fn py_group_by_agg(g: *mut Groups, i: usize, out: *mut CAggregate) {
    let groups: &Groups = &*g;
    if let Some((_, a)) = groups.entries().get(i) {
        out.write(a.into());
    }
}

#[no_mangle]
pub unsafe extern "C" fn py_group_by_close(g: *mut Groups) {
    close(g);
}

/// With `top` the best `k` rows and their keys, otherwise all rows.
#[no_mangle]
pub unsafe extern "C" fn py_query_sort(q: *mut QueryHandle, column: usize, k: usize, descending: c_int, top: c_int, context: *mut c_void, emit: Emit, error: *mut c_char) -> c_int {
    let QueryHandle { query: q, options, path } = &mut *q;
    guard_named(-1, error, ERROR_BUFFER, &options.extra_columns, || {
        check_column(q, column)?;
        let mut out = Emitter::new(context, emit);
        if top != 0 {
            for (key, row) in parallel::top_k(path, options, column, k, descending != 0, 0)? {
                out.send(row.iter(), &[], 0, key, KEYED_ROW)?;
            }
        } else {
            for row in parallel::order_by(path, options, column, descending != 0, 0)? {
                out.send(row.iter(), &[], 0, 0.0, ROW)?;
            }
        }
        Ok(0)
    })
}

#[no_mangle]
pub unsafe extern "C" fn py_columnar(q: *mut QueryHandle, error: *mut c_char) -> *mut parallel::Columns {
    let q = &*q;
    guard_named(ptr::null_mut(), error, ERROR_BUFFER, &q.options.extra_columns, || {
        let columns = parallel::scan_columns(&q.path, &q.options, 0)?;
        // The caller reads the rows in batches then, which keep their length.
        if columns.ragged { Err(Error::RaggedRows) } else { Ok(boxed(columns)) }
    })
}

#[no_mangle]
pub unsafe extern "C" fn py_columnar_close(c: *mut parallel::Columns) {
    close(c);
}

#[no_mangle]
pub unsafe extern "C" fn py_columnar_nrows(c: *mut parallel::Columns) -> usize {
    (*c).n_rows
}

#[no_mangle]
pub unsafe extern "C" fn py_columnar_ncols(c: *mut parallel::Columns) -> usize {
    (*c).columns.len()
}

#[no_mangle]
pub unsafe extern "C" fn py_columnar_data(c: *mut parallel::Columns, column: usize) -> Slice {
    let c: &parallel::Columns = &*c;
    c.columns[column].data.as_slice().into()
}

/// The offsets as bytes.
#[no_mangle]
pub unsafe extern "C" fn py_columnar_offsets(c: *mut parallel::Columns, column: usize) -> Slice {
    let c: &parallel::Columns = &*c;
    let offsets = &c.columns[column].offsets;
    Slice { ptr: offsets.as_ptr().cast(), len: size_of_val(offsets.as_slice()) }
}

// ---- Validator ----

#[no_mangle]
pub unsafe extern "C" fn py_validator_open(path: *const c_char, n: usize, schema: *const c_char, m: usize, error: *mut c_char) -> *mut Validator {
    guard(ptr::null_mut(), error, ERROR_BUFFER, || {
        Ok(boxed(Validator::open(path_from_bytes(bytes(path, n))?, bytes(schema, m))?))
    })
}

#[no_mangle]
pub unsafe extern "C" fn py_validator_close(v: *mut Validator) {
    close(v);
}

#[no_mangle]
pub unsafe extern "C" fn py_validator_ncols(v: *mut Validator) -> usize {
    (*v).header().len()
}

#[no_mangle]
pub unsafe extern "C" fn py_validator_name(v: *mut Validator, i: usize) -> Slice {
    let v: &Validator = &*v;
    v.header().get(i).map_or(&[][..], Vec::as_slice).into()
}

/// Like [`py_query_next`], for checked rows.
#[no_mangle]
pub unsafe extern "C" fn py_validator_next(v: *mut Validator, max_rows: usize, target: usize, context: *mut c_void, emit: Emit, error: *mut c_char) -> c_int {
    let v = &mut *v;
    let extra = v.extra_columns().to_vec();
    guard_named(-1, error, ERROR_BUFFER, &extra, || {
        let mut out = Emitter::new(context, emit);
        let mut size = 1;
        for i in 0..max_rows {
            if !v.advance_utf8()? {
                return Ok(0);
            }
            let (row, number) = (v.row(), v.row_number());
            let errors = memory::collect(v.errors().iter().map(|e| Failure::new(number, e, v.header(), e.value(row))))?;
            out.send(row.iter(), &errors, number, 0.0, VALIDATED_ROW)?;
            size += (i > 0) as usize + r#"{"number":,"values":}"#.len() + digits(number) + fields_size(row.iter());
            if !errors.is_empty() {
                size += r#","errors":"#.len() + errors_size(v);
            }
            if size >= target {
                break;
            }
        }
        Ok(1)
    })
}

#[repr(C)]
pub struct ReportStats {
    total: u64,
    valid: u64,
    invalid: u64,
    errors: u64,
    truncated: c_int,
    counts: [u64; ErrorKind::ALL.len()],
}

#[no_mangle]
pub unsafe extern "C" fn py_validator_report(v: *mut Validator, max_errors: usize, out: *mut ReportStats, context: *mut c_void, emit: Emit, error: *mut c_char) -> c_int {
    let v = &mut *v;
    let extra = v.extra_columns().to_vec();
    guard_named(-1, error, ERROR_BUFFER, &extra, || {
        let r = v.report(if max_errors == 0 { 100 } else { max_errors })?;
        out.write(ReportStats {
            total: r.rows_total(),
            valid: r.rows_valid,
            invalid: r.rows_invalid,
            errors: r.errors_total,
            truncated: r.truncated() as c_int,
            counts: r.counts,
        });
        let errors = memory::collect(r.errors.iter().map(|e| Failure::new(e.row, &e.error, &r.header, &e.value)))?;
        Emitter::new(context, emit).send([].into_iter(), &errors, 0, 0.0, ERRORS)?;
        Ok(0)
    })
}

#[repr(C)]
pub struct ImportStats {
    rows_total: u64,
    rows_valid: u64,
    rows_invalid: u64,
    errors_total: u64,
}

#[no_mangle]
pub unsafe extern "C" fn py_import(
    path: *const c_char,
    path_len: usize,
    schema: *const c_char,
    schema_len: usize,
    accepted: *const c_char,
    accepted_len: usize,
    rejected: *const c_char,
    rejected_len: usize,
    out: *mut ImportStats,
    error: *mut c_char,
) -> c_int {
    let mut v = None;
    let opened = guard(-1, error, ERROR_BUFFER, || {
        v = Some(Validator::open(path_from_bytes(bytes(path, path_len))?, bytes(schema, schema_len))?);
        Ok(0)
    });
    let Some(mut v) = v else { return opened };
    let extra = v.extra_columns().to_vec();
    guard_named(-1, error, ERROR_BUFFER, &extra, || {
        let s = core::write_to_files(
            &mut v,
            &path_from_bytes(bytes(accepted, accepted_len))?,
            &path_from_bytes(bytes(rejected, rejected_len))?,
        )?;
        out.write(ImportStats {
            rows_total: s.rows_total,
            rows_valid: s.rows_valid,
            rows_invalid: s.rows_invalid,
            errors_total: s.errors_total,
        });
        Ok(0)
    })
}
