//! Statistics of the JSON columns that the first record does not have.

use std::collections::HashMap;

use crate::error::{Error, Result};
use crate::json::{next_member, object_start, read_string, read_value, skip_object, JsonHeader, Member, Value, MAX_DEPTH, MAX_PREFIX};
use crate::memory::{copy, push};
use crate::row::{Row, Span};
use crate::stats::{ColumnStats, Values};

/// With more different keys than this they are data and not names.
pub const MAX_KEYS: usize = 100_000;

/// A key, by its full name.
struct Key {
    name: Vec<u8>,
    /// It is a column of the first record, or was asked for by name: others count
    /// its values.
    known: bool,
    values: Values,
    /// It had a value that is not an object and not null.
    has_value: bool,
    /// It had an object with members.
    has_members: bool,
    /// Where its value in the record `record` is in `LateColumns::current`.
    record: usize,
    at: usize,
}

/// Finds out about every key of the records it is given. Of a key that comes
/// twice in a record the last value counts, as in a query.
pub(crate) struct LateColumns {
    keys: Vec<Key>,
    by_name: HashMap<Vec<u8>, usize>,
    /// How many of `keys` are from the header. The objects of the first record
    /// are the last `objects` of those.
    header: usize,
    objects: usize,
    /// The members of each object: the key, and the object that it leads to or
    /// zero. The first one is the record.
    nodes: Vec<HashMap<Vec<u8>, (usize, usize)>>,
    current: Vec<(usize, Span)>,
    decoded: Vec<u8>,
    records: usize,
    /// Records with the keys of the first one and no others.
    usual: usize,
    keep_numbers: bool,
}

impl LateColumns {
    pub(crate) fn new(header: &JsonHeader, keep_numbers: bool) -> Result<LateColumns> {
        let mut late = LateColumns {
            keys: Vec::new(),
            by_name: HashMap::new(),
            // No limit for the keys of the header.
            header: usize::MAX,
            objects: 0,
            nodes: vec![HashMap::new()],
            current: Vec::new(),
            decoded: Vec::new(),
            records: 0,
            usual: 0,
            keep_numbers,
        };
        for name in &header.names {
            let i = late.key(name)?;
            late.keys[i].known = true;
        }
        let columns = late.keys.len();
        for name in header.objects() {
            let i = late.key(&name)?;
            late.keys[i].has_members = true;
        }
        late.header = late.keys.len();
        late.objects = late.header - columns;
        Ok(late)
    }

    /// The key called `name`, added if it is new.
    fn key(&mut self, name: &[u8]) -> Result<usize> {
        if let Some(&i) = self.by_name.get(name) {
            return Ok(i);
        }
        let i = self.keys.len();
        if i.saturating_sub(self.header) >= MAX_KEYS {
            return Err(Error::TooManyFields);
        }
        let key = Key {
            name: copy(name)?,
            known: false,
            values: Values::default(),
            has_value: false,
            has_members: false,
            record: 0,
            at: 0,
        };
        self.by_name.try_reserve(1).map_err(|_| Error::OutOfMemory)?;
        self.by_name.insert(copy(name)?, i);
        push(&mut self.keys, key)?;
        Ok(i)
    }

    /// `usual`: it has the keys of the first record and no others.
    #[inline]
    pub(crate) fn add(&mut self, record: &[u8], usual: bool) -> Result<()> {
        if usual {
            self.usual += 1;
            return Ok(());
        }
        self.records += 1;
        self.current.clear();
        self.decoded.clear();
        self.object(record, object_start(record)?, 1, 0, None).map_err(|e| match e {
            Error::OutOfMemory | Error::TooManyFields => e,
            _ => Error::InvalidJson,
        })?;
        let row = Row::new(record, &self.decoded, &[]);
        for &(i, span) in &self.current {
            self.keys[i].values.add(row.resolve(span), self.keep_numbers)?;
        }
        Ok(())
    }

    /// Reads the object at `open`, which `parent` leads to. Returns the position
    /// after it and whether it has members.
    fn object(&mut self, line: &[u8], open: usize, depth: usize, node: usize, parent: Option<usize>) -> Result<(usize, bool)> {
        if depth > MAX_DEPTH {
            return Err(Error::TooDeep);
        }
        let mut pos = open + 1;
        let mut any = false;
        loop {
            let (start, end, colon) = match next_member(line, pos)? {
                Member::End(after) => return Ok((after, any)),
                Member::At(start, end, colon) => (start, end, colon),
            };
            any = true;
            let span = read_string(line, start, end, &mut self.decoded)?;
            let key = Row::new(line, &self.decoded, &[]).resolve(span);
            let (i, inner) = match self.nodes[node].get(key) {
                Some(&found) => found,
                None => {
                    let key = copy(key)?;
                    let name = match parent {
                        Some(p) => [&self.keys[p].name, &b"."[..], &key].concat(),
                        None => copy(&key)?,
                    };
                    let i = self.key(&name)?;
                    self.nodes[node].insert(key, (i, 0));
                    (i, 0)
                }
            };
            let (value, after) = read_value(line, colon, depth, &mut self.decoded)?;
            pos = after;
            let span = match value {
                Value::Text(span) => {
                    self.keys[i].has_value = true;
                    span
                }
                Value::Null => Span::EMPTY,
                Value::Object(at) if self.keys[i].name.len() > MAX_PREFIX => {
                    pos = skip_object(line, at, depth + 1)?;
                    self.keys[i].has_value = true;
                    Span::line(at, pos)
                }
                Value::Object(at) => {
                    let inner = if inner > 0 { inner } else { self.add_node(line, node, (start, end), i)? };
                    let has_members;
                    (pos, has_members) = self.object(line, at, depth + 1, inner, Some(i))?;
                    self.keys[i].has_members |= has_members;
                    Span::line(at, pos)
                }
            };
            let key = &mut self.keys[i];
            if key.known {
                continue;
            }
            if key.record == self.records {
                self.current[key.at].1 = span;
            } else {
                (key.record, key.at) = (self.records, self.current.len());
                push(&mut self.current, (i, span))?;
            }
        }
    }

    /// The members of the object under the key that is at `(start, end)`.
    fn add_node(&mut self, line: &[u8], node: usize, (start, end): (usize, usize), i: usize) -> Result<usize> {
        let inner = self.nodes.len();
        push(&mut self.nodes, HashMap::new())?;
        let from = self.decoded.len();
        let span = read_string(line, start, end, &mut self.decoded)?;
        let key = copy(Row::new(line, &self.decoded, &[]).resolve(span))?;
        self.decoded.truncate(from);
        self.nodes[node].insert(key, (i, inner));
        Ok(inner)
    }

    /// Takes in the records after its own.
    pub(crate) fn merge(&mut self, next: LateColumns) -> Result<()> {
        self.usual += next.usual;
        for key in next.keys {
            let i = self.key(&key.name)?;
            let own = &mut self.keys[i];
            own.has_value |= key.has_value;
            own.has_members |= key.has_members;
            own.values.merge(key.values)?;
        }
        Ok(())
    }

    /// The columns in the order they first appear. An object is not a column, its
    /// members are, even if some records have null or nothing in it.
    pub(crate) fn into_columns(mut self) -> impl Iterator<Item = (Vec<u8>, ColumnStats)> {
        for key in &mut self.keys[self.header - self.objects..self.header] {
            key.values.stats.add_text(self.usual);
        }
        self.keys.into_iter().filter(|k| !k.known && (k.has_value || !k.has_members)).map(|k| (k.name, k.values.stats))
    }
}
