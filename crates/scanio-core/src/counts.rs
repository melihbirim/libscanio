//! How often each value occurs, with little memory per different value.

use std::hash::{BuildHasher, RandomState};

use crate::error::{Error, Result};
use crate::memory::{append, collect, push, zeroed};

/// Values in the order they first appear, back to back in one buffer.
#[derive(Default)]
pub(crate) struct Counts {
    bytes: Vec<u8>,
    entries: Vec<Entry>,
    /// A hash table: part of the hash, and the position in `entries` plus one.
    /// Zero is free. The length is a power of two, or zero.
    slots: Vec<(u32, u32)>,
    hasher: RandomState,
}

struct Entry {
    end: usize,
    count: usize,
}

impl Counts {
    fn value(&self, i: usize) -> &[u8] {
        let start = i.checked_sub(1).map_or(0, |before| self.entries[before].end);
        &self.bytes[start..self.entries[i].end]
    }

    /// Counts `value` another `n` times.
    #[inline]
    pub(crate) fn add(&mut self, value: &[u8], n: usize) -> Result<()> {
        // At most three of four are used, so there is always a free one.
        if self.entries.len() >= self.slots.len() / 4 * 3 {
            self.grow()?;
        }
        let hash = self.hasher.hash_one(value);
        let mask = self.slots.len() - 1;
        let mut at = hash as usize & mask;
        loop {
            let (tag, position) = self.slots[at];
            if position == 0 {
                break;
            }
            let i = position as usize - 1;
            if tag == tag_of(hash) && self.value(i) == value {
                self.entries[i].count += n;
                return Ok(());
            }
            at = (at + 1) & mask;
        }
        let position = u32::try_from(self.entries.len() + 1).map_err(|_| Error::OutOfMemory)?;
        append(&mut self.bytes, value)?;
        push(&mut self.entries, Entry { end: self.bytes.len(), count: n })?;
        self.slots[at] = (tag_of(hash), position);
        Ok(())
    }

    fn grow(&mut self) -> Result<()> {
        let mut slots = zeroed((self.slots.len() * 2).max(16))?;
        let mask = slots.len() - 1;
        for i in 0..self.entries.len() {
            let hash = self.hasher.hash_one(self.value(i));
            let mut at = hash as usize & mask;
            while slots[at] != (0, 0) {
                at = (at + 1) & mask;
            }
            slots[at] = (tag_of(hash), i as u32 + 1);
        }
        self.slots = slots;
        Ok(())
    }

    pub(crate) fn merge(&mut self, next: &Counts) -> Result<()> {
        (0..next.entries.len()).try_for_each(|i| self.add(next.value(i), next.entries[i].count))
    }

    pub(crate) fn sorted(mut self) -> Result<Frequencies> {
        self.slots = Vec::new();
        let mut order = collect(0..self.entries.len())?;
        order.sort_unstable_by(|&a, &b| self.entries[b].count.cmp(&self.entries[a].count).then(a.cmp(&b)));
        Ok(Frequencies { counts: self, order })
    }
}

/// The half that does not choose the slot.
fn tag_of(hash: u64) -> u32 {
    (hash >> 32) as u32
}

/// Every value and in how many rows it is, most frequent first, then in the
/// order they first appear.
pub struct Frequencies {
    counts: Counts,
    order: Vec<usize>,
}

impl Frequencies {
    pub fn iter(&self) -> impl ExactSizeIterator<Item = (&[u8], usize)> {
        self.order.iter().map(|&i| (self.counts.value(i), self.counts.entries[i].count))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn counts_many_values() {
        let mut counts = Counts::default();
        for round in 0..3 {
            for i in 0..5000 {
                if i % 3 >= round {
                    counts.add(if i == 0 { String::new() } else { i.to_string() }.as_bytes(), 1).unwrap();
                }
            }
        }
        let sorted = counts.sorted().unwrap();
        let mut want: Vec<(usize, usize)> = (0..5000).map(|i| (i, i % 3 + 1)).collect();
        want.sort_by_key(|&(_, n)| 3 - n);
        let got: Vec<_> = sorted.iter().map(|(v, n)| (std::str::from_utf8(v).unwrap().parse().unwrap_or(0), n)).collect();
        assert_eq!(got, want);
        assert_eq!(Counts::default().sorted().unwrap().iter().len(), 0);
    }
}
