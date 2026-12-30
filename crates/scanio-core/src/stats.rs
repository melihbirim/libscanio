//! What is in each column, and how often each value of one column occurs.

use std::cmp::Ordering;
use std::collections::HashSet;

use crate::aggregate::Groups;
use crate::error::Result;
use crate::json::JsonHeader;
use crate::memory::{append, collect};
use crate::ndjson::{NdjsonOptions, NdjsonScanner};
use crate::number::parse_numeric;
use crate::query::Query;
use crate::validate::{is_boolean, is_datetime, is_integer};

/// Every value of `column` and in how many rows it is, most frequent first, then
/// in the order they first appear. A missing field counts as an empty one.
pub fn frequencies(q: &mut Query, column: usize) -> Result<Vec<(Vec<u8>, usize)>> {
    let mut groups = Groups::default();
    while q.advance()? {
        groups.tally(q.field(column).unwrap_or_default(), 1)?;
    }
    most_frequent(groups)
}

pub(crate) fn most_frequent(groups: Groups) -> Result<Vec<(Vec<u8>, usize)>> {
    let mut entries = groups.into_entries();
    let mut order = collect(0..entries.len())?;
    order.sort_unstable_by(|&a, &b| entries[b].1.count.cmp(&entries[a].1.count).then(a.cmp(&b)));
    collect(order.into_iter().map(|i| {
        let (value, a) = std::mem::take(&mut entries[i]);
        (value, a.count)
    }))
}

/// The values of a column. Which type it has depends on every value that is not
/// empty: the first of integer, float, boolean and datetime that all of them
/// are, as [`crate::Validator`] sees it, or else string.
#[derive(Clone, Debug, PartialEq)]
pub struct ColumnStats {
    /// How many values are not empty.
    pub count: usize,
    pub empty: usize,
    sum: f64,
    integer: bool,
    number: bool,
    boolean: bool,
    datetime: bool,
    /// The first of the smallest and of the largest values, as they are in the
    /// file. Only for numbers and datetimes.
    range: Option<(Vec<u8>, Vec<u8>)>,
}

impl Default for ColumnStats {
    fn default() -> Self {
        ColumnStats { count: 0, empty: 0, sum: 0.0, integer: true, number: true, boolean: true, datetime: true, range: None }
    }
}

impl ColumnStats {
    pub fn type_name(&self) -> &'static str {
        match self {
            _ if self.count == 0 => "empty",
            _ if self.integer => "integer",
            _ if self.number => "float",
            _ if self.boolean => "boolean",
            _ if self.datetime => "datetime",
            _ => "string",
        }
    }

    pub fn is_number(&self) -> bool {
        self.count > 0 && self.number
    }

    /// The smallest and the largest value of a column of numbers or datetimes.
    /// Datetimes are compared as text.
    pub fn range(&self) -> Option<(&[u8], &[u8])> {
        self.range.as_ref().map(|(min, max)| (&min[..], &max[..]))
    }

    /// Of a column of numbers.
    pub fn avg(&self) -> Option<f64> {
        self.is_number().then(|| self.sum / self.count as f64)
    }

    /// No values yet, but what the column can no longer be.
    pub(crate) fn kinds(&self) -> ColumnStats {
        let ColumnStats { integer, number, boolean, datetime, .. } = *self;
        ColumnStats { integer, number, boolean, datetime, ..Default::default() }
    }

    fn has_range(&self) -> bool {
        self.number || self.datetime
    }

    /// Takes in a value. Returns it if it is a number that belongs in the sum:
    /// sums are made in file order, so they do not depend on the threads.
    #[inline]
    pub(crate) fn add(&mut self, value: &[u8]) -> Result<Option<f64>> {
        if value.is_empty() {
            self.empty += 1;
            return Ok(None);
        }
        self.count += 1;
        let number = if self.number { parse_numeric(value) } else { None };
        self.number = number.is_some();
        self.integer = self.integer && self.number && is_integer(value);
        self.boolean = self.boolean && is_boolean(value);
        self.datetime = self.datetime && is_datetime(value);
        self.widen(value, value, number.map(|n| (n, n)))?;
        Ok(number)
    }

    pub(crate) fn add_to_sum(&mut self, number: f64) {
        self.sum += number;
    }

    /// Takes in what comes after it in the file, without the sum.
    pub(crate) fn merge(&mut self, next: &ColumnStats) -> Result<()> {
        self.count += next.count;
        self.empty += next.empty;
        self.integer &= next.integer;
        self.number &= next.number;
        self.boolean &= next.boolean;
        self.datetime &= next.datetime;
        match next.range() {
            Some((min, max)) => self.widen(min, max, None),
            None if next.count > 0 => self.widen(b"", b"", None),
            None => Ok(()),
        }
    }

    /// Makes the range include `min` and `max`. `numbers` are their values, if
    /// they have been parsed.
    fn widen(&mut self, min: &[u8], max: &[u8], numbers: Option<(f64, f64)>) -> Result<()> {
        if !self.number {
            self.sum = 0.0;
        }
        if !self.has_range() {
            self.range = None;
            return Ok(());
        }
        let number = self.number;
        let (low, high) = numbers.unwrap_or_else(|| (value_of(min), value_of(max)));
        match &mut self.range {
            None => {
                let mut range = (Vec::new(), Vec::new());
                append(&mut range.0, min)?;
                append(&mut range.1, max)?;
                self.range = Some(range);
            }
            Some((smallest, largest)) => {
                if compare(min, low, smallest, number).is_lt() {
                    replace(smallest, min)?;
                }
                if compare(max, high, largest, number).is_gt() {
                    replace(largest, max)?;
                }
            }
        }
        Ok(())
    }
}

