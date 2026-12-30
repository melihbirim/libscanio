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
/// quoting.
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
    if let Some(at) = memmem::find(part, b" IN ") {
        if let [b'(', list @ .., b')'] = trim(&part[at + 4..], b" \t") {
            let column = columns.resolve(trim(&part[..at], b" \t"))?;
            let values: Vec<&[u8]> =
                list.split(|&c| c == b',').map(|v| trim(v, b" \t")).filter(|v| !v.is_empty()).collect();
            if values.is_empty() {
                return Err(Error::InvalidWhere);
            }
            return Ok(Predicate::is_in(column, values));
        }
    }
    let found = OPERATORS.iter().filter_map(|(text, op)| memmem::find(part, text).map(|at| (at, text.len(), *op)));
    let (at, len, op) = found.min_by_key(|f| f.0).ok_or(Error::InvalidWhere)?;
    let column = columns.resolve(trim(&part[..at], b" \t"))?;
    Ok(Predicate::new(column, op, trim(&part[at + len..], b" \t")))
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
            ("", ""),
            (" AND  AND ", ""),
        ] {
            assert_eq!(parse(text).unwrap(), want, "{text}");
        }
        for (text, want) in [("a", Error::InvalidWhere), ("c=1", Error::UnknownColumn), ("a IN ()", Error::InvalidWhere), ("a IN (1", Error::InvalidWhere)] {
            assert_eq!(parse(text), Err(want), "{text}");
        }
    }
}
