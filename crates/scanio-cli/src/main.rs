//! `scanio <file>`: filter, project, count, group, summarise and validate from a
//! shell.
//!
//! Exit codes: 0 success, 1 the data could not be read or did not validate,
//! 2 the request was wrong.

mod args;
mod output;

use std::ffi::OsString;
use std::io::{self, IsTerminal, Read, Write};
use std::path::PathBuf;
use std::process::ExitCode;

use args::{Args, Command, OutputFormat, ValidateOutput, USAGE};
use output::{write_out, Output};
use scanio_core::{
    describe_error, find_json_mistake, last_column, parallel, parse_where, path_from_bytes, write_float, write_integer,
    ColumnNames, Error, Format, Mistake, OwnedRow, Query, QueryOptions, Validator, MAX_KEYS,
};

const MAX_SCHEMA_BYTES: u64 = 4 * 1024 * 1024;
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
fn fail_path(code: u8, what: &str, path: &[u8], error: &str) -> Failure {
    fail(code, [what.as_bytes(), b" ", path, b": ", error.as_bytes()].concat())
}

/// Which file an error from reading the data of `args` is about, if one is. With
/// several files they are read again to find that out.
fn culprit<'a>(args: &Args<'a>, e: Error) -> Option<&'a [u8]> {
    if args.more.is_empty() {
        return Some(args.path);
    }
    let open = |path: &[u8], more_files| Query::open(path_from_bytes(path)?, QueryOptions { more_files, ..source_options(args)? });
    if e == Error::ColumnsDiffer {
        // The first one that differs from those before it.
        let same = |n: &usize| paths(&args.more[..=*n]).and_then(|more| open(args.path, more)).err() != Some(e);
        let indexes: Vec<usize> = (0..args.more.len()).collect();
        return args.more.get(indexes.partition_point(same)).copied();
    }
    let fails = |path: &&[u8]| {
        let read = open(path, Vec::new()).and_then(|mut q| {
            while q.advance()? {}
            Ok(())
        });
        read == Err(e)
    };
    [args.path].into_iter().chain(args.more.iter().copied()).find(fails)
}

/// An error from reading `path`, for a person. `mistake` is where a pipe is
/// wrong. A file is read again to find that out.
fn explain(args: &Args, path: &[u8], e: Error, extra: &[Vec<u8>], mistake: Option<Mistake>) -> String {
    let more = match e {
        Error::InvalidJson => {
            let in_file = || find_json_mistake(path_from_bytes(path).ok()?, &source_options(args).ok()?);
            match mistake.or_else(|| if path == b"-" { None } else { in_file() }) {
                Some(m) => format!("line {}: {}", m.line, m.what),
                None => return describe_error(e, extra),
            }
        }
        Error::TooManyFields => format!("more than {MAX_KEYS} different JSON keys"),
        Error::UnknownList => {
            format!("--at {}: the input is not a JSON object with a list of that name", String::from_utf8_lossy(args.at.unwrap_or_default()))
        }
        Error::ColumnsDiffer => "it does not have the same columns as the files before it".into(),
        Error::SeveralObjects => "--at needs an input that is one JSON object".into(),
        _ => return describe_error(e, extra),
    };
    format!("{}: {more}", e.name())
}

/// 2 if the request was wrong. A column that no record has is one, although it
/// takes a whole scan to find out.
fn code_of(e: Error) -> u8 {
    if matches!(e, Error::UnknownColumn | Error::UnknownList | Error::SeveralObjects | Error::BadSchema) { 2 } else { 1 }
}

fn fail_scan(args: &Args, what: &str, e: Error, extra: &[Vec<u8>], mistake: Option<Mistake>) -> Failure {
    let path = culprit(args, e);
    let why = explain(args, path.unwrap_or_default(), e, extra, mistake);
    match path {
        Some(path) if !args.more.is_empty() => fail_path(code_of(e), &format!("{what} failed:"), path, &why),
        _ => fail(code_of(e), format!("{what} failed: {why}")),
    }
}

/// An error from before the first row.
fn fail_open(args: &Args, e: Error, mistake: Option<Mistake>) -> Failure {
    let path = culprit(args, e).unwrap_or(args.path);
    fail_path(code_of(e), "cannot open", path, &explain(args, path, e, &[], mistake))
}

fn paths(list: &[&[u8]]) -> Result<Vec<PathBuf>, Error> {
    list.iter().map(|path| path_from_bytes(path)).collect()
}

