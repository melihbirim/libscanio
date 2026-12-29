#![allow(dead_code)]

use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicUsize, Ordering};

use scanio_core::{Format, Query, QueryOptions, Result, Row};

/// A file that is deleted when dropped.
pub struct TempFile(pub PathBuf);

impl TempFile {
    /// `suffix` decides the format: `.csv`, `.ndjson`, `.json`.
    pub fn new(suffix: &str, content: &str) -> TempFile {
        let f = TempFile::unwritten(suffix);
        std::fs::write(&f.0, content).unwrap();
        f
    }

    pub fn unwritten(suffix: &str) -> TempFile {
        static NEXT: AtomicUsize = AtomicUsize::new(0);
        let n = NEXT.fetch_add(1, Ordering::Relaxed);
        TempFile(std::env::temp_dir().join(format!("scanio_test_{}_{n}{suffix}", std::process::id())))
    }
}

impl AsRef<Path> for TempFile {
    fn as_ref(&self) -> &Path {
        &self.0
    }
}

impl Drop for TempFile {
    fn drop(&mut self) {
        let _ = std::fs::remove_file(&self.0);
    }
}

pub fn strings(row: Row<'_>) -> Vec<String> {
    row.iter().map(|f| String::from_utf8_lossy(f).into_owned()).collect()
}

pub fn all_rows(q: &mut Query) -> Result<Vec<Vec<String>>> {
    let mut rows = Vec::new();
    while q.advance()? {
        rows.push(strings(q.row()));
    }
    Ok(rows)
}

pub fn query(text: &str, format: Format, options: QueryOptions) -> Query {
    Query::from_bytes(text, format, options).unwrap()
}

/// All rows of `text`, each joined with `|`.
pub fn rows(text: &str, format: Format, options: QueryOptions) -> Vec<String> {
    all_rows(&mut query(text, format, options)).unwrap().iter().map(|r| r.join("|")).collect()
}

/// The same table as CSV, NDJSON and a JSON array.
pub fn in_every_format(header: &[&str], rows: &[Vec<String>]) -> [(&'static str, String); 3] {
    let mut csv = header.join(",") + "\n";
    let mut objects = Vec::new();
    for row in rows {
        let quoted: Vec<String> = row
            .iter()
            .map(|f| if f.contains([',', '"']) { format!("\"{}\"", f.replace('"', "\"\"")) } else { f.clone() })
            .collect();
        csv += &(quoted.join(",") + "\n");
        let members: Vec<String> =
            header.iter().zip(row).map(|(h, f)| format!("\"{h}\":\"{}\"", f.replace('"', "\\\""))).collect();
        objects.push(format!("{{{}}}", members.join(",")));
    }
    [(".csv", csv), (".ndjson", objects.join("\n") + "\n"), (".json", format!("[{}]", objects.join(",\n  ")))]
}
