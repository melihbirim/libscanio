//! Optional limits on record size and field count, for untrusted input.

use crate::error::{Error, Result};

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct InputLimits {
    pub max_record_bytes: Option<usize>,
    pub max_fields: Option<usize>,
}

impl InputLimits {
    pub const UNLIMITED: InputLimits = InputLimits { max_record_bytes: None, max_fields: None };
    pub const RECOMMENDED: InputLimits =
        InputLimits { max_record_bytes: Some(16 * 1024 * 1024), max_fields: Some(4096) };

    pub fn enabled(&self) -> bool {
        self.max_record_bytes.is_some() || self.max_fields.is_some()
    }

    #[inline]
    pub(crate) fn check_record(&self, current: usize, extra: usize) -> Result<()> {
        match self.max_record_bytes {
            Some(max) if current > max || extra > max - current => Err(Error::RecordTooLarge),
            _ => Ok(()),
        }
    }

    /// `count` is the number of fields already read.
    #[inline]
    pub(crate) fn check_field(&self, count: usize) -> Result<()> {
        match self.max_fields {
            Some(max) if count >= max => Err(Error::TooManyFields),
            _ => Ok(()),
        }
    }

    /// Counts top-level keys before parsing, so a hostile object costs no
    /// allocation.
    pub(crate) fn check_json_fields(&self, line: &[u8]) -> Result<()> {
        if self.max_fields.is_none() {
            return Ok(());
        }
        let (mut depth, mut count) = (0usize, 0usize);
        let (mut in_string, mut escape) = (false, false);
        for &c in line {
            if in_string {
                if escape {
                    escape = false;
                } else if c == b'\\' {
                    escape = true;
                } else if c == b'"' {
                    in_string = false;
                }
                continue;
            }
            match c {
                b'"' => in_string = true,
                b'{' | b'[' => depth += 1,
                b'}' | b']' => depth = depth.saturating_sub(1),
                b':' if depth == 1 => {
                    self.check_field(count)?;
                    count += 1;
                }
                _ => {}
            }
        }
        Ok(())
    }
}
