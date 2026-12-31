//! What is in each column, and how often each value of one column occurs.

use std::sync::Arc;

use std::cmp::Ordering;

use crate::counts::{Counts, Frequencies};
use crate::error::Result;
use crate::json::JsonHeader;
use crate::late::LateColumns;
use crate::memory::{append, push};
use crate::number::parse_numeric;
use crate::query::Query;
use crate::row::Row;
use crate::validate::{is_boolean, is_datetime, is_integer};

/// Every value of `column` and in how many rows it is. A missing field counts as
/// an empty one.
pub fn frequencies(q: &mut Query, column: usize) -> Result<Frequencies> {
    let mut counts = Counts::default();
    while q.advance()? {
        counts.add(q.field(column).unwrap_or_default(), 1)?;
    }
    counts.sorted()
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

    /// Takes in `n` texts of no other type.
    pub(crate) fn add_text(&mut self, n: usize) {
        if n > 0 {
            let (count, empty) = (self.count + n, self.empty);
            *self = ColumnStats { count, empty, integer: false, number: false, boolean: false, datetime: false, sum: 0.0, range: None };
        }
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

/// The statistics of a column on the way to being complete.
#[derive(Default)]
pub(crate) struct Values {
    pub(crate) stats: ColumnStats,
    /// Numbers that are not in the sum yet.
    numbers: Vec<f64>,
}

impl Values {
    /// Sums are made in file order. So a block that is not the first one keeps its
    /// numbers.
    #[inline]
    pub(crate) fn add(&mut self, value: &[u8], keep_numbers: bool) -> Result<()> {
        match self.stats.add(value)? {
            Some(number) if keep_numbers => push(&mut self.numbers, number),
            Some(number) => {
                self.stats.sum += number;
                Ok(())
            }
            None => Ok(()),
        }
    }

    pub(crate) fn merge(&mut self, next: Values) -> Result<()> {
        self.stats.merge(&next.stats)?;
        if self.stats.is_number() {
            next.numbers.into_iter().for_each(|v| self.stats.sum += v);
        }
        Ok(())
    }
}

/// The statistics of every column on the way to being complete.
pub(crate) struct Table {
    rows: usize,
    columns: Vec<Values>,
    /// For JSON.
    late: Option<LateColumns>,
    keep_numbers: bool,
}

impl Table {
    pub(crate) fn new(n_columns: usize, header: Option<&JsonHeader>) -> Result<Table> {
        let late = header.map(|h| LateColumns::new(h, false)).transpose()?;
        Ok(Table { rows: 0, columns: (0..n_columns).map(|_| Values::default()).collect(), late, keep_numbers: false })
    }

    /// What the values of each column can still be.
    pub(crate) fn kinds(&self) -> Arc<[ColumnStats]> {
        self.columns.iter().map(|c| c.stats.kinds()).collect()
    }

    /// For rows that come after those of a table with these `kinds`.
    pub(crate) fn after(kinds: &[ColumnStats], header: Option<&JsonHeader>) -> Result<Table> {
        let late = header.map(|h| LateColumns::new(h, true)).transpose()?;
        // A column that has text already needs no numbers.
        let columns = kinds.iter().map(|kinds| Values { stats: kinds.kinds(), numbers: Vec::new() }).collect();
        Ok(Table { rows: 0, columns, late, keep_numbers: true })
    }

    /// `usual`: a JSON record with the keys of the first one and no others.
    #[inline]
    pub(crate) fn add(&mut self, row: Row<'_>, usual: bool) -> Result<()> {
        self.rows += 1;
        for (i, column) in self.columns.iter_mut().enumerate() {
            column.add(row.get(i).unwrap_or_default(), self.keep_numbers)?;
        }
        match &mut self.late {
            Some(late) => late.add(row.parts().0, usual),
            None => Ok(()),
        }
    }

    pub(crate) fn merge(&mut self, next: Table) -> Result<()> {
        self.rows += next.rows;
        for (column, next) in self.columns.iter_mut().zip(next.columns) {
            column.merge(next)?;
        }
        match (&mut self.late, next.late) {
            (Some(late), Some(next)) => late.merge(next),
            _ => Ok(()),
        }
    }

    pub(crate) fn finish(self, names: &[Vec<u8>]) -> Vec<(Vec<u8>, ColumnStats)> {
        let known = names.iter().cloned().zip(self.columns.into_iter().map(|c| c.stats));
        let mut all: Vec<_> = known.chain(self.late.into_iter().flat_map(LateColumns::into_columns)).collect();
        for (_, c) in &mut all {
            c.empty = self.rows - c.count;
        }
        all
    }
}

/// Every column with its name: those of the header, and then the JSON columns
/// that only later records have. Of those, only the rows that match the
/// predicates are looked at.
pub fn stats(q: &mut Query) -> Result<Vec<(Vec<u8>, ColumnStats)>> {
    let mut table = Table::new(q.header().len(), q.json_header())?;
    while q.advance()? {
        table.add(q.whole_row(), q.is_usual())?;
    }
    Ok(table.finish(q.header()))
}
