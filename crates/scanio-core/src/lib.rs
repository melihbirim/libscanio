//! Streaming scan, filter, aggregate and validate for CSV, NDJSON and JSON
//! arrays, in bounded memory.
//!
//! Sources are moved with `advance()` and read with `row()`. A row borrows the
//! read buffer and is valid until the next `advance()`.

mod aggregate;
mod batch;
mod counts;
pub mod csv;
mod error;
mod files;
mod import;
mod json;
mod late;
mod mistake;
mod syntax;
mod json_value;
mod limits;
pub mod memory;
mod ndjson;
mod number;
mod order;
pub mod parallel;
mod query;
mod quoting;
mod reader;
mod row;
mod scanner;
mod stats;
mod validate;
mod where_clause;

pub use aggregate::{aggregate, group_by, Aggregate, Groups};
pub use batch::{read_rows, read_validated_rows, BatchOptions};
pub use error::{Error, Result};
pub use import::{validate_to_files, write_to_files, ImportStats};
pub use json_value::{write_integer, write_json_string, write_json_strings, Json};
pub use limits::InputLimits;
pub use ndjson::{NdjsonOptions, NdjsonScanner};
pub use number::{parse_numeric, parse_unsigned, write_float};
pub use order::{order_by, top_k};
pub use query::{matches, Format, Op, Predicate, Query, QueryOptions};
pub use reader::DEFAULT_CHUNK_SIZE;
pub use row::{OwnedRow, Row};
pub use scanner::{Scanner, ScannerOptions};
pub use counts::Frequencies;
pub use late::MAX_KEYS;
pub use mistake::Mistake;
pub use query::find_json_mistake;
pub use stats::{frequencies, stats, ColumnStats};
pub use validate::{CheckOptions, Checked, ErrorKind, InvalidRow, Report, ReportedError, RowError, Validator};
pub use where_clause::{describe_error, last_column, parse_where, ColumnNames};

/// A path from the bytes a C, Python or Node.js caller passed. Any bytes on
/// Unix, UTF-8 on Windows.
pub fn path_from_bytes(bytes: &[u8]) -> Result<std::path::PathBuf> {
    #[cfg(unix)]
    let path: &std::ffi::OsStr = std::os::unix::ffi::OsStrExt::from_bytes(bytes);
    #[cfg(not(unix))]
    let path = std::str::from_utf8(bytes).map_err(|_| Error::BadPathName)?;
    Ok(path.into())
}

/// What `scanio_build_mode` reports. Benchmarks refuse to run on anything but
/// `ReleaseFast`.
pub const BUILD_MODE: &std::ffi::CStr = if cfg!(debug_assertions) { c"Debug" } else { c"ReleaseFast" };
