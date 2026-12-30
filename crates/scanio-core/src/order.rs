//! The best `k` rows by a numeric column, and full sorting by any column.

use std::cmp::Ordering;

use crate::error::Result;
use crate::number::parse_numeric;
use crate::query::Query;
use crate::row::OwnedRow;

/// Holds the best `k` entries. Once full it is a heap with the worst at the
/// top, so memory depends on `k` and not on the number of rows.
pub(crate) struct Best<T> {
    entries: Vec<(f64, T)>,
    k: usize,
    descending: bool,
}

impl<T> Best<T> {
    pub(crate) fn new(k: usize, descending: bool) -> Best<T> {
        Best { entries: Vec::new(), k, descending }
    }

    fn is_better(&self, a: f64, b: f64) -> bool {
        if self.descending { a > b } else { a < b }
    }

    /// An equal key does not replace one that is already held.
    #[inline]
    pub(crate) fn accepts(&self, key: f64) -> bool {
        self.entries.len() < self.k || self.entries.first().is_some_and(|worst| self.is_better(key, worst.0))
    }

    /// The caller has checked [`Best::accepts`].
    pub(crate) fn insert(&mut self, key: f64, value: T) {
        if self.entries.len() < self.k {
            self.entries.push((key, value));
            if self.entries.len() == self.k {
                for i in (0..self.k / 2).rev() {
                    self.sift_down(i);
                }
            }
        } else {
            self.entries[0] = (key, value);
            self.sift_down(0);
        }
    }

    pub(crate) fn into_sorted(self) -> Vec<(f64, T)> {
        let mut out = self.entries;
        // Keys are finite, so this order is total.
        out.sort_by(|a, b| {
            let order = a.0.partial_cmp(&b.0).unwrap_or(Ordering::Equal);
            if self.descending { order.reverse() } else { order }
        });
        out
    }

    fn sift_down(&mut self, mut at: usize) {
        loop {
            let mut worst = at;
            for child in [2 * at + 1, 2 * at + 2] {
                if child < self.entries.len() && self.is_better(self.entries[worst].0, self.entries[child].0) {
                    worst = child;
                }
            }
            if worst == at {
                return;
            }
            self.entries.swap(at, worst);
            at = worst;
        }
    }
}

/// Rows whose column is not a number are left out.
pub fn top_k(q: &mut Query, column: usize, k: usize, descending: bool) -> Result<Vec<(f64, OwnedRow)>> {
    let mut best = Best::new(k, descending);
    while q.advance()? {
        if let Some(key) = q.field(column).and_then(parse_numeric) {
            if best.accepts(key) {
                best.insert(key, q.row().to_owned_row());
            }
        }
    }
    Ok(best.into_sorted())
}

/// All matching rows sorted by `column`: as numbers where both sides are
/// numbers, otherwise as bytes. Equal rows keep their file order.
pub fn order_by(q: &mut Query, column: usize, descending: bool) -> Result<Vec<OwnedRow>> {
    let mut rows = Vec::new();
    let mut keys = Vec::new();
    // The text of the column where the rows do not have it.
    let mut hidden: Vec<Vec<u8>> = Vec::new();
    while q.advance()? {
        let (row, field) = (q.row(), q.field(column));
        keys.push(field.and_then(parse_numeric));
        if row.len() <= column && field.is_some() {
            hidden.push(field.unwrap_or_default().to_vec());
        }
        rows.push(row.to_owned_row());
    }
    let text = |i: usize| hidden.get(i).map(Vec::as_slice).or(rows[i].get(column)).unwrap_or_default();

    let goes_after = |a: usize, b: usize| {
        let order = match (keys[a], keys[b]) {
            (Some(x), Some(y)) => x.partial_cmp(&y).unwrap_or(Ordering::Equal),
            _ => text(a).cmp(text(b)),
        };
        if descending { order.is_lt() } else { order.is_gt() }
    };
    let order = merge_sort((0..rows.len()).collect(), &goes_after);
    Ok(order.into_iter().map(|i| std::mem::take(&mut rows[i])).collect())
}

/// Stable. The standard sort may panic when the comparison is not a total
/// order, and a column that mixes numbers and text does not have one.
fn merge_sort(mut items: Vec<usize>, goes_after: &impl Fn(usize, usize) -> bool) -> Vec<usize> {
    const RUN: usize = 16;
    for run in items.chunks_mut(RUN) {
        for i in 1..run.len() {
            let item = run[i];
            let mut j = i;
            while j > 0 && goes_after(run[j - 1], item) {
                run[j] = run[j - 1];
                j -= 1;
            }
            run[j] = item;
        }
    }
    let mut from = items;
    let mut into = Vec::with_capacity(from.len());
    let mut width = RUN;
    while width < from.len() {
        into.clear();
        for pair in from.chunks(2 * width) {
            let (mut a, mut b) = pair.split_at(width.min(pair.len()));
            while let ([x, a_rest @ ..], [y, b_rest @ ..]) = (a, b) {
                if goes_after(*x, *y) {
                    into.push(*y);
                    b = b_rest;
                } else {
                    into.push(*x);
                    a = a_rest;
                }
            }
            into.extend_from_slice(a);
            into.extend_from_slice(b);
        }
        std::mem::swap(&mut from, &mut into);
        width *= 2;
    }
    from
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn merge_sort_is_stable_at_every_size() {
        for n in 0..200usize {
            let keys: Vec<usize> = (0..n).map(|i| i * 7919 % 13).collect();
            let got = merge_sort((0..n).collect(), &|a, b| keys[a] > keys[b]);
            let mut want: Vec<usize> = (0..n).collect();
            want.sort_by_key(|&i| keys[i]);
            assert_eq!(got, want);
        }
    }
}
