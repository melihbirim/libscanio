//! The best `k` rows by a numeric column, and full sorting by any column.

use std::cmp::Ordering;
use std::thread;

use crate::error::{Error, Result};
use crate::memory::{collect, copy, push, reserve, zeroed};
use crate::number::parse_numeric;
use crate::query::Query;
use crate::row::{OwnedRow, Row};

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

    /// The worst entry, if a new one would have to be better.
    pub(crate) fn worst(&self) -> Option<f64> {
        self.entries.first().filter(|_| self.entries.len() == self.k).map(|e| e.0)
    }

    pub(crate) fn is_better(&self, a: f64, b: f64) -> bool {
        if self.descending { a > b } else { a < b }
    }

    /// An equal key does not replace one that is already held.
    #[inline]
    pub(crate) fn accepts(&self, key: f64) -> bool {
        self.entries.len() < self.k || self.entries.first().is_some_and(|worst| self.is_better(key, worst.0))
    }

    /// The caller has checked [`Best::accepts`].
    pub(crate) fn insert(&mut self, key: f64, value: T) -> Result<()> {
        if self.entries.len() < self.k {
            push(&mut self.entries, (key, value))?;
            if self.entries.len() == self.k {
                for i in (0..self.k / 2).rev() {
                    self.sift_down(i);
                }
            }
        } else {
            self.entries[0] = (key, value);
            self.sift_down(0);
        }
        Ok(())
    }

    /// Entries with equal keys keep their order.
    pub(crate) fn into_sorted(self) -> Result<Vec<(f64, T)>>
    where
        T: Default,
    {
        let mut entries = self.entries;
        let mut order = collect(0..entries.len())?;
        // Not `sort_by`: it aborts if there is no memory for its buffer. Keys are
        // finite, so with the position this order is total.
        order.sort_unstable_by(|&a, &b| {
            let by_key = entries[a].0.partial_cmp(&entries[b].0).unwrap_or(Ordering::Equal);
            (if self.descending { by_key.reverse() } else { by_key }).then(a.cmp(&b))
        });
        collect(order.into_iter().map(|i| std::mem::take(&mut entries[i])))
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
                best.insert(key, q.row().to_owned_row()?)?;
            }
        }
    }
    best.into_sorted()
}

/// All matching rows sorted by `column`: as numbers where both sides are
/// numbers, otherwise as bytes. Equal rows keep their file order.
pub fn order_by(q: &mut Query, column: usize, descending: bool) -> Result<Vec<OwnedRow>> {
    let mut rows = Unsorted::default();
    while q.advance()? {
        rows.push(q.row(), q.field(column), column)?;
    }
    rows.sort(column, descending, 1)
}

#[derive(Default)]
pub(crate) struct Unsorted {
    rows: Vec<OwnedRow>,
    keys: Vec<Option<f64>>,
    /// The text of the column where the rows do not have it.
    hidden: Vec<Vec<u8>>,
}

impl Unsorted {
    /// `field` is the text to sort by, which may be missing in `row`.
    pub(crate) fn push(&mut self, row: Row<'_>, field: Option<&[u8]>, column: usize) -> Result<()> {
        push(&mut self.keys, field.and_then(parse_numeric))?;
        if let (None, Some(field)) = (row.get(column), field) {
            push(&mut self.hidden, copy(field)?)?;
        }
        push(&mut self.rows, row.to_owned_row()?)
    }

    pub(crate) fn append(&mut self, mut other: Unsorted) -> Result<()> {
        reserve(&mut self.rows, other.rows.len())?;
        reserve(&mut self.keys, other.keys.len())?;
        reserve(&mut self.hidden, other.hidden.len())?;
        self.rows.append(&mut other.rows);
        self.keys.append(&mut other.keys);
        self.hidden.append(&mut other.hidden);
        Ok(())
    }

