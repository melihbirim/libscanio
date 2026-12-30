//! `scanio <file>`: filter, project, count, group, summarise and validate from a
//! shell.
//!
//! Exit codes: 0 success, 1 the data could not be read or did not validate,
//! 2 the request was wrong.

mod args;
mod output;

use std::ffi::OsString;
use std::fs::File;
use std::io::{self, Cursor, IsTerminal, Read, Write};
use std::path::PathBuf;
use std::process::ExitCode;

use args::{Args, Command, OutputFormat, ValidateOutput, USAGE};
use output::Output;
use scanio_core::{
    describe_error, last_column, parallel, parse_where, path_from_bytes, sample_columns, write_float, write_integer,
    ColumnNames, Error, Format, OwnedRow, Query, QueryOptions, Validator,
};

const MAX_SCHEMA_BYTES: u64 = 4 * 1024 * 1024;
/// `stats` looks for JSON columns in this much of the start.
const SAMPLE_BYTES: u64 = 1024 * 1024;
const TOP_ROWS: usize = 10;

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

/// A column that no record has is a wrong request, although it takes a whole scan
/// to find out.
fn fail_scan(what: &str, e: Error, extra: &[Vec<u8>]) -> Failure {
    fail(if e == Error::UnknownColumn { 2 } else { 1 }, format!("{what} failed: {}", describe_error(e, extra)))
}

