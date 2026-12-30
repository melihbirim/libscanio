//! `scanio <file>`: filter, project, count, group and validate from a shell.
//!
//! Exit codes: 0 success, 1 the data could not be read or did not validate,
//! 2 the request was wrong.

mod args;

use std::ffi::OsString;
use std::io::{self, Read, Write};
use std::process::ExitCode;

use args::{Args, OutputFormat, ValidateOutput, USAGE};
use scanio_core::csv::write_field;
use scanio_core::memory::{reserve_csv, reserve_json};
use scanio_core::{
    describe_error, last_column, parallel, parse_where, path_from_bytes, write_float, write_integer, write_json_string,
    Aggregate, ColumnNames, Error, Query, QueryOptions, Row, Validator,
};

const MAX_SCHEMA_BYTES: u64 = 4 * 1024 * 1024;

/// What to print to stderr, and the exit code.
struct Failure {
    message: Vec<u8>,
    code: u8,
}

fn fail(code: u8, message: impl Into<Vec<u8>>) -> Failure {
    Failure { message: [b"scanio: ", &message.into()[..], b"\n"].concat(), code }
}

/// `cannot open <path>: <error>`
fn fail_path(code: u8, what: &str, path: &[u8], e: Error) -> Failure {
    fail(code, [what.as_bytes(), b" ", path, b": ", e.name().as_bytes()].concat())
}

/// Buffered standard output.
struct Output {
    pending: Vec<u8>,
}

impl Output {
    const BUFFER: usize = 64 * 1024;

    fn new() -> Output {
        Output { pending: Vec::with_capacity(Self::BUFFER) }
    }

    fn flush_if_full(&mut self) -> Result<(), Failure> {
        if self.pending.len() >= Self::BUFFER { self.flush() } else { Ok(()) }
    }

    fn flush(&mut self) -> Result<(), Failure> {
        let mut stdout = io::stdout().lock();
        stdout
            .write_all(&self.pending)
            .and_then(|()| stdout.flush())
            .map_err(|_| Failure { message: b"error: WriteFailed\n".to_vec(), code: 1 })?;
        self.pending.clear();
        Ok(())
    }

    /// `names` are the keys for NDJSON.
    fn row(&mut self, row: Row<'_>, names: &[&[u8]], format: OutputFormat) -> Result<(), Failure> {
        let out = &mut self.pending;
        let full = |e: Error| fail(1, format!("scan failed: {e}"));
        match format {
            OutputFormat::Csv => {
                reserve_csv(out, row.iter()).map_err(full)?;
                for (i, field) in row.iter().enumerate() {
                    if i > 0 {
                        out.push(b',');
                    }
                    write_field(out, field, b',');
                }
            }
            OutputFormat::Ndjson => {
                reserve_json(out, row.iter(), 0).map_err(full)?;
                out.push(b'{');
                for (i, field) in row.iter().enumerate() {
                    if i > 0 {
                        out.push(b',');
                    }
                    match names.get(i) {
                        Some(name) => write_json_string(out, name),
                        None => out.extend(format!("\"col{i}\"").bytes()),
                    }
                    out.push(b':');
                    write_json_string(out, field);
                }
                out.push(b'}');
            }
        }
        out.push(b'\n');
        self.flush_if_full()
    }
}

fn main() -> ExitCode {
    let argv: Vec<OsString> = std::env::args_os().skip(1).collect();
    let result = match args::parse(argv.iter().map(|a| a.as_encoded_bytes())) {
        Ok(None) => Err(Failure { message: USAGE.into(), code: 0 }),
        Ok(Some(a)) => run(&a),
        Err(e) => Err(Failure { message: format!("scanio: {e:?}\n\n{USAGE}").into(), code: 2 }),
    };
    match result {
        Ok(code) => ExitCode::from(code),
        Err(f) => {
            // Nothing useful is left to do if stderr is gone too.
            let _ = io::stderr().write_all(&f.message);
            ExitCode::from(f.code)
        }
    }
}

fn open(args: &Args, options: QueryOptions) -> Result<Query, Failure> {
    path_from_bytes(args.path)
        .and_then(|p| Query::open(p, options))
        .map_err(|e| fail_path(1, "cannot open", args.path, e))
}

/// A column that no record has is a wrong request, although it takes a whole scan
/// to find out.
fn fail_scan(what: &str, e: Error, extra: &[Vec<u8>]) -> Failure {
    fail(if e == Error::UnknownColumn { 2 } else { 1 }, format!("{what} failed: {}", describe_error(e, extra)))
}

