//! `InputLimits`: the same answer for every chunk size and code path.

mod common;

use common::{all_rows, query, rows};
use scanio_core::Format::{self, Csv, Ndjson};
use scanio_core::{Error, InputLimits, Op, Predicate, Query, QueryOptions, Scanner, ScannerOptions};

const FORMATS: [(Format, &str); 3] = [
    (Csv, "a\n1\n2,3\n"),
    (Ndjson, "{\"a\":1}\n{\"a\":2,\"b\":3}\n"),
    (Ndjson, "[{\"a\":1},{\"a\":2,\"b\":3}]"),
];

fn record(max: usize, chunk_size: usize) -> QueryOptions {
    let limits = InputLimits { max_record_bytes: Some(max), max_fields: None };
    QueryOptions { limits, chunk_size: Some(chunk_size), ..Default::default() }
}

fn fields(max: usize) -> QueryOptions {
    QueryOptions { limits: InputLimits { max_record_bytes: None, max_fields: Some(max) }, ..Default::default() }
}

#[test]
fn record_limits_are_inclusive_at_every_chunk_boundary() {
    for (format, text, max) in [
        (Csv, "a,b\n123,45\n1234,56", 6),
        (Ndjson, "{\"a\":1}\n{\"a\":22}", 7),
        (Ndjson, "[{\"a\":1},{\"a\":22}]", 7),
    ] {
        for chunk_size in [1, 2, 3, 7, 8, 64] {
            let mut q = query(text, format, record(max, chunk_size));
            assert_eq!(q.advance(), Ok(true), "{text} {chunk_size}");
            // The error stays.
            assert_eq!(q.advance(), Err(Error::RecordTooLarge), "{text} {chunk_size}");
            assert_eq!(q.advance(), Err(Error::RecordTooLarge), "{text} {chunk_size}");
            assert_eq!(q.count(), Err(Error::RecordTooLarge), "{text} {chunk_size}");
        }
    }
}

#[test]
fn a_carriage_return_counts() {
    for chunk_size in [1, 2, 64] {
        assert_eq!(rows("a\r\n1\r\n", Csv, record(2, chunk_size)), ["1"]);
        let too_small = Query::from_bytes("a\r\n1\r\n", Csv, record(1, chunk_size));
        assert_eq!(too_small.err(), Some(Error::RecordTooLarge));
    }
}

#[test]
fn headers_are_limited_too() {
    for (format, text) in [(Csv, "a,b\n1,2\n"), (Ndjson, "{\"a\":1,\"b\":2}\n")] {
        assert_eq!(Query::from_bytes(text, format, record(2, 1)).err(), Some(Error::RecordTooLarge));
        assert_eq!(Query::from_bytes(text, format, fields(1)).err(), Some(Error::TooManyFields));
    }
}

#[test]
fn fields_that_are_not_returned_count() {
    let options = |max| QueryOptions { columns: Some(vec![0]), stop_after_column: Some(0), ..fields(max) };
    let mut q = query("a,b\n\"x,y\",\"a\"\"b\"\n1,2,\n", Csv, options(2));
    assert_eq!(q.advance(), Ok(true));
    assert_eq!(q.row().get(0), Some(&b"x,y"[..]));
    assert_eq!(q.advance(), Err(Error::TooManyFields));
    for text in ["{\"a\":\"x:y\"}\n{\"a\":\"z\",\"extra\":1}\n", "[{\"a\":\"x:y\"},{\"a\":\"z\",\"extra\":1}]"] {
        let mut q = query(text, Ndjson, options(1));
        assert_eq!(q.advance(), Ok(true));
        assert_eq!(q.advance(), Err(Error::TooManyFields));
    }
}

#[test]
fn counting_does_not_skip_the_limits() {
    for (format, text) in FORMATS {
        for predicates in [vec![], vec![Predicate::new(0, Op::Eq, "never")]] {
            let mut q = query(text, format, QueryOptions { predicates, ..fields(1) });
            assert_eq!(q.count(), Err(Error::TooManyFields), "{text}");
        }
        // A row limit stops before the bad record.
        let mut q = query(text, format, QueryOptions { limit: Some(1), ..fields(1) });
        assert_eq!(q.count(), Ok(1), "{text}");
    }
}

#[test]
fn no_limits_by_default() {
    for (format, text) in FORMATS {
        assert_eq!(all_rows(&mut query(text, format, QueryOptions::default())).unwrap().len(), 2);
    }
    assert!(!InputLimits::UNLIMITED.enabled());
    assert!(InputLimits::RECOMMENDED.enabled());
    let zero = ScannerOptions { chunk_size: 0, ..Default::default() };
    assert_eq!(Scanner::from_bytes("a\n", zero).err(), Some(Error::InvalidChunkSize));
}