/// What says how to find the rows.
fn source_options(args: &Args) -> Result<QueryOptions, Error> {
    Ok(QueryOptions { format: args.from, at: args.at.map(<[u8]>::to_vec), more_files: paths(&args.more)?, ..Default::default() })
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

/// The names in a comma-separated list. One with a comma is in double quotes, as in
/// CSV: `a,"b,c"`. `None` if a quote is not at the start and the end of a name.
fn split_names(list: &[u8]) -> Option<Vec<Vec<u8>>> {
    let mut names = Vec::new();
    let mut rest = list;
    loop {
        rest = trim(rest);
        let mut name = Vec::new();
        if let [b'"', after @ ..] = rest {
            rest = after;
            loop {
                let quote = rest.iter().position(|&c| c == b'"')?;
                name.extend_from_slice(&rest[..quote]);
                rest = &rest[quote + 1..];
                let [b'"', after @ ..] = rest else { break };
                name.push(b'"');
                rest = after;
            }
            rest = trim(rest);
        } else {
            let end = rest.iter().position(|&c| c == b',').unwrap_or(rest.len());
            name.extend_from_slice(trim(&rest[..end]));
            rest = &rest[end..];
        }
        names.push(name);
        match rest {
            [] => return Some(names),
            [b',', after @ ..] => rest = after,
            _ => return None,
        }
    }
}

/// The file or pipe, open and with its column names.
struct Input {
    source: Source,
    format: Format,
    names: ColumnNames,
    /// What says how to find the rows.
    options: QueryOptions,
}

enum Source {
    /// Can be read on every core.
    File(PathBuf),
    /// Can be read once.
    Pipe(Box<Query>),
}

impl Input {
    fn open(args: &Args) -> Result<Input, Failure> {
        let mut mistake = None;
        Self::try_open(args, &mut mistake).map_err(|e| fail_open(args, e, mistake))
    }

    fn try_open(args: &Args, mistake: &mut Option<Mistake>) -> Result<Input, Error> {
        let (query, path) = if args.path == b"-" {
            (Query::from_stream(Box::new(io::stdin()), source_options(args)?, mistake)?, None)
        } else {
            let path = path_from_bytes(args.path)?;
            (Query::open(&path, source_options(args)?)?, Some(path))
        };
        let format = query.format();
        let names = ColumnNames::new(query.header().to_vec(), format);
        let source = path.map_or_else(|| Source::Pipe(Box::new(query)), Source::File);
        Ok(Input { source, format, names, options: source_options(args)? })
    }

    /// The columns of a comma-separated list.
    fn columns(&mut self, list: &[u8]) -> Result<Vec<usize>, Failure> {
        let names = split_names(list).ok_or_else(|| fail(2, "bad --columns: a quote that does not enclose a name"))?;
        let found: Result<_, _> = names.iter().map(|name| self.names.resolve(name)).collect();
        found.map_err(|e| fail(2, format!("bad --columns: {e}")))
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
        args: &Args,
        what: &str,
        options: QueryOptions,
        on_file: impl FnOnce(PathBuf, &QueryOptions) -> Result<T, Error>,
        on_query: impl FnOnce(&mut Query) -> Result<T, Error>,
    ) -> Result<T, Failure> {
        let options = QueryOptions { format: Some(self.format), extra_columns: self.names.extra(), ..options };
        let extra = options.extra_columns.clone();
        let mut mistake = None;
        match self.source {
            Source::File(path) => on_file(path, &options),
            Source::Pipe(q) => q.configure(options).and_then(|mut q| on_query(&mut q).inspect_err(|_| mistake = q.mistake())),
        }
        .map_err(|e| fail_scan(args, what, e, &extra, mistake))
    }
}

/// Several files are read as one format.
fn check_formats(args: &Args) -> Result<(), Failure> {
    let format = |path: &[u8]| path_from_bytes(path).map(|path| Format::of(&path));
    let other = args.more.iter().find(|path| args.from.is_none() && format(path) != format(args.path));
    match other {
        None => Ok(()),
        Some(other) => {
            let text = [b"one of ", args.path, b" and ", other, b" is CSV and the other JSON. If not, use --from"].concat();
            Err(fail(2, text))
        }
    }
}

fn run(args: &Args) -> Result<u8, Failure> {
    check_formats(args)?;
    let default = if io::stdout().is_terminal() { OutputFormat::Table } else { OutputFormat::Csv };
    let format = args.format.unwrap_or(default);
    let mut out = Output::new(format, !args.no_header);
    if args.limit.is_some() {
        out.without_limit();
    }
    let code = match write_result(args, &mut out) {
        Ok(code) => code,
        Err(e) => {
            // The rows before the one that is wrong. If the request was wrong, they mean nothing.
            if e.code == 1 {
                out.show_rows();
            }
            return Err(e);
        }
    };
    if let Some(left_out) = out.finish()? {
        note(&format!("{left_out}. For everything: --format csv"));
    }
    Ok(code)
}

/// Returns the exit code.
fn write_result(args: &Args, out: &mut Output) -> Result<u8, Failure> {
    match args.validate {
        Some(schema) => validate(args, schema, out),
        None => {
            // Column names are needed before the options that use them can be built.
            let mut input = Input::open(args)?;
            let predicates = parse_where(&mut input.names, args.predicates.unwrap_or_default())
                .map_err(|e| fail(2, format!("bad --where: {e}")))?;
            let options = QueryOptions { predicates, negate: args.negate, ..std::mem::take(&mut input.options) };
            match (args.command, args.group_by) {
                (Command::Stats, _) => stats(args, input, options, out)?,
                (Command::Freq, _) => freq(args, input, options, out)?,
                (Command::Top, _) => top(args, input, options, out)?,
                (Command::Rows, Some((group, agg))) => grouped(args, input, group, agg, options, out)?,
                (Command::Rows, None) if args.count_only => count(args, input, options, out)?,
                (Command::Rows, None) => rows(args, input, options, out)?,
            }
            Ok(0)
        }
    }
}

fn count(args: &Args, input: Input, options: QueryOptions, out: &mut Output) -> Result<(), Failure> {
    let n = input.read(args, "scan", options, |path, options| parallel::count_rows_where(path, options, 0), Query::count)?;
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
    let (query, file) = match input.source {
        Source::File(path) => (Query::open(&path, options.clone()), Some(path)),
        Source::Pipe(q) => (q.configure(options.clone()), None),
    };
    let mut q = query.map_err(|e| fail_open(args, e, None))?;
    out.start(q.names().into_iter().map(<[u8]>::to_vec).collect(), Vec::new());
    let is_pipe = file.is_none();
    if let (Some(path), None, false) = (file, args.limit, out.is_table()) {
        // The line with the names comes with the first rows.
        let mut names = std::mem::take(out.raw());
        let mut written = Ok(());
        let visit = |bytes: &[u8]| {
            written = if names.is_empty() { Ok(()) } else { write_out(&names) }.and_then(|()| write_out(bytes));
            names.clear();
            written.is_ok()
        };
        let done = match out.lines() {
            lines if lines.is_csv() => parallel::write_csv(path, &options, 0, visit),
            lines => parallel::write_rows(path, &options, 0, |to, row| lines.write(to, row.iter()), visit),
        };
        written?;
        *out.raw() = names;
        if done.map_err(|e| fail_scan(args, "scan", e, q.extra_columns(), None))? {
            return Ok(());
        }
    }
    let mut any = false;
    loop {
        // Before waiting for more input, show what there is.
        if is_pipe && !q.has_more() {
            out.pause()?;
        }
        if !q.advance().map_err(|e| fail_scan(args, "scan", e, q.extra_columns(), q.mistake()))? || !out.row(q.row().iter())? {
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

fn stats(args: &Args, input: Input, options: QueryOptions, out: &mut Output) -> Result<(), Failure> {
    let columns = input.read(args, "scan", options, |path, options| parallel::stats(path, options, 0), scanio_core::stats)?;
    out.without_limit();
    let titles = ["column", "type", "count", "empty", "min", "max", "avg"];
    for (at, (name, c)) in columns.iter().take(args.limit.unwrap_or(usize::MAX)).enumerate() {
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
        args,
        "scan",
        options,
        |path, options| parallel::frequencies(path, options, column, 0),
        |q| scanio_core::frequencies(q, column),
    )?;
    out.start(vec![args.column.to_vec(), b"count".to_vec()], vec![false, true]);
    for (value, n) in values.iter().take(args.limit.unwrap_or(usize::MAX)) {
        if !out.row([&value[..], &integer(n)].into_iter())? {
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
        args,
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

fn grouped(args: &Args, mut input: Input, group: &[u8], agg: &[u8], options: QueryOptions, out: &mut Output) -> Result<(), Failure> {
    let (group_column, agg_column) = (input.column("--group-by column", group)?, input.column("--agg column", agg)?);
    let mut groups = input
        .read(
            args,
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
    let schema = read_schema(schema_path).map_err(|e| fail_path(2, "cannot read schema", schema_path, e.name()))?;
    let mut mistake = None;
    let opened = source_options(args).and_then(|options| match args.path {
        b"-" => Query::from_stream(Box::new(io::stdin()), options, &mut mistake).and_then(|q| Validator::from_query(q, &schema)),
        path => Validator::open_as(path_from_bytes(path)?, options, &schema),
    });
    let mut v = opened.map_err(|e| fail_path(code_of(e), "cannot validate", args.path, &explain(args, args.path, e, &[], mistake)))?;
    let extra = v.extra_columns().to_vec();
    let failed = |e: Error, mistake| fail_scan(args, "validate", e, &extra, mistake);

    if args.validate_output == ValidateOutput::Report {
        let max_errors = match args.max_errors {
            None => 100,
            Some(0) => usize::MAX,
            Some(n) => n,
        };
        let report = v.report(max_errors).map_err(|e| failed(e, v.mistake()))?;
        report.write_json(out.raw()).map_err(|e| failed(e, None))?;
        out.raw().push(b'\n');
        out.flush()?;
        return Ok((report.rows_invalid > 0) as u8);
    }

    let want_valid = args.validate_output == ValidateOutput::Valid;
    out.start(v.header().to_vec(), Vec::new());
    while v.advance().map_err(|e| failed(e, v.mistake()))? {
        if v.errors().is_empty() == want_valid && !out.row(v.row().iter())? {
            break;
        }
    }
    Ok(0)
}