fn run(args: &Args) -> Result<u8, Failure> {
    if let Some(schema) = args.validate {
        return validate(args, schema);
    }
    // Column names are needed before the options that use them can be built.
    let mut names = path_from_bytes(args.path)
        .and_then(ColumnNames::open)
        .map_err(|e| fail_path(1, "cannot open", args.path, e))?;
    let predicates = parse_where(&mut names, args.predicates.unwrap_or_default())
        .map_err(|e| fail(2, format!("bad --where: {e}")))?;
    let mut options = QueryOptions { predicates, negate: args.negate, limit: args.limit, ..Default::default() };

    if let Some((group, agg)) = args.group_by {
        return grouped(args, names, group, agg, options);
    }
    let mut out = Output::new();
    if args.count_only {
        options.extra_columns = names.extra();
        let n = path_from_bytes(args.path)
            .and_then(|p| parallel::count_rows_where(p, &options, 0))
            .map_err(|e| fail_scan("scan", e, &options.extra_columns))?;
        write_integer(&mut out.pending, n as u64);
        out.pending.push(b'\n');
        out.flush()?;
        return Ok(0);
    }

    if let Some(list) = args.columns {
        let columns = list
            .split(|&c| c == b',')
            .map(|name| names.resolve(trim(name)))
            .collect::<Result<Vec<_>, _>>()
            .map_err(|e| fail(2, format!("bad --columns: {e}")))?;
        options.stop_after_column = last_column(&options.predicates, columns.iter().copied());
        options.columns = Some(columns);
    }
    options.extra_columns = names.extra();
    let mut q = open(args, options)?;
    let names: Vec<Vec<u8>> = q.names().into_iter().map(<[u8]>::to_vec).collect();
    let names: Vec<&[u8]> = names.iter().map(Vec::as_slice).collect();
    while q.advance().map_err(|e| fail_scan("scan", e, q.extra_columns()))? {
        out.row(q.row(), &names, args.format)?;
    }
    out.flush()?;
    Ok(0)
}

/// Without spaces and tabs around it.
fn trim(s: &[u8]) -> &[u8] {
    let blank = |c: &u8| matches!(c, b' ' | b'\t');
    let start = s.iter().position(|c| !blank(c)).unwrap_or(s.len());
    let end = s.iter().rposition(|c| !blank(c)).map_or(start, |i| i + 1);
    &s[start..end]
}

fn grouped(args: &Args, mut names: ColumnNames, group: &[u8], agg: &[u8], mut options: QueryOptions) -> Result<u8, Failure> {
    let mut column = |flag: &str, name: &[u8]| {
        names.resolve(name).map_err(|_| fail(2, [b"unknown ", flag.as_bytes(), b" column: ", name].concat()))
    };
    let (group_column, agg_column) = (column("--group-by", group)?, column("--agg", agg)?);
    options.extra_columns = names.extra();
    let mut groups = path_from_bytes(args.path)
        .and_then(|p| parallel::group_by(p, &options, group_column, agg_column, 0))
        .map_err(|e| fail_scan("group-by", e, &options.extra_columns))?
        .into_entries();
    groups.sort_unstable_by(|a, b| a.0.cmp(&b.0));

    let mut out = Output::new();
    if args.format == OutputFormat::Csv {
        out.pending.extend([group, b",count,sum,min,max,avg\n"].concat());
    }
    for (key, a) in &groups {
        let line = &mut out.pending;
        match args.format {
            OutputFormat::Csv => {
                write_field(line, key, b',');
                write_aggregate(line, a, [","; 5]);
            }
            OutputFormat::Ndjson => {
                line.push(b'{');
                write_json_string(line, group);
                line.push(b':');
                write_json_string(line, key);
                write_aggregate(line, a, [",\"count\":", ",\"sum\":", ",\"min\":", ",\"max\":", ",\"avg\":"]);
                line.push(b'}');
            }
        }
        line.push(b'\n');
        out.flush_if_full()?;
    }
    out.flush()?;
    Ok(0)
}

/// Each value after its label.
fn write_aggregate(out: &mut Vec<u8>, a: &Aggregate, labels: [&str; 5]) {
    out.extend(labels[0].bytes());
    write_integer(out, a.count as u64);
    let values = [a.sum, a.min.unwrap_or(0.0), a.max.unwrap_or(0.0), a.avg().unwrap_or(0.0)];
    for (label, v) in labels[1..].iter().zip(values) {
        out.extend(label.bytes());
        write_float(out, v);
    }
}

fn read_schema(path: &[u8]) -> Result<Vec<u8>, Error> {
    let mut text = Vec::new();
    std::fs::File::open(path_from_bytes(path)?)?.take(MAX_SCHEMA_BYTES + 1).read_to_end(&mut text)?;
    if text.len() as u64 > MAX_SCHEMA_BYTES {
        return Err(Error::FileTooBig);
    }
    Ok(text)
}

fn validate(args: &Args, schema_path: &[u8]) -> Result<u8, Failure> {
    let schema = read_schema(schema_path).map_err(|e| fail_path(2, "cannot read schema", schema_path, e))?;
    let mut v = path_from_bytes(args.path).and_then(|p| Validator::open(p, &schema)).map_err(|e| {
        let code = if matches!(e, Error::BadSchema | Error::UnknownColumn) { 2 } else { 1 };
        fail_path(code, "cannot validate", args.path, e)
    })?;
    let extra = v.extra_columns().to_vec();
    let failed = |e: Error| fail_scan("validate", e, &extra);
    let mut out = Output::new();

    if args.validate_output == ValidateOutput::Report {
        let max_errors = match args.max_errors {
            None => 100,
            Some(0) => usize::MAX,
            Some(n) => n,
        };
        let report = v.report(max_errors).map_err(failed)?;
        report.write_json(&mut out.pending).map_err(failed)?;
        out.pending.push(b'\n');
        out.flush()?;
        return Ok((report.rows_invalid > 0) as u8);
    }

    let want_valid = args.validate_output == ValidateOutput::Valid;
    let header = v.header().to_vec();
    let names: Vec<&[u8]> = header.iter().map(Vec::as_slice).collect();
    while v.advance().map_err(failed)? {
        if v.errors().is_empty() == want_valid {
            out.row(v.row(), &names, args.format)?;
        }
    }
    out.flush()?;
    Ok(0)
}
