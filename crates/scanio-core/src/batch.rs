//! Rows as JSON text, many at a time.

use crate::error::{Error, Result};
use crate::memory::{append, push, reserve_json};
use crate::json_value::{write_integer, write_json_strings};
use crate::query::Query;
use crate::validate::Validator;

/// A batch ends after `max_rows` rows, or with the row that reaches
/// `target_bytes`.
#[derive(Clone, Copy, Debug)]
pub struct BatchOptions {
    pub max_rows: usize,
    pub target_bytes: usize,
}

impl Default for BatchOptions {
    fn default() -> Self {
        BatchOptions { max_rows: 1024, target_bytes: 1024 * 1024 }
    }
}

/// `[["a","b"],...]`, or `None` when there are no more rows.
pub fn read_rows(q: &mut Query, options: BatchOptions) -> Result<Option<Vec<u8>>> {
    read(options, |out, separate| {
        if !q.advance()? {
            return Ok(false);
        }
        reserve_json(out, q.row().iter(), 2)?;
        separate(out);
        write_json_strings(out, q.row().iter());
        Ok(true)
    })
}

/// `[{"number":1,"values":["a","b"],"errors":[...]},...]`, or `None` when there
/// are no more rows. Valid rows have no `errors`.
pub fn read_validated_rows(v: &mut Validator, options: BatchOptions) -> Result<Option<Vec<u8>>> {
    read(options, |out, separate| {
        if !v.advance()? {
            return Ok(false);
        }
        reserve_json(out, v.row().iter(), 64)?;
        separate(out);
        out.extend(b"{\"number\":");
        write_integer(out, v.row_number());
        out.extend(b",\"values\":");
        write_json_strings(out, v.row().iter());
        if !v.errors().is_empty() {
            append(out, b",\"errors\":")?;
            v.write_errors(out)?;
        }
        push(out, b'}')?;
        Ok(true)
    })
}

fn read(options: BatchOptions, mut next: impl FnMut(&mut Vec<u8>, fn(&mut Vec<u8>)) -> Result<bool>) -> Result<Option<Vec<u8>>> {
    if options.max_rows == 0 || options.max_rows > 65536 || options.target_bytes == 0 {
        return Err(Error::InvalidBatchSize);
    }
    let separate = |out: &mut Vec<u8>| {
        if out.len() > 1 {
            out.push(b',');
        }
    };
    let mut out = vec![b'['];
    for _ in 0..options.max_rows {
        if !next(&mut out, separate)? || out.len() >= options.target_bytes {
            break;
        }
    }
    if out.len() == 1 {
        return Ok(None);
    }
    push(&mut out, b']')?;
    Ok(Some(out))
}
