//! Line breaks inside quoted CSV fields.

mod common;

use common::{all_rows, query, TempFile};
use scanio_core::{parallel, Error, Format, InputLimits, Op, Predicate, Query, QueryOptions, Result};

/// Every way to count, and to read the rows.
fn everywhere(text: &str, want: Result<usize>) {
    let file = TempFile::new(".csv", text);
    let start = &text[..text.len().min(40)];
    let all = QueryOptions { predicates: vec![Predicate::new(0, Op::Neq, "no such value")], ..Default::default() };
    for chunk_size in [1 << 10, 1 << 20] {
        let options = QueryOptions { chunk_size: Some(chunk_size), ..Default::default() };
        let open = || Query::open(&file, options.clone());
        assert_eq!(open().and_then(|mut q| q.count()), want, "{start:?}");
        assert_eq!(open().and_then(|mut q| all_rows(&mut q)).map(|rows| rows.len()), want, "{start:?}");
    }
    for threads in [1, 2, 3, 8] {
        assert_eq!(parallel::count_rows(&file, threads), want, "{start:?} {threads}");
        assert_eq!(parallel::count_rows_where(&file, &all, threads), want, "{start:?} {threads}");
        assert_eq!(parallel::scan_columns(&file, &all, threads).map(|c| c.n_rows), want, "{start:?} {threads}");
        let counts = parallel::frequencies(&file, &all, 0, threads).map(|f| f.iter().map(|(_, n)| n).sum());
        assert_eq!(counts, want, "{start:?} {threads}");
    }
}

#[test]
fn fields_are_kept_as_they_are() {
    let text = "id,\"two\nlines\"\r\n1,\"a\r\n\r\nb\"\r\n2,\"\n\"\"\n\"\n3,\"last\n\"";
    for chunk_size in 1..text.len() + 2 {
        let q = || query(text, Format::Csv, QueryOptions { chunk_size: Some(chunk_size), ..Default::default() });
        assert_eq!(q().header(), [&b"id"[..], b"two\nlines"]);
        assert_eq!(all_rows(&mut q()).unwrap(), [["1", "a\r\n\r\nb"], ["2", "\n\"\n"], ["3", "last\n"]], "{chunk_size}");
        assert_eq!(q().count(), Ok(3));
    }
    everywhere(text, Ok(3));
}

#[test]
fn quotes_that_do_not_end() {
    for text in ["a,b\n1,\"x\n2,y\n", "a,\"b\n1,2\n", "a\n\"", "a\n\"\n", "a\n1\n\"x\"\"\n"] {
        everywhere(text, Err(Error::UnterminatedQuote));
    }
    // A quote inside a field without quotes is only a character.
    everywhere("a,b\n1,5\" pipe\n2,x\n", Ok(2));
}

/// Without a quote nearby nothing says that a line break is inside a field.
#[test]
fn fields_longer_than_what_is_looked_at() {
    let long = "a line,with commas\n".repeat(20_000);
    let mut text = String::from("id,text\n");
    for i in 0..30 {
        text += &format!("{i},\"{long}\"\n{i},short\n");
    }
    everywhere(&text, Ok(60));
    text += "1,\"";
    everywhere(&text, Err(Error::UnterminatedQuote));
}

/// Over several lines a record has a limit, or one missing quote would read the
/// rest of the file into memory.
#[test]
fn the_longest_record() {
    let max = 16 << 20;
    for (more, want) in [(0, Ok(3)), (1, Err(Error::UnterminatedQuote))] {
        let record = format!("1,\"\n{}\"", "x".repeat(max - 5 + more));
        assert_eq!(record.len(), max + more);
        everywhere(&format!("a,b\n0,0\n{record}\n2,2\n"), want);
    }
    // On one line it has none.
    everywhere(&format!("a,b\n1,\"{}\"\n2,\"\n\"\n", "x".repeat(max + 10)), Ok(2));
}

#[test]
fn a_limit_is_for_the_whole_record() {
    let limits = |n| QueryOptions { limits: InputLimits { max_record_bytes: Some(n), ..Default::default() }, ..Default::default() };
    let text = "a\n\"12\n45\"\n";
    assert_eq!(query(text, Format::Csv, limits(7)).count(), Ok(1));
    assert_eq!(query(text, Format::Csv, limits(6)).count(), Err(Error::RecordTooLarge));
}
