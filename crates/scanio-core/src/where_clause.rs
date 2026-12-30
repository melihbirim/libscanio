//! The small `WHERE` syntax of the CLI and Node.js:
//! `age >= 18 AND city IN (Oslo, Bergen)`.

use std::path::Path;

use memchr::memmem;

use crate::error::{Error, Result};
use crate::json::trim;
use crate::query::{Format, Op, Predicate, Query, QueryOptions};

// Where two start at the same place, the longer one comes first.
const OPERATORS: [(&[u8], Op); 6] = [
    (b">=", Op::Gte),
    (b"<=", Op::Lte),
    (b"!=", Op::Neq),
    (b"=", Op::Eq),
    (b">", Op::Gt),
    (b"<", Op::Lt),
];

/// Finds columns by name. In JSON a name may be missing in the first record and
/// still be in a later one, so there every name gets a column. Pass
/// [`ColumnNames::extra`] on in [`crate::QueryOptions::extra_columns`].
pub struct ColumnNames {
    names: Vec<Vec<u8>>,
    first: usize,
    json: bool,
}

impl ColumnNames {
    pub fn new(header: Vec<Vec<u8>>, format: Format) -> ColumnNames {
        ColumnNames { first: header.len(), names: header, json: format == Format::Ndjson }
    }

    pub fn open(path: impl AsRef<Path>) -> Result<ColumnNames> {
        let path = path.as_ref();
        let q = Query::open(path, QueryOptions::default())?;
        Ok(ColumnNames::new(q.header().to_vec(), Format::of(path)))
    }

    /// The first column called `name`.
    pub fn resolve(&mut self, name: &[u8]) -> Result<usize> {
        if let Some(i) = self.names.iter().position(|n| n == name) {
            return Ok(i);
        }
        if !self.json || name.is_empty() {
            return Err(Error::UnknownColumn);
        }
        self.names.push(name.to_vec());
        Ok(self.names.len() - 1)
    }

    /// The names from the header.
    pub fn header(&self) -> &[Vec<u8>] {
        &self.names[..self.first]
    }

    /// The names that are not in the header, in the order of their columns.
    pub fn extra(&self) -> Vec<Vec<u8>> {
        self.names[self.first..].to_vec()
    }
}

/// The name of an error from a scan with these extra columns. If one of them was
/// in no record, their names are in the message.
pub fn describe_error(e: Error, extra: &[Vec<u8>]) -> String {
    if e != Error::UnknownColumn || extra.is_empty() {
        return e.name().to_owned();
    }
    let names: Vec<_> = extra.iter().map(|n| format!("'{}'", String::from_utf8_lossy(n))).collect();
    format!("UnknownColumn: {}", names.join(" or "))
}

/// Conditions joined with ` AND `. Values are taken literally: there is no
/// quoting. What looks like other SQL (`==`, `<>`, `"x"`, `OR`) is an error,
/// because taken literally it would match nothing or too much.
pub fn parse_where(columns: &mut ColumnNames, text: &[u8]) -> Result<Vec<Predicate>> {
    const AND: &[u8] = b" AND ";
    let mut predicates = Vec::new();
    let mut rest = Some(text);
    while let Some(text) = rest {
        let part;
        (part, rest) = match memmem::find(text, AND) {
            Some(i) => (&text[..i], Some(&text[i + AND.len()..])),
            None => (text, None),
        };
        let part = trim(part, b" \t");
        if !part.is_empty() {
            predicates.push(parse_condition(columns, part)?);
        }
    }
    Ok(predicates)
}

fn parse_condition(columns: &mut ColumnNames, part: &[u8]) -> Result<Predicate> {
    if let Some((name, list)) = split_in(part) {
        if let [b'(', list @ .., b')'] = list {
            let column = columns.resolve(name)?;
            let values: Vec<&[u8]> =
                list.split(|&c| c == b',').map(|v| trim(v, b" \t")).filter(|v| !v.is_empty()).collect();
            if values.is_empty() || is_quoted(trim(list, b" \t")) || values.iter().any(|v| is_quoted(v)) {
                return Err(Error::InvalidWhere);
            }
            return Ok(Predicate::is_in(column, values));
        }
    }
    let found = OPERATORS.iter().filter_map(|(text, op)| memmem::find(part, text).map(|at| (at, text.len(), *op)));
    let (at, len, op) = found.min_by_key(|f| f.0).ok_or(Error::InvalidWhere)?;
    let rest = &part[at + len..];
    let value = trim(rest, b" \t");
    if matches!(rest, [b'=' | b'<' | b'>', ..]) || is_quoted(value) || has_second_condition(value) {
        return Err(Error::InvalidWhere);
    }
    let column = columns.resolve(trim(&part[..at], b" \t"))?;
    Ok(Predicate::new(column, op, value))
}

