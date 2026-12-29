//! Sum, count, min, max and average of a column, over all rows or per group.

use std::collections::HashMap;

use crate::error::Result;
use crate::number::parse_numeric;
use crate::query::Query;

#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct Aggregate {
    /// How many values were numbers. The others are left out.
    pub count: usize,
    pub sum: f64,
    pub min: Option<f64>,
    pub max: Option<f64>,
}

impl Aggregate {
    #[inline]
    pub(crate) fn add(&mut self, v: f64) {
        self.count += 1;
        self.sum += v;
        if self.min.is_none_or(|m| v < m) {
            self.min = Some(v);
        }
        if self.max.is_none_or(|m| v > m) {
            self.max = Some(v);
        }
    }

    pub fn avg(&self) -> Option<f64> {
        (self.count > 0).then(|| self.sum / self.count as f64)
    }
}

pub fn aggregate(q: &mut Query, column: usize) -> Result<Aggregate> {
    let mut a = Aggregate::default();
    while q.advance()? {
        if let Some(v) = q.row().get(column).and_then(parse_numeric) {
            a.add(v);
        }
    }
    Ok(a)
}

/// Groups in the order they first appear.
#[derive(Debug, Default)]
pub struct Groups {
    index: HashMap<Vec<u8>, usize>,
    entries: Vec<(Vec<u8>, Aggregate)>,
}

impl Groups {
    pub fn entries(&self) -> &[(Vec<u8>, Aggregate)] {
        &self.entries
    }

    pub fn into_entries(self) -> Vec<(Vec<u8>, Aggregate)> {
        self.entries
    }

    /// The position of `key`, added if it is new.
    #[inline]
    pub(crate) fn position(&mut self, key: &[u8]) -> usize {
        if let Some(&i) = self.index.get(key) {
            return i;
        }
        let i = self.entries.len();
        self.index.insert(key.to_vec(), i);
        self.entries.push((key.to_vec(), Aggregate::default()));
        i
    }

    #[inline]
    pub(crate) fn add(&mut self, position: usize, v: f64) {
        self.entries[position].1.add(v);
    }
}

/// Rows without the group column are left out. A group whose values are all
/// text has a count of zero.
pub fn group_by(q: &mut Query, group_column: usize, agg_column: usize) -> Result<Groups> {
    let mut groups = Groups::default();
    while q.advance()? {
        let row = q.row();
        let Some(key) = row.get(group_column) else { continue };
        let i = groups.position(key);
        if let Some(v) = row.get(agg_column).and_then(parse_numeric) {
            groups.add(i, v);
        }
    }
    Ok(groups)
}
