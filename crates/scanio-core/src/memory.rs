//! Growing buffers without ending the process when memory runs out.
//!
//! The standard collections abort if they cannot grow. Everything whose size
//! depends on the data asks for room here first, and fails with `OutOfMemory`.

use crate::error::{Error, Result};

/// Room for `n` more items.
#[inline]
pub fn reserve<T>(v: &mut Vec<T>, n: usize) -> Result<()> {
    if v.capacity() - v.len() < n { grow(v, n) } else { Ok(()) }
}

#[cold]
#[inline(never)]
fn grow<T>(v: &mut Vec<T>, n: usize) -> Result<()> {
    v.try_reserve(n).map_err(|_| Error::OutOfMemory)
}

#[inline]
pub fn push<T>(v: &mut Vec<T>, item: T) -> Result<()> {
    reserve(v, 1)?;
    v.push(item);
    Ok(())
}

#[inline]
pub fn append<T: Copy>(v: &mut Vec<T>, items: &[T]) -> Result<()> {
    reserve(v, items.len())?;
    v.extend_from_slice(items);
    Ok(())
}

/// An empty list with room for exactly `n` items.
pub fn with_room<T>(n: usize) -> Result<Vec<T>> {
    let mut v = Vec::new();
    v.try_reserve_exact(n).map_err(|_| Error::OutOfMemory)?;
    Ok(v)
}

pub fn copy<T: Copy>(items: &[T]) -> Result<Vec<T>> {
    let mut v = with_room(items.len())?;
    v.extend_from_slice(items);
    Ok(v)
}

pub fn collect<T>(items: impl ExactSizeIterator<Item = T>) -> Result<Vec<T>> {
    let mut v = with_room(items.len())?;
    v.extend(items);
    Ok(v)
}

pub(crate) fn zeroed<T: Copy + Default>(n: usize) -> Result<Vec<T>> {
    let mut v = with_room(n)?;
    v.resize(n, T::default());
    Ok(v)
}

/// Room for `fields` as [`crate::write_json_strings`] writes them, and for
/// `extra` bytes.
#[inline]
pub fn reserve_json<'a>(out: &mut Vec<u8>, fields: impl Iterator<Item = &'a [u8]> + Clone, extra: usize) -> Result<()> {
    reserve_text(out, fields, extra, 6, |field| {
        if std::str::from_utf8(field).is_err() {
            return 4 * field.len();
        }
        field.iter().map(|c| if *c < b' ' { 6 } else if matches!(c, b'"' | b'\\') { 2 } else { 1 }).sum()
    })
}

/// Room for `fields` as a line of CSV.
#[inline]
pub fn reserve_csv<'a>(out: &mut Vec<u8>, fields: impl Iterator<Item = &'a [u8]> + Clone) -> Result<()> {
    reserve_text(out, fields, 0, 2, |field| field.len() + memchr::memchr_iter(b'"', field).count())
}

/// Each byte of a field becomes at most `most` bytes. Only if there is no room
/// for that, the size is computed.
#[inline]
fn reserve_text<'a>(
    out: &mut Vec<u8>,
    fields: impl Iterator<Item = &'a [u8]> + Clone,
    extra: usize,
    most: usize,
    size: impl Fn(&[u8]) -> usize,
) -> Result<()> {
    // Quotes and a separator for each field, brackets or a line end for all.
    let fixed = extra.saturating_add(4);
    let bound = fields.clone().fold(fixed, |n, field| n.saturating_add(field.len().saturating_mul(most)).saturating_add(3));
    if out.capacity() - out.len() >= bound {
        return Ok(());
    }
    reserve(out, fields.fold(fixed, |n, field| n.saturating_add(size(field)).saturating_add(3)))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_room_for_text_is_enough() {
        let fields: [&[u8]; 6] = [b"", b"plain", b"\"\"\\\\", b"\x01\x1f\n\t", b"\xff\xfe\xfd", "é,\r\n".as_bytes()];
        for from in 0..fields.len() {
            for to in from..=fields.len() {
                let fields = &fields[from..to];
                let mut out = Vec::new();
                reserve_json(&mut out, fields.iter().copied(), 0).unwrap();
                let room = out.capacity();
                crate::write_json_strings(&mut out, fields.iter().copied());
                assert_eq!(out.capacity(), room, "{fields:?}");
                let mut out = Vec::new();
                reserve_csv(&mut out, fields.iter().copied()).unwrap();
                let room = out.capacity();
                crate::import::write_csv_row(&mut out, fields.iter().copied());
                assert_eq!(out.capacity(), room, "{fields:?}");
            }
        }
    }

    #[test]
    fn too_much_is_an_error() {
        assert_eq!(reserve(&mut vec![0u8], usize::MAX), Err(Error::OutOfMemory));
        assert_eq!(with_room::<u64>(usize::MAX / 2).err(), Some(Error::OutOfMemory));
    }
}