fn is_blank(c: u8) -> bool {
    matches!(c, b' ' | b'\t' | b'\n' | b'\r')
}

/// `name IN (...)`: the name and what follows `IN`.
fn split_in(part: &[u8]) -> Option<(&[u8], &[u8])> {
    let at = memmem::find_iter(part, b"IN")
        .find(|&i| i > 0 && is_blank(part[i - 1]) && trim(&part[i + 2..], b" \t").first() == Some(&b'('))?;
    let name = trim(&part[..at], b" \t");
    let has_operator = name.iter().any(|c| matches!(c, b'=' | b'<' | b'>'));
    (!has_operator).then(|| (name, trim(&part[at + 2..], b" \t")))
}

fn is_quoted(value: &[u8]) -> bool {
    matches!(value, [b'"', .., b'"'] | [b'\'', .., b'\''])
}

/// Whether `value` goes on with `or` or `and` and another condition.
fn has_second_condition(value: &[u8]) -> bool {
    let words = |rest: &[u8]| {
        let text = rest.to_ascii_lowercase();
        let is_in = memmem::find_iter(&text, b"in")
            .any(|i| i > 0 && is_blank(text[i - 1]) && trim(&text[i + 2..], b" \t").first() == Some(&b'('));
        is_in || text.iter().any(|c| matches!(c, b'=' | b'<' | b'>'))
    };
    (0..value.len()).filter(|&i| is_blank(value[i])).any(|i| {
        [&b"or"[..], b"and"].iter().any(|word| {
            let end = i + 1 + word.len();
            end < value.len() && value[i + 1..end].eq_ignore_ascii_case(word) && is_blank(value[end]) && words(&value[end..])
        })
    })
}

/// The last column a query looks at, so that reading can stop there.
pub fn last_column(predicates: &[Predicate], others: impl IntoIterator<Item = usize>) -> Option<usize> {
    predicates.iter().map(Predicate::column).chain(others).max()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn parse(text: &str) -> Result<String> {
        let header = ["a", "b", "a b"].map(|s| s.as_bytes().to_vec());
        parse_where(&mut ColumnNames::new(header.to_vec(), Format::Csv), text.as_bytes()).map(|p| p.iter().map(Predicate::describe).collect::<Vec<_>>().join(" & "))
    }

    #[test]
    fn conditions() {
        for (text, want) in [
            ("a = 1", "0 Eq [1]"),
            ("a>=1 AND b<= x y ", "0 Gte [1] & 1 Lte [x y]"),
            ("a != ", "0 Neq []"),
            ("a b=c=d", "2 Eq [c=d]"),
            ("a > =1", "0 Gt [=1]"),
            ("a IN (1, 2,,x)", "0 In [1|2|x]"),
            ("a =  IN (", "0 Eq [IN (]"),
            ("a IN(1,2)", "0 In [1|2]"),
            ("a = b IN (c)", "0 Eq [b IN (c)]"),
            ("a = = 1", "0 Eq [= 1]"),
            ("a = \"", "0 Eq [\"]"),
            ("a = 5\"", "0 Eq [5\"]"),
            ("a = this or that", "0 Eq [this or that]"),
            ("a = Portland, OR", "0 Eq [Portland, OR]"),
            ("", ""),
            (" AND  AND ", ""),
        ] {
            assert_eq!(parse(text).unwrap(), want, "{text}");
        }
        for text in [
            "a == 1", "a <> 1", "a => 1", "a =< 1", "a !== 1", "a = \"1\"", "a = '1'", "a = ''", "a IN ('x', 'y')", "a IN (\"p,q\")",
            "a = 1 OR a = 2", "a = 1 or b > 2", "a = 1 and b = 2", "a > 1 Or a IN (2)", "b = 1 AND a = 1 OR a = 2", "a = 1\nAND b = 2",
        ] {
            assert_eq!(parse(text), Err(Error::InvalidWhere), "{text}");
        }
        for (text, want) in [("a", Error::InvalidWhere), ("c=1", Error::UnknownColumn), ("a IN ()", Error::InvalidWhere), ("a IN (1", Error::InvalidWhere)] {
            assert_eq!(parse(text), Err(want), "{text}");
        }
    }
}