fn replace(old: &mut Vec<u8>, new: &[u8]) -> Result<()> {
    old.clear();
    append(old, new)
}

fn value_of(text: &[u8]) -> f64 {
    parse_numeric(text).unwrap_or(0.0)
}

/// `value` is the number that `a` is, if they are `numbers`.
#[inline]
fn compare(a: &[u8], value: f64, b: &[u8], numbers: bool) -> Ordering {
    if !numbers {
        return a.cmp(b);
    }
    match value.partial_cmp(&value_of(b)) {
        // Long whole numbers, such as ids, can differ although their floats are equal.
        Some(Ordering::Equal) | None if value.abs() >= 9e15 && is_integer(a) && is_integer(b) => {
            let digits = |s: &[u8]| s.iter().position(|c| matches!(c, b'1'..=b'9')).unwrap_or(s.len());
            let (x, y) = (&a[digits(a)..], &b[digits(b)..]);
            let by_size = x.len().cmp(&y.len()).then_with(|| x.cmp(y));
            if value < 0.0 { by_size.reverse() } else { by_size }
        }
        order => order.unwrap_or(Ordering::Equal),
    }
}

/// Statistics of the first `n` columns.
pub fn stats(q: &mut Query, n: usize) -> Result<Vec<ColumnStats>> {
    let mut columns = vec![ColumnStats::default(); n];
    while q.advance()? {
        for (i, column) in columns.iter_mut().enumerate() {
            if let Some(number) = column.add(q.field(i).unwrap_or_default())? {
                column.add_to_sum(number);
            }
        }
    }
    Ok(columns)
}

/// More columns than this are not looked for: then the keys are more likely data
/// than names.
const MAX_SAMPLED: usize = 1000;

/// The columns that records in `start`, the first part of a JSON input, have and
/// the first record does not. The last record of `start` may be cut off.
pub fn sample_columns(start: &[u8]) -> Vec<Vec<u8>> {
    let mut found = Vec::new();
    let Ok(mut records) = NdjsonScanner::from_bytes(start, NdjsonOptions::default()) else { return found };
    let mut known: HashSet<Vec<u8>> = records.header().iter().cloned().collect();
    while let Ok(true) = records.advance() {
        let Ok(header) = JsonHeader::from_object(records.line()) else { break };
        for name in header.names {
            if found.len() < MAX_SAMPLED && !name.is_empty() && known.insert(name.clone()) {
                found.push(name);
            }
        }
    }
    found
}
