//! Splitting a file into its valid rows and its invalid rows.

use std::fs::{self, File};
use std::io::Write;
use std::path::Path;

use crate::csv::write_field;
use crate::error::Result;
use crate::json_value::write_json_strings;
use crate::memory::{append, reserve_csv, reserve_json, with_room};
use crate::validate::{CheckOptions, Validator};

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct ImportStats {
    pub rows_total: u64,
    pub rows_valid: u64,
    pub rows_invalid: u64,
    pub errors_total: u64,
}

/// A new file that is deleted again unless it is kept.
struct NewFile<'a> {
    path: &'a Path,
    file: Option<File>,
    pending: Vec<u8>,
    keep: bool,
}

impl NewFile<'_> {
    const BUFFER: usize = 64 * 1024;

    fn create(path: &Path) -> Result<NewFile<'_>> {
        // First, because nothing deletes the file if this fails.
        let pending = with_room(Self::BUFFER)?;
        let file = File::options().write(true).create_new(true).open(path)?;
        Ok(NewFile { path, file: Some(file), pending, keep: false })
    }

    fn flush_if_full(&mut self) -> Result<()> {
        if self.pending.len() >= Self::BUFFER { self.flush() } else { Ok(()) }
    }

    fn flush(&mut self) -> Result<()> {
        if let Some(f) = &mut self.file {
            f.write_all(&self.pending).map_err(|_| crate::Error::WriteFailed)?;
        }
        self.pending.clear();
        Ok(())
    }
}

impl Drop for NewFile<'_> {
    fn drop(&mut self) {
        // Windows cannot delete a file that is open.
        self.file = None;
        if !self.keep {
            let _ = fs::remove_file(self.path);
        }
    }
}

/// Writes valid rows to `accepted` as CSV and invalid rows to `rejected` as
/// NDJSON with the reasons. Neither file may exist yet, and neither is left
/// behind if anything fails.
pub fn validate_to_files(source: &Path, schema: &[u8], accepted: &Path, rejected: &Path) -> Result<ImportStats> {
    write_to_files(&mut Validator::open(source, schema)?, accepted, rejected)
}

/// [`validate_to_files`] for a source that is open and not yet read.
pub fn write_to_files(v: &mut Validator, accepted: &Path, rejected: &Path) -> Result<ImportStats> {
    let mut good = NewFile::create(accepted)?;
    let mut bad = NewFile::create(rejected)?;
    v.check_header_utf8()?;
    reserve_csv(&mut good.pending, v.header().iter().map(Vec::as_slice))?;
    write_csv_row(&mut good.pending, v.header().iter().map(Vec::as_slice));
    let header = v.header().to_vec();
    let mut errors_total = 0;
    v.check_all(CheckOptions { keep_errors: usize::MAX, valid_as_csv: true, utf8: true, stop_at_invalid: false }, |run| {
        errors_total += run.errors_total;
        append(&mut good.pending, &run.valid)?;
        good.flush_if_full()?;
        for row in &run.invalid {
            reserve_json(&mut bad.pending, row.row.iter(), 64)?;
            bad.pending.extend(b"{\"values\":");
            write_json_strings(&mut bad.pending, row.row.iter());
            bad.pending.extend(b",\"errors\":");
            row.write_errors(&mut bad.pending, &header)?;
            append(&mut bad.pending, b"}\n")?;
            bad.flush_if_full()?;
        }
        Ok(true)
    })?;
    good.flush()?;
    bad.flush()?;
    good.keep = true;
    bad.keep = true;
    Ok(ImportStats {
        rows_total: v.row_number(),
        rows_valid: v.rows_valid(),
        rows_invalid: v.rows_invalid(),
        errors_total,
    })
}

pub(crate) fn write_csv_row<'a>(out: &mut Vec<u8>, fields: impl ExactSizeIterator<Item = &'a [u8]>) {
    let only = fields.len() == 1;
    for (i, field) in fields.enumerate() {
        if i > 0 {
            out.push(b',');
        }
        // An empty line would not read back as a row with one empty field.
        if only && field.is_empty() {
            out.extend(b"\"\"");
        }
        write_field(out, field, b',');
    }
    out.extend(b"\r\n");
}