    pub(crate) fn sort(self, column: usize, descending: bool, threads: usize) -> Result<Vec<OwnedRow>> {
        let Unsorted { mut rows, keys, hidden } = self;
        let text = |i: usize| hidden.get(i).map(Vec::as_slice).or(rows[i].get(column)).unwrap_or_default();
        let goes_after = |a: usize, b: usize| {
            let order = match (keys[a], keys[b]) {
                (Some(x), Some(y)) => x.partial_cmp(&y).unwrap_or(Ordering::Equal),
                _ => text(a).cmp(text(b)),
            };
            if descending { order.is_lt() } else { order.is_gt() }
        };
        let order = merge_sort(collect(0..rows.len())?, threads, &goes_after)?;
        collect(order.into_iter().map(|i| std::mem::take(&mut rows[i])))
    }
}

const RUN: usize = 16;

/// Stable. The standard sort may panic when the comparison is not a total
/// order, and a column that mixes numbers and text does not have one.
///
/// The same items are compared whatever the number of threads is, so the result
/// is the same even without a total order.
fn merge_sort(mut items: Vec<usize>, threads: usize, goes_after: &(impl Fn(usize, usize) -> bool + Sync)) -> Result<Vec<usize>> {
    let mut width = RUN;
    while width < items.len().div_ceil(threads) {
        width *= 2;
    }
    let mut other = zeroed(items.len())?;
    let blocks = items.chunks_mut(width).zip(other.chunks_mut(width));
    each_on_a_thread(blocks, |(block, buffer)| sort_block(block, buffer, goes_after))?;
    while width < items.len() {
        let pairs = items.chunks(2 * width).zip(other.chunks_mut(2 * width));
        each_on_a_thread(pairs, |(pair, into)| merge(pair, width, into, goes_after))?;
        std::mem::swap(&mut items, &mut other);
        width *= 2;
    }
    Ok(items)
}

fn each_on_a_thread<T: Send>(items: impl ExactSizeIterator<Item = T>, work: impl Fn(T) + Sync) -> Result<()> {
    if items.len() < 2 {
        items.for_each(work);
        return Ok(());
    }
    thread::scope(|scope| {
        let work = &work;
        for item in items {
            thread::Builder::new().spawn_scoped(scope, move || work(item)).map_err(|_| Error::SystemResources)?;
        }
        Ok(())
    })
}

fn sort_block(items: &mut [usize], buffer: &mut [usize], goes_after: &impl Fn(usize, usize) -> bool) {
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
    let (mut from, mut into) = (items, buffer);
    let mut swapped = false;
    let mut width = RUN;
    while width < from.len() {
        for (pair, into) in from.chunks(2 * width).zip(into.chunks_mut(2 * width)) {
            merge(pair, width, into, goes_after);
        }
        std::mem::swap(&mut from, &mut into);
        swapped = !swapped;
        width *= 2;
    }
    if swapped {
        into.copy_from_slice(from);
    }
}

/// Merges the first `width` items of `pair` with the rest.
fn merge(pair: &[usize], width: usize, into: &mut [usize], goes_after: &impl Fn(usize, usize) -> bool) {
    let (mut a, mut b) = pair.split_at(width.min(pair.len()));
    let mut at = 0;
    while let ([x, a_rest @ ..], [y, b_rest @ ..]) = (a, b) {
        if goes_after(*x, *y) {
            into[at] = *y;
            b = b_rest;
        } else {
            into[at] = *x;
            a = a_rest;
        }
        at += 1;
    }
    into[at..at + a.len()].copy_from_slice(a);
    into[at + a.len()..].copy_from_slice(b);
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn merge_sort_is_stable_at_every_size() {
        for n in 0..200usize {
            let keys: Vec<usize> = (0..n).map(|i| i * 7919 % 13).collect();
            let mut want: Vec<usize> = (0..n).collect();
            want.sort_by_key(|&i| keys[i]);
            for threads in [1, 2, 3, 8] {
                let got = merge_sort((0..n).collect(), threads, &|a, b| keys[a] > keys[b]);
                assert_eq!(got, Ok(want.clone()));
                // Not an order at all, and still the same with every number of threads.
                let odd = |a: usize, b: usize| (keys[a] * 5 + keys[b] * 3) % 7 > 3;
                assert_eq!(merge_sort((0..n).collect(), threads, &odd), merge_sort((0..n).collect(), 1, &odd));
            }
        }
    }
}
