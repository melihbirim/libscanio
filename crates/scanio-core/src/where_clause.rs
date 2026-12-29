//! The small `WHERE` syntax of the CLI and Node.js:
//! `age >= 18 AND city IN (Oslo, Bergen)`.

use memchr::memmem;

use crate::error::{Error, Result};
use crate::json::trim;
use crate::query::{Op, Predicate};

// Where two start at the same place, the longer one comes first.
const OPERATORS: [(&[u8], Op); 6] = [
    (b">=", Op::Gte),
    (b"<=", Op::Lte),
    (b"!=", Op::Neq),
    (b"=", Op::Eq),
    (b">", Op::Gt),
    (b"<", Op::Lt),
];

/// The first column called `name`.
pub fn resolve_column(header: &[Vec<u8>], name: &[u8]) -> Result<usize> {
    header.iter().position(|h| h == name).ok_or(Error::UnknownColumn)
}

/// Conditions joined with ` AND `. Values are taken literally: there is no
/// quoting.
pub fn parse_where(header: &[Vec<u8>], text: &[u8]) -> Result<Vec<Predicate>> {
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
            predicates.push(parse_condition(header, part)?);
        }
    }
    Ok(predicates)
}

fn parse_condition(header: &[Vec<u8>], part: &[u8]) -> Result<Predicate> {
    if let Some(at) = memmem::find(part, b" IN ") {
        if let [b'(', list @ .., b')'] = trim(&part[at + 4..], b" \t") {
            let column = resolve_column(header, trim(&part[..at], b" \t"))?;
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
    let column = resolve_column(header, trim(&part[..at], b" \t"))?;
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
        parse_where(&header, text.as_bytes()).map(|p| p.iter().map(Predicate::describe).collect::<Vec<_>>().join(" & "))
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
