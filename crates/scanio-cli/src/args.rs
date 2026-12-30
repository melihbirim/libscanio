//! Command line arguments.

use scanio_core::{parse_unsigned, Format};

pub const USAGE: &str = include_str!("usage.txt");

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum OutputFormat {
    Csv,
    Ndjson,
    /// Aligned columns, for people.
    Table,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum Command {
    #[default]
    Rows,
    Stats,
    Freq,
    Top,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum ValidateOutput {
    #[default]
    Report,
    Valid,
    Invalid,
}

#[derive(Debug, Default, PartialEq, Eq)]
pub struct Args<'a> {
    pub command: Command,
    /// `-` is standard input.
    pub path: &'a [u8],
    /// Files that go on where the first one ends.
    pub more: Vec<&'a [u8]>,
    /// The column of `freq` and `top`.
    pub column: &'a [u8],
    pub predicates: Option<&'a [u8]>,
    pub columns: Option<&'a [u8]>,
    pub limit: Option<usize>,
    pub count_only: bool,
    pub negate: bool,
    /// By default a table in a terminal, and else CSV.
    pub format: Option<OutputFormat>,
    pub no_header: bool,
    /// By default from the file name, or from the first byte of a pipe.
    pub from: Option<Format>,
    /// The list inside a JSON object whose elements are the rows.
    pub at: Option<&'a [u8]>,
    /// The group column and the column to aggregate.
    pub group_by: Option<(&'a [u8], &'a [u8])>,
    pub validate: Option<&'a [u8]>,
    pub max_errors: Option<usize>,
    pub validate_output: ValidateOutput,
}

/// The names are printed.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ArgError {
    MissingValue,
    UnknownFlag,
    UnknownFormat,
    BadLimit,
    MissingPath,
    ValidateRequired,
    ValidateConflict,
    GroupByRequiresAgg,
    AggRequiresGroupBy,
    GroupByConflict,
    MissingColumn,
    CommandConflict,
    PipeWithFiles,
    ValidateOneFile,
}

