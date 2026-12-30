//! Several files as one table.
//!
//! The first file with a record says which columns there are. The rows of the
//! other files follow in the order of the files. Files without anything in them
//! are left out: a log of a quiet day is often empty.

use std::path::{Path, PathBuf};

use crate::error::{Error, Result};
use crate::query::{Format, Query, QueryOptions};
use crate::reader::open_file;

/// A file after the first one.
pub(crate) struct NextFile {
    pub(crate) path: PathBuf,
    /// For CSV with the columns in another order: where each column is.
    pub(crate) order: Option<Vec<usize>>,
}

/// The file that says which columns there are, open, and those after it. All of
/// them can be opened and have the same columns, as far as their start says.
pub(crate) struct Files<'a> {
    pub(crate) first: Query,
    pub(crate) path: &'a Path,
    pub(crate) rest: Vec<NextFile>,
}

impl<'a> Files<'a> {
    pub(crate) fn open(path: &'a Path, options: &'a QueryOptions) -> Result<Files<'a>> {
        let format = options.format.unwrap_or_else(|| Format::of(path));
        let mut paths = std::iter::once(path).chain(options.more_files.iter().map(PathBuf::as_path));
        let mut left = options.more_files.len();
        // `[]` is a table without columns: better take those of another file.
        let mut without_records = None;
        let (first, path) = loop {
            let Some(path) = paths.next() else { return without_records.ok_or(Error::EmptyFile) };
            match Query::open_one(path, format, options.clone()) {
                Err(Error::EmptyFile) if left > 0 || without_records.is_some() => {}
                Ok(mut q) if left > 0 && q.json_header().is_some_and(|h| h.no_records) => {
                    // Nothing may follow it.
                    q.advance()?;
                    let first = Query::open_one(path, format, options.clone())?;
                    without_records = Some(Files { first, path, rest: Vec::new() });
                }
                q => break (q?, path),
            }
            left = left.saturating_sub(1);
        };
        let mut rest = Vec::new();
        for path in paths {
            let order = match format {
                Format::Csv => {
                    let options = QueryOptions { delimiter: options.delimiter, limits: options.limits, ..Default::default() };
                    match Query::open_one(path, format, options) {
                        Err(Error::EmptyFile) => continue,
                        q => order_of(first.header(), q?.header())?,
                    }
                }
                Format::Ndjson => match open_file(path) {
                    Err(Error::EmptyFile) => continue,
                    file => file.map(|_| None)?,
                },
            };
            rest.push(NextFile { path: path.to_owned(), order });
        }
        Ok(Files { first, path, rest })
    }
}

/// Where each column of `header` is in `other`, if not at the same place.
fn order_of(header: &[Vec<u8>], other: &[Vec<u8>]) -> Result<Option<Vec<usize>>> {
    if header == other {
        return Ok(None);
    }
    let sorted = |names: &[Vec<u8>]| {
        let mut order: Vec<usize> = (0..names.len()).collect();
        order.sort_by(|&a, &b| names[a].cmp(&names[b]));
        order
    };
    let (a, b) = (sorted(header), sorted(other));
    let same = a.len() == b.len() && a.iter().zip(&b).all(|(&a, &b)| header[a] == other[b]);
    // Of two columns with one name nothing says which is which.
    if !same || a.windows(2).any(|w| header[w[0]] == header[w[1]]) {
        return Err(Error::ColumnsDiffer);
    }
    let mut order = vec![0; a.len()];
    for (a, b) in a.into_iter().zip(b) {
        order[a] = b;
    }
    Ok(Some(order))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn orders() {
        let names = |text: &str| text.split(',').map(|n| n.as_bytes().to_vec()).collect::<Vec<_>>();
        let order = |a, b| order_of(&names(a), &names(b));
        assert_eq!(order("a,b,c", "a,b,c"), Ok(None));
        assert_eq!(order("a,b,c", "c,a,b"), Ok(Some(vec![1, 2, 0])));
        assert_eq!(order("a,a", "a,a"), Ok(None));
        for (a, b) in [("a,b", "a"), ("a,b", "a,c"), ("a,b", "a,b,c"), ("a,a,b", "b,a,a"), ("a,b", "A,b")] {
            assert_eq!(order(a, b), Err(Error::ColumnsDiffer), "{a} {b}");
        }
    }
}