/// For a person, next to the output.
fn note(text: &str) {
    let _ = writeln!(io::stderr(), "scanio: {text}");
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

/// The file or pipe, open and with its column names.
struct Input {
    source: Source,
    format: Format,
    names: ColumnNames,
    /// The first part of it, for `stats`.
    start: Vec<u8>,
}

enum Source {
    /// Can be read on every core.
    File(PathBuf),
    /// Can be read once.
    Pipe(Box<Query>),
}

impl Input {
    fn open(args: &Args) -> Result<Input, Failure> {
        Self::try_open(args).map_err(|e| fail_path(1, "cannot open", args.path, e))
    }

    fn try_open(args: &Args) -> Result<Input, Error> {
        let mut start = Vec::new();
        let samples = args.command == Command::Stats;
        let query;
        let source;
        if args.path == b"-" {
            let mut stdin: Box<dyn Read + Send> = Box::new(io::stdin());
            if samples {
                stdin.by_ref().take(SAMPLE_BYTES).read_to_end(&mut start)?;
                stdin = Box::new(Cursor::new(start.clone()).chain(stdin));
            }
            query = Query::from_stream(stdin, args.from)?;
            source = None;
        } else {
            let path = path_from_bytes(args.path)?;
            query = Query::open(&path, QueryOptions { format: args.from, ..Default::default() })?;
            if samples && query.format() == Format::Ndjson {
                File::open(&path)?.take(SAMPLE_BYTES).read_to_end(&mut start)?;
            }
            source = Some(path);
        }
        let format = query.format();
        let names = ColumnNames::new(query.header().to_vec(), format);
        let source = source.map_or_else(|| Source::Pipe(Box::new(query)), Source::File);
        Ok(Input { source, format, names, start })
    }

    /// The columns of a comma-separated list.
    fn columns(&mut self, list: &[u8]) -> Result<Vec<usize>, Failure> {
        list.split(|&c| c == b',')
            .map(|name| self.names.resolve(trim(name)))
            .collect::<Result<_, _>>()
            .map_err(|e| fail(2, format!("bad --columns: {e}")))
    }

    fn column(&mut self, what: &str, name: &[u8]) -> Result<usize, Failure> {
        self.names.resolve(name).map_err(|_| fail(2, [b"unknown ", what.as_bytes(), b": ", name].concat()))
    }

    /// The name of a column that is in the header or was resolved.
    fn name(&self, column: usize) -> Vec<u8> {
        let header = self.names.header();
        header.get(column).cloned().or_else(|| self.names.extra().into_iter().nth(column - header.len())).unwrap_or_default()
    }

    /// Runs `on_file` with every core, or `on_query` on this thread.
    fn read<T>(
        self,
        what: &str,
        options: QueryOptions,
        on_file: impl FnOnce(PathBuf, &QueryOptions) -> Result<T, Error>,
        on_query: impl FnOnce(&mut Query) -> Result<T, Error>,
    ) -> Result<T, Failure> {
        let options = QueryOptions { format: Some(self.format), extra_columns: self.names.extra(), ..options };
        let extra = options.extra_columns.clone();
        match self.source {
            Source::File(path) => on_file(path, &options),
            Source::Pipe(q) => q.configure(options).and_then(|mut q| on_query(&mut q)),
        }
        .map_err(|e| fail_scan(what, e, &extra))
    }
}

fn run(args: &Args) -> Result<u8, Failure> {
    let default = if io::stdout().is_terminal() { OutputFormat::Table } else { OutputFormat::Csv };
    let format = args.format.unwrap_or(default);
    let mut out = Output::new(format, !args.no_header);
    if args.limit.is_some() {
        out.without_limit();
    }
    let code = match args.validate {
        Some(schema) => validate(args, schema, &mut out)?,
        None => {
            // Column names are needed before the options that use them can be built.
            let mut input = Input::open(args)?;
            let predicates = parse_where(&mut input.names, args.predicates.unwrap_or_default())
                .map_err(|e| fail(2, format!("bad --where: {e}")))?;
            let options = QueryOptions { predicates, negate: args.negate, ..Default::default() };
            match (args.command, args.group_by) {
                (Command::Stats, _) => stats(args, input, options, &mut out)?,
                (Command::Freq, _) => freq(args, input, options, &mut out)?,
                (Command::Top, _) => top(args, input, options, &mut out)?,
                (Command::Rows, Some((group, agg))) => grouped(input, group, agg, options, &mut out)?,
                (Command::Rows, None) if args.count_only => count(input, options, &mut out)?,
                (Command::Rows, None) => rows(args, input, options, &mut out)?,
            }
            0
        }
    };
    if let Some(left_out) = out.finish()? {
        note(&format!("{left_out}. For everything: --format csv"));
    }
    Ok(code)
}

fn count(input: Input, options: QueryOptions, out: &mut Output) -> Result<(), Failure> {
    let n = input.read("scan", options, |path, options| parallel::count_rows_where(path, options, 0), Query::count)?;
    write_integer(out.raw(), n as u64);
    out.raw().push(b'\n');
    out.flush()
}

fn rows(args: &Args, mut input: Input, mut options: QueryOptions, out: &mut Output) -> Result<(), Failure> {
    options.limit = args.limit;
    if let Some(list) = args.columns {
        let columns = input.columns(list)?;
        options.stop_after_column = last_column(&options.predicates, columns.iter().copied());
        options.columns = Some(columns);
    }
    options.extra_columns = input.names.extra();
    options.format = Some(input.format);
    let (query, is_pipe) = match input.source {
        Source::File(path) => (Query::open(path, options), false),
        Source::Pipe(q) => (q.configure(options), true),
    };
    let mut q = query.map_err(|e| fail_path(1, "cannot open", args.path, e))?;
    out.start(q.names().into_iter().map(<[u8]>::to_vec).collect(), Vec::new());
    let mut any = false;
    loop {
        // Before waiting for more input, show what there is.
        if is_pipe && !q.has_more() {
            out.pause()?;
        }
        if !q.advance().map_err(|e| fail_scan("scan", e, q.extra_columns()))? || !out.row(q.row().iter())? {
            break;
        }
        any = true;
    }
    let missing: Vec<_> = q.missing_columns().iter().map(|n| format!("'{}'", String::from_utf8_lossy(n))).collect();
    if any && !missing.is_empty() {
        note(&format!("no column {} in the rows read", missing.join(" or ")));
    }
    Ok(())
}

fn stats(args: &Args, mut input: Input, options: QueryOptions, out: &mut Output) -> Result<(), Failure> {
    if input.format == Format::Ndjson {
        for name in sample_columns(&std::mem::take(&mut input.start)) {
            input.column("column", &name)?;
        }
    }
    let names = [input.names.header(), &input.names.extra()].concat();
    let n = names.len();
    let columns = input.read(
        "scan",
        options,
        |path, options| parallel::stats(path, options, n, 0),
        |q| scanio_core::stats(q, n),
    )?;
    out.without_limit();
    let titles = ["column", "type", "count", "empty", "min", "max", "avg"];
    for (at, (name, c)) in names.iter().zip(&columns).take(args.limit.unwrap_or(usize::MAX)).enumerate() {
        let (min, max) = c.range().unwrap_or_default();
        // Which values are JSON numbers depends on the column.
        let raw = |text: &[u8]| text.is_empty() || (c.is_number() && is_json_number(text));
        let numbers = vec![false, false, true, true, raw(min), raw(max), true];
        if at == 0 { out.start(titles.map(Vec::from).to_vec(), numbers) } else { out.set_numbers(numbers) }
        let avg = c.avg().map(float).unwrap_or_default();
        out.row([name, c.type_name().as_bytes(), &integer(c.count), &integer(c.empty), min, max, &avg].into_iter())?;
    }
    if columns.is_empty() || args.limit == Some(0) {
        out.start(titles.map(Vec::from).to_vec(), Vec::new());
    }
    Ok(())
}

fn freq(args: &Args, mut input: Input, options: QueryOptions, out: &mut Output) -> Result<(), Failure> {
    let column = input.column("column", args.column)?;
    let values = input.read(
        "scan",
        options,
        |path, options| parallel::frequencies(path, options, column, 0),
        |q| scanio_core::frequencies(q, column),
    )?;
    out.start(vec![args.column.to_vec(), b"count".to_vec()], vec![false, true]);
    for (value, n) in values.iter().take(args.limit.unwrap_or(usize::MAX)) {
        if !out.row([&value[..], &integer(*n)].into_iter())? {
            break;
        }
    }
    Ok(())
}

fn top(args: &Args, mut input: Input, mut options: QueryOptions, out: &mut Output) -> Result<(), Failure> {
    let k = args.limit.unwrap_or(TOP_ROWS);
    let column = input.column("column", args.column)?;
    let first = input.names.header().len();
    let others = (0..first).filter(|&c| c != column);
    let shown: Option<Vec<usize>> = match args.columns {
        Some(list) => Some(input.columns(list)?),
        // First, because a table may not have room for every column.
        None if out.is_table() => Some([column].into_iter().chain(others).collect()),
        // Rows have only the columns of the first record.
        None if column >= first => Some(others.chain([column]).collect()),
        None => None,
    };
    let names = match &shown {
        Some(columns) => columns.iter().map(|&c| input.name(c)).collect(),
        None => input.names.header().to_vec(),
    };
    let is_pipe = matches!(input.source, Source::Pipe(_));
    let project = shown.as_ref().is_some_and(|s| is_pipe || s.iter().any(|&c| c >= first));
    // On one thread the rows can have any column, and the last one is the key.
    let mut key = column;
    if let Some(columns) = shown.as_ref().filter(|_| project) {
        key = columns.len();
        options.columns = Some(columns.iter().copied().chain([column]).collect());
    }
    let found = input.read(
        "scan",
        options,
        |path, options| parallel::top_k(path, options, key, k, true, 0),
        |q| scanio_core::top_k(q, key, k, true),
    )?;
    out.without_limit();
    out.start(names, Vec::new());
    for (_, row) in &found {
        let field = |c: usize| row.get(c).unwrap_or_default();
        match &shown {
            Some(columns) if project => out.row((0..columns.len()).map(field))?,
            Some(columns) => out.row(columns.iter().map(|&c| field(c)))?,
            None => out.row(OwnedRow::iter(row))?,
        };
    }
    Ok(())
}

fn grouped(mut input: Input, group: &[u8], agg: &[u8], options: QueryOptions, out: &mut Output) -> Result<(), Failure> {
    let (group_column, agg_column) = (input.column("--group-by column", group)?, input.column("--agg column", agg)?);
    let mut groups = input
        .read(
            "group-by",
            options,
            |path, options| parallel::group_by(path, options, group_column, agg_column, 0),
            |q| scanio_core::group_by(q, group_column, agg_column),
        )?
        .into_entries();
    groups.sort_unstable_by(|a, b| a.0.cmp(&b.0));

    let names = [group, b"count", b"sum", b"min", b"max", b"avg"];
    out.start(names.map(<[u8]>::to_vec).to_vec(), vec![false, true, true, true, true, true]);
    for (key, a) in &groups {
        let numbers = [a.sum, a.min.unwrap_or(0.0), a.max.unwrap_or(0.0), a.avg().unwrap_or(0.0)].map(float);
        let [sum, min, max, avg] = &numbers;
        if !out.row([key, &integer(a.count), sum, min, max, avg].map(Vec::as_slice).into_iter())? {
            break;
        }
    }
    Ok(())
}

/// Whether JSON writes the number like this. `007` is one here, and not in JSON.
fn is_json_number(text: &[u8]) -> bool {
    let digits = |s: &[u8]| !s.is_empty() && s.iter().all(u8::is_ascii_digit);
    let text = text.strip_prefix(b"-").unwrap_or(text);
    let mut parts = text.splitn(2, |&c| c == b'.');
    let whole = parts.next().unwrap_or_default();
    digits(whole) && (whole.len() == 1 || whole[0] != b'0') && parts.next().is_none_or(digits)
}

fn integer(n: usize) -> Vec<u8> {
    let mut text = Vec::new();
    write_integer(&mut text, n as u64);
    text
}

fn float(v: f64) -> Vec<u8> {
    let mut text = Vec::new();
    write_float(&mut text, v);
    text
}

/// Without spaces and tabs around it.
fn trim(s: &[u8]) -> &[u8] {
    let blank = |c: &u8| matches!(c, b' ' | b'\t');
    let start = s.iter().position(|c| !blank(c)).unwrap_or(s.len());
    let end = s.iter().rposition(|c| !blank(c)).map_or(start, |i| i + 1);
    &s[start..end]
}

fn read_schema(path: &[u8]) -> Result<Vec<u8>, Error> {
    let mut text = Vec::new();
    std::fs::File::open(path_from_bytes(path)?)?.take(MAX_SCHEMA_BYTES + 1).read_to_end(&mut text)?;
    if text.len() as u64 > MAX_SCHEMA_BYTES {
        return Err(Error::FileTooBig);
    }
    Ok(text)
}

fn validate(args: &Args, schema_path: &[u8], out: &mut Output) -> Result<u8, Failure> {
    let schema = read_schema(schema_path).map_err(|e| fail_path(2, "cannot read schema", schema_path, e))?;
    let open = || match args.path {
        b"-" => Validator::from_query(Query::from_stream(Box::new(io::stdin()), args.from)?, &schema),
        path => Validator::open_as(path_from_bytes(path)?, args.from, &schema),
    };
    let mut v = open().map_err(|e| {
        let code = if matches!(e, Error::BadSchema | Error::UnknownColumn) { 2 } else { 1 };
        fail_path(code, "cannot validate", args.path, e)
    })?;
    let extra = v.extra_columns().to_vec();
    let failed = |e: Error| fail_scan("validate", e, &extra);

    if args.validate_output == ValidateOutput::Report {
        let max_errors = match args.max_errors {
            None => 100,
            Some(0) => usize::MAX,
            Some(n) => n,
        };
        let report = v.report(max_errors).map_err(failed)?;
        report.write_json(out.raw()).map_err(failed)?;
        out.raw().push(b'\n');
        out.flush()?;
        return Ok((report.rows_invalid > 0) as u8);
    }

    let want_valid = args.validate_output == ValidateOutput::Valid;
    out.start(v.header().to_vec(), Vec::new());
    while v.advance().map_err(failed)? {
        if v.errors().is_empty() == want_valid && !out.row(v.row().iter())? {
            break;
        }
    }
    Ok(0)
}
