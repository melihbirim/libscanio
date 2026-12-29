//! Command line arguments.

use scanio_core::parse_unsigned;

pub const USAGE: &str = include_str!("usage.txt");

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum OutputFormat {
    #[default]
    Csv,
    Ndjson,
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
    pub path: &'a [u8],
    pub predicates: Option<&'a [u8]>,
    pub columns: Option<&'a [u8]>,
    pub limit: Option<usize>,
    pub count_only: bool,
    pub negate: bool,
    pub format: OutputFormat,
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
}

/// `None` if help was asked for.
pub fn parse<'a>(argv: impl IntoIterator<Item = &'a [u8]>) -> Result<Option<Args<'a>>, ArgError> {
    let mut a = Args::default();
    let (mut group_by, mut agg) = (None, None);
    let mut argv = argv.into_iter();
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
                a.format = match value()? {
                    b"csv" => OutputFormat::Csv,
                    b"ndjson" => OutputFormat::Ndjson,
                    _ => return Err(ArgError::UnknownFormat),
                }
            }
            b"--group-by" => group_by = Some(value()?),
            b"--agg" => agg = Some(value()?),
            b"--validate" => a.validate = Some(value()?),
            b"--max-errors" => a.max_errors = Some(number(value()?)?),
            b"--valid" => a.validate_output = ValidateOutput::Valid,
            b"--invalid" => a.validate_output = ValidateOutput::Invalid,
            [b'-', _, ..] => return Err(ArgError::UnknownFlag),
            _ if a.path.is_empty() => a.path = arg,
            _ => return Err(ArgError::UnknownFlag),
        }
    }
    if a.path.is_empty() {
        return Err(ArgError::MissingPath);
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
        assert_eq!((a.limit, a.count_only, a.negate, a.format), (Some(10), true, true, OutputFormat::Ndjson));
        assert_eq!(parse_text("--help --nope"), Ok(None));
        assert_eq!(parse_text("-").unwrap().unwrap().path, b"-");
        assert_eq!(parse_text("f --group-by a --agg b --not").unwrap().unwrap().group_by, Some((&b"a"[..], &b"b"[..])));
        assert_eq!(parse_text("f --validate s --max-errors 0 --valid").unwrap().unwrap().max_errors, Some(0));
    }

    #[test]
    fn invalid_arguments() {
        for (text, want) in [
            ("", ArgError::MissingPath),
            ("f g", ArgError::UnknownFlag),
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
        ] {
            assert_eq!(parse_text(text), Err(want), "{text}");
        }
    }
}