/// `None` if help was asked for.
pub fn parse<'a>(argv: impl IntoIterator<Item = &'a [u8]>) -> Result<Option<Args<'a>>, ArgError> {
    let mut a = Args::default();
    let (mut group_by, mut agg) = (None, None);
    let mut argv = argv.into_iter().peekable();
    // Only the first word: a file with such a name is `./stats`.
    a.command = match argv.peek().copied() {
        Some(b"stats") => Command::Stats,
        Some(b"freq") => Command::Freq,
        Some(b"top") => Command::Top,
        _ => Command::Rows,
    };
    if a.command != Command::Rows {
        argv.next();
    }
    let has_column = matches!(a.command, Command::Freq | Command::Top);
    while let Some(arg) = argv.next() {
        let mut value = || argv.next().ok_or(ArgError::MissingValue);
        let number = |v| parse_unsigned(v, 10, usize::MAX as u64).map(|n| n as usize).ok_or(ArgError::BadLimit);
        match arg {
            b"--help" | b"-h" => return Ok(None),
            b"--count" => a.count_only = true,
            b"--not" => a.negate = true,
            b"--where" => a.predicates = Some(value()?),
            b"--columns" => a.columns = Some(value()?),
            b"--limit" => a.limit = Some(number(value()?)?),
            b"--format" => {
                a.format = Some(match value()? {
                    b"csv" => OutputFormat::Csv,
                    b"ndjson" => OutputFormat::Ndjson,
                    b"table" => OutputFormat::Table,
                    _ => return Err(ArgError::UnknownFormat),
                })
            }
            b"--from" => {
                a.from = Some(match value()? {
                    b"csv" => Format::Csv,
                    b"ndjson" | b"json" => Format::Ndjson,
                    _ => return Err(ArgError::UnknownFormat),
                })
            }
            b"--at" => a.at = Some(value()?),
            b"--no-header" => a.no_header = true,
            b"--group-by" => group_by = Some(value()?),
            b"--agg" => agg = Some(value()?),
            b"--validate" => a.validate = Some(value()?),
            b"--max-errors" => a.max_errors = Some(number(value()?)?),
            b"--valid" => a.validate_output = ValidateOutput::Valid,
            b"--invalid" => a.validate_output = ValidateOutput::Invalid,
            [b'-', _, ..] => return Err(ArgError::UnknownFlag),
            _ if a.path.is_empty() => a.path = arg,
            _ => a.more.push(arg),
        }
    }
    if a.path.is_empty() {
        return Err(ArgError::MissingPath);
    }
    if has_column {
        a.column = a.more.pop().filter(|c| !c.is_empty()).ok_or(ArgError::MissingColumn)?;
    }
    if !a.more.is_empty() {
        if a.path == b"-" || a.more.contains(&&b"-"[..]) {
            return Err(ArgError::PipeWithFiles);
        }
        if a.validate.is_some() {
            return Err(ArgError::ValidateOneFile);
        }
    }
    let other_output = a.count_only || a.validate.is_some() || group_by.is_some() || agg.is_some();
    if a.command != Command::Rows && (other_output || (a.columns.is_some() && a.command != Command::Top)) {
        return Err(ArgError::CommandConflict);
    }
    if a.validate.is_none() && (a.validate_output != ValidateOutput::Report || a.max_errors.is_some()) {
        return Err(ArgError::ValidateRequired);
    }
    let selects = a.columns.is_some() || a.limit.is_some() || a.count_only;
    if a.validate.is_some() && (selects || a.predicates.is_some() || a.negate) {
        return Err(ArgError::ValidateConflict);
    }
    a.group_by = match (group_by, agg) {
        (Some(g), Some(c)) => Some((g, c)),
        (None, None) => None,
        (Some(_), None) => return Err(ArgError::GroupByRequiresAgg),
        (None, Some(_)) => return Err(ArgError::AggRequiresGroupBy),
    };
    if a.group_by.is_some() && (selects || a.validate.is_some()) {
        return Err(ArgError::GroupByConflict);
    }
    Ok(Some(a))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn parse_text(text: &str) -> Result<Option<Args<'_>>, ArgError> {
        parse(text.split(' ').filter(|s| !s.is_empty()).map(str::as_bytes))
    }

    #[test]
    fn valid_arguments() {
        let a = parse_text("f.csv --where a=1 --columns b,c --limit 1_0 --count --not --format ndjson").unwrap().unwrap();
        assert_eq!(a.path, b"f.csv");
        assert_eq!(a.predicates, Some(&b"a=1"[..]));
        assert_eq!(a.columns, Some(&b"b,c"[..]));
        assert_eq!((a.limit, a.count_only, a.negate, a.format), (Some(10), true, true, Some(OutputFormat::Ndjson)));
        assert_eq!(parse_text("--help --nope"), Ok(None));
        assert_eq!(parse_text("-").unwrap().unwrap().path, b"-");
        assert_eq!(parse_text("f --group-by a --agg b --not").unwrap().unwrap().group_by, Some((&b"a"[..], &b"b"[..])));
        assert_eq!(parse_text("f --validate s --max-errors 0 --valid").unwrap().unwrap().max_errors, Some(0));
    }

    #[test]
    fn commands() {
        let a = parse_text("top f.log ms --limit 3 --from json --columns a --at x.y").unwrap().unwrap();
        assert_eq!((a.command, a.path, a.column), (Command::Top, &b"f.log"[..], &b"ms"[..]));
        assert_eq!((a.limit, a.from), (Some(3), Some(Format::Ndjson)));
        assert_eq!(a.at, Some(&b"x.y"[..]));
        assert_eq!(parse_text("freq --not f stats").unwrap().unwrap().column, b"stats");
        assert_eq!(parse_text("stats -").unwrap().unwrap().command, Command::Stats);
        let file = parse_text("./stats --no-header").unwrap().unwrap();
        assert_eq!((file.command, file.path, file.no_header), (Command::Rows, &b"./stats"[..], true));
        let several = parse_text("freq a b --not c level").unwrap().unwrap();
        assert_eq!((several.path, several.more, several.column), (&b"a"[..], vec![&b"b"[..], b"c"], &b"level"[..]));
    }

    #[test]
    fn invalid_arguments() {
        for (text, want) in [
            ("", ArgError::MissingPath),
            ("f -", ArgError::PipeWithFiles),
            ("- f --count", ArgError::PipeWithFiles),
            ("f g --validate s", ArgError::ValidateOneFile),
            ("f --nope", ArgError::UnknownFlag),
            ("f --limit", ArgError::MissingValue),
            ("f --limit -1", ArgError::BadLimit),
            ("f --limit x", ArgError::BadLimit),
            ("f --format xml", ArgError::UnknownFormat),
            ("f --valid", ArgError::ValidateRequired),
            ("f --max-errors 1", ArgError::ValidateRequired),
            ("f --validate s --count", ArgError::ValidateConflict),
            ("f --validate s --not", ArgError::ValidateConflict),
            ("f --group-by a", ArgError::GroupByRequiresAgg),
            ("f --agg a", ArgError::AggRequiresGroupBy),
            ("f --group-by a --agg b --limit 1", ArgError::GroupByConflict),
            ("f --group-by a --agg b --validate s", ArgError::GroupByConflict),
            ("f --from xml", ArgError::UnknownFormat),
            ("stats", ArgError::MissingPath),
            ("top f", ArgError::MissingColumn),
            ("freq f a --count", ArgError::CommandConflict),
            ("freq f a --columns b", ArgError::CommandConflict),
            ("top f a --group-by a --agg b", ArgError::CommandConflict),
            ("stats f --validate s", ArgError::CommandConflict),
        ] {
            assert_eq!(parse_text(text), Err(want), "{text}");
        }
    }
}
