//! A borrowed row.

use crate::error::Result;
use crate::memory::{reserve, with_room};

/// High bit of [`Span::start`]: the field lives in the side buffer, not in the
/// record.
const ALT: usize = 1 << (usize::BITS - 1);

/// The next bit: text followed the closing quote. Only for fields in the side buffer.
const TEXT_AFTER_QUOTE: usize = 1 << (usize::BITS - 2);

/// Where one field is.
#[derive(Clone, Copy, Debug, Default)]
pub(crate) struct Span {
    start: usize,
    len: usize,
}

impl Span {
    pub(crate) const EMPTY: Span = Span { start: 0, len: 0 };

    #[inline]
    pub(crate) fn line(start: usize, end: usize) -> Span {
        Span { start, len: end - start }
    }

    #[inline]
    pub(crate) fn alt(start: usize, end: usize) -> Span {
        Span { start: start | ALT, len: end - start }
    }

    pub(crate) fn with_text_after_quote(self) -> Span {
        Span { start: self.start | TEXT_AFTER_QUOTE, ..self }
    }
}

/// One record. Fields point into the read buffer, or into a side buffer when
/// they had to be unescaped. Valid until the source advances.
#[derive(Clone, Copy, Debug)]
pub struct Row<'a> {
    line: &'a [u8],
    alt: &'a [u8],
    spans: &'a [Span],
}

impl<'a> Row<'a> {
    #[inline]
    pub(crate) fn new(line: &'a [u8], alt: &'a [u8], spans: &'a [Span]) -> Row<'a> {
        Row { line, alt, spans }
    }

    #[inline]
    pub(crate) fn parts(&self) -> (&'a [u8], &'a [u8], &'a [Span]) {
        (self.line, self.alt, self.spans)
    }

    /// Only the first `n` fields.
    #[inline]
    pub(crate) fn head(&self, n: usize) -> Row<'a> {
        Row { spans: &self.spans[..n.min(self.spans.len())], ..*self }
    }

    /// The fields in `columns`. A missing one is empty. `spans` is only used for its
    /// memory.
    #[inline]
    pub(crate) fn project<'b>(&self, columns: &[usize], spans: &'b mut Vec<Span>) -> Result<Row<'b>>
    where
        'a: 'b,
    {
        spans.clear();
        reserve(spans, columns.len())?;
        spans.extend(columns.iter().map(|&c| self.spans.get(c).copied().unwrap_or(Span::EMPTY)));
        Ok(Row { spans, ..*self })
    }

    #[inline]
    pub fn len(&self) -> usize {
        self.spans.len()
    }

    pub fn is_empty(&self) -> bool {
        self.spans.is_empty()
    }

    /// The field at `index`, or `None` if this row is shorter than that.
    #[inline]
    pub fn get(&self, index: usize) -> Option<&'a [u8]> {
        self.spans.get(index).map(|s| self.resolve(*s))
    }

    #[inline]
    pub(crate) fn resolve(&self, s: Span) -> &'a [u8] {
        if s.start & ALT == 0 {
            &self.line[s.start..s.start + s.len]
        } else {
            let start = s.start & !(ALT | TEXT_AFTER_QUOTE);
            &self.alt[start..start + s.len]
        }
    }

    /// The fields that go on after their closing quote, as in `"a"b`.
    #[inline]
    pub(crate) fn with_text_after_quote(&self) -> impl Iterator<Item = usize> + '_ {
        // Such a field is in the side buffer.
        let spans = if self.alt.is_empty() { &[] } else { self.spans };
        spans.iter().enumerate().filter(|(_, s)| s.start & ALT != 0 && s.start & TEXT_AFTER_QUOTE != 0).map(|(i, _)| i)
    }

    #[inline]
    pub fn iter(&self) -> impl ExactSizeIterator<Item = &'a [u8]> + Clone + '_ {
        self.spans.iter().map(|s| self.resolve(*s))
    }

    pub fn to_owned_row(&self) -> Result<OwnedRow> {
        let mut row = OwnedRow { data: with_room(self.iter().map(<[u8]>::len).sum())?, ends: with_room(self.len())? };
        for f in self.iter() {
            row.data.extend_from_slice(f);
            row.ends.push(row.data.len());
        }
        Ok(row)
    }
}

/// A copy of a row, in two allocations however many fields it has.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct OwnedRow {
    data: Vec<u8>,
    ends: Vec<usize>,
}

impl OwnedRow {
    pub(crate) fn bytes(&self) -> usize {
        self.data.len() + size_of_val(&self.ends[..])
    }

    pub fn len(&self) -> usize {
        self.ends.len()
    }

    pub fn is_empty(&self) -> bool {
        self.ends.is_empty()
    }

    pub fn get(&self, index: usize) -> Option<&[u8]> {
        let end = *self.ends.get(index)?;
        let start = if index == 0 { 0 } else { self.ends[index - 1] };
        Some(&self.data[start..end])
    }

    pub fn iter(&self) -> impl ExactSizeIterator<Item = &[u8]> + Clone {
        (0..self.len()).map(|i| self.get(i).unwrap_or_default())
    }
}
