//! The threaded functions must return exactly what a sequential scan returns.

mod common;

use std::path::Path;

use common::{in_every_format, strings, TempFile};
use scanio_core::csv::write_field;
use scanio_core::{group_by, parallel, Error, Op, Predicate, Query, QueryOptions, Result, Row};

const THREADS: [usize; 5] = [0, 1, 2, 3, 8];

/// Large enough for several chunks per worker.
fn big_table() -> Vec<Vec<String>> {
    let table = |i: usize| {
        let note = match i % 5 {
            0 => format!("a, \"quoted\" {i}"),
            1 => String::new(),
            n => "x".repeat(n * 40),
        };
        vec![i.to_string(), format!("g{}", i * 31 % 17), format!("{}", (i * 7919 % 10007) as f64 / 10.0), note]
    };
    (0..60_000).map(table).collect()
}

const HEADER: [&str; 4] = ["id", "g", "v", "note"];

fn conditions() -> [Vec<Predicate>; 4] {
    [
        vec![],
        vec![Predicate::new(2, Op::Gt, "500")],
        vec![Predicate::new(2, Op::Lte, "500"), Predicate::is_in(1, ["g3", "g4"])],
        vec![Predicate::new(3, Op::Eq, "")],
    ]
}

fn open(file: &TempFile, predicates: &[Predicate], negate: bool) -> Query {
    Query::open(file, QueryOptions { predicates: predicates.to_vec(), negate, ..Default::default() }).unwrap()
}

fn filter(predicates: &[Predicate], negate: bool) -> QueryOptions {
    QueryOptions { predicates: predicates.to_vec(), negate, ..Default::default() }
}

#[test]
fn counts_and_columns_match_a_sequential_scan() {
    for (suffix, text) in in_every_format(&HEADER, &big_table()) {
        let file = TempFile::new(suffix, &text);
        assert!(text.len() > 4 << 20);
        for threads in THREADS {
            assert_eq!(parallel::count_rows(&file, threads), Ok(60_000), "{suffix} {threads}");
        }
        for predicates in conditions() {
            for negate in [false, true] {
                let mut q = open(&file, &predicates, negate);
                let mut want = Vec::new();
                while q.advance().unwrap() {
                    want.push(strings(q.row()));
                }
                for threads in [1, 3] {
                    let n = parallel::count_rows_where(&file, &filter(&predicates, negate), threads);
                    assert_eq!(n, Ok(want.len()), "{suffix} {predicates:?} {negate} {threads}");
                    let c = parallel::scan_columns(&file, &filter(&predicates, negate), threads).unwrap();
                    assert_eq!(c.n_rows, want.len());
                    for (i, column) in c.columns.iter().enumerate() {
                        assert_eq!(column.offsets.len(), c.n_rows + 1);
                        let values = column.offsets.windows(2).map(|w| &column.data[w[0] as usize..w[1] as usize]);
                        assert!(values.eq(want.iter().map(|r| r[i].as_bytes())), "{suffix} column {i}");
                    }
                }
            }
        }
    }
}

#[test]
fn groups_match_a_sequential_scan_to_the_last_bit() {
    for (suffix, text) in in_every_format(&HEADER, &big_table()) {
        let file = TempFile::new(suffix, &text);
        let want = group_by(&mut open(&file, &[], false), 1, 2).unwrap().into_entries();
        assert!(want.len() > 1 && want.iter().any(|(_, a)| a.count > 0));
        for threads in THREADS {
            let got = parallel::group_by(&file, &QueryOptions::default(), 1, 2, threads).unwrap().into_entries();
            assert_eq!(got.len(), want.len(), "{suffix}");
            for ((k, a), (want_k, b)) in got.iter().zip(&want) {
                assert_eq!((k, a.count, a.sum.to_bits(), a.min, a.max), (want_k, b.count, b.sum.to_bits(), b.min, b.max));
            }
        }
    }
}

#[test]
fn small_files() {
    for (suffix, text, want) in [
        (".csv", "a\n1\n2\n", 2),
        (".csv", "a\n1\n2", 2),
        (".csv", "a\n", 0),
        (".csv", "a", 0),
        (".csv", "[a],{b}\n1,2\n{3},4\n", 2),
        (".ndjson", "{\"a\":1}\n{\"a\":2}\n", 2),
        (".ndjson", "{\"a\":1}\n{\"a\":2}", 2),
        (".json", "[{\"a\":1},{\"a\":\"}\\\"{\"}]", 2),
        (".json", "[\n{\n\"a\":1\n},\n{\n\"a\":2\n}\n]\n", 2),
    ] {
        let file = TempFile::new(suffix, text);
        for threads in THREADS {
            assert_eq!(parallel::count_rows(&file, threads), Ok(want), "{text:?}");
            assert_eq!(parallel::count_rows_where(&file, &filter(&[], true), threads), Ok(0), "{text:?}");
            assert_eq!(parallel::scan_columns(&file, &filter(&[], false), threads).unwrap().n_rows, want, "{text:?}");
        }
    }
}

/// A byte order mark and white space around an array are not data.
#[test]
fn what_stands_around_the_rows() {
    let space = " \n".repeat(300_000);
    let after = format!("[{}{{\"a\":3}}] \n\t\r\n", "{\"a\":3},".repeat(99_999));
    for (suffix, text, want) in [
        (".csv", "\u{feff}a\n3\n3\n".to_string(), 2),
        (".csv", "\u{feff}\"a\"\r\n3\r\n".into(), 1),
        (".csv", format!("\u{feff}a\n{}", "3\n".repeat(200_000)), 200_000),
        (".ndjson", "\u{feff}{\"a\":3}\n{\"a\":3}\n".into(), 2),
        (".ndjson", "\u{feff}\n\n{\"a\":3}\n".into(), 1),
        (".json", "\u{feff}[{\"a\":3},\n{\"a\":3}]\n".into(), 2),
        (".json", format!("{space}[{{\"a\":3}},\n{{\"a\":3}}, {{\"a\":3}}]"), 3),
        (".ndjson", format!("{space}{{\"a\":3}}\n{{\"a\":3}}"), 2),
        (".json", format!("\u{feff}{after}"), 100_000),
        (".json", after, 100_000),
    ] {
        let file = TempFile::new(suffix, &text);
        let start = &text[..text.len().min(20)];
        let three = [Predicate::new(0, Op::Eq, "3")];
        for chunk_size in [1, 7, 1 << 20] {
            if chunk_size < 100 && text.len() > 100 {
                continue;
            }
            let options = || QueryOptions { chunk_size: Some(chunk_size), ..filter(&three, false) };
            let mut q = Query::open(&file, options()).unwrap();
            assert_eq!(q.header(), [b"a".to_vec()], "{start:?}");
            assert_eq!(q.count(), Ok(want), "{start:?}");
            // The end stays the end.
            assert_eq!((q.advance(), q.advance()), (Ok(false), Ok(false)), "{start:?}");
            let format = scanio_core::Format::of(file.as_ref());
            assert_eq!(Query::from_bytes(text.as_str(), format, options()).unwrap().count(), Ok(want), "{start:?}");
        }
        for threads in THREADS {
            assert_eq!(parallel::count_rows(&file, threads), Ok(want), "{start:?}");
            assert_eq!(parallel::count_rows_where(&file, &filter(&three, false), threads), Ok(want), "{start:?}");
        }
    }
    let only_a_mark = TempFile::new(".csv", "\u{feff}");
    assert_eq!(Query::open(&only_a_mark, QueryOptions::default()).err(), Some(Error::EmptyFile));
    assert_eq!(parallel::count_rows(&only_a_mark, 1), Err(Error::EmptyFile));
}

/// Every function, with every number of threads, gives `want` rows or this error.
fn everywhere(suffix: &str, text: &str, extra: &str, want: Result<usize>) {
    let file = TempFile::new(suffix, text);
    let start = &text[..text.len().min(40)];
    let options = || match suffix {
        ".csv" => QueryOptions { predicates: vec![Predicate::new(0, Op::Neq, "zz")], ..Default::default() },
        // The column is only in this list if the first record lacks it.
        _ if !extra.is_empty() => QueryOptions { extra_columns: vec![extra.into()], ..Default::default() },
        _ => QueryOptions { predicates: vec![Predicate::new(0, Op::Neq, "zz")], ..Default::default() },
    };
    let scan = |mut q: Query| {
        let mut n = 0;
        while q.advance()? {
            n += 1;
        }
        Ok(n)
    };
    assert_eq!(Query::open(&file, options()).and_then(scan), want, "{start}");
    assert_eq!(Query::open(&file, QueryOptions::default()).and_then(|mut q| q.count()), want, "{start}");
    for threads in THREADS {
        assert_eq!(parallel::count_rows(&file, threads), want, "{start}");
        assert_eq!(parallel::count_rows_where(&file, &options(), threads), want, "{start}");
        assert_eq!(parallel::scan_columns(&file, &options(), threads).map(|c| c.n_rows), want, "{start}");
        assert_eq!(parallel::aggregate(&file, &options(), 0, threads).err(), want.err(), "{start}");
        assert_eq!(parallel::order_by(&file, &options(), 0, false, threads).map(|r| r.len()), want, "{start}");
    }
}

#[test]
fn a_json_array_must_end_and_have_only_objects() {
    let many = "{\"a\":1},".repeat(100_000);
    for (text, want) in [
        ("[{\"a\":1},{\"a\":2}]".to_string(), Ok(2)),
        ("[{\"a\":1} , \n{\"a\":2} ]\n ".into(), Ok(2)),
        ("[{\"a\":1},{\"a\":2},]".into(), Err(Error::InvalidJson)),
        ("[,{\"a\":1}]".into(), Err(Error::InvalidJson)),
        ("[{\"a\":1},,{\"a\":2}]".into(), Err(Error::InvalidJson)),
        ("[{\"a\":1} {\"a\":2}]".into(), Err(Error::InvalidJson)),
        ("[{\"a\":1}] {\"a\":2}".into(), Err(Error::InvalidJson)),
        ("[{\"a\":1}]]".into(), Err(Error::InvalidJson)),
        (format!("[{many}{many}]"), Err(Error::InvalidJson)),
        (format!("[{many},{many}{{\"a\":1}}]"), Err(Error::InvalidJson)),
        (format!("[{many}{{\"a\":1}}{many}{{\"a\":1}}]"), Err(Error::InvalidJson)),
        (format!("[{many}{{\"a\":1}}]x"), Err(Error::InvalidJson)),
        (format!("[{many}{{\"a\":1}}]"), Ok(100_001)),
        ("[{\"a\":1},{\"a\":2}".into(), Err(Error::InvalidJson)),
        ("[{\"a\":1},{\"a\":2},\n".into(), Err(Error::InvalidJson)),
        (format!("[{many}"), Err(Error::InvalidJson)),
        (format!("[{many}{{\"a\":1}}"), Err(Error::InvalidJson)),
        ("[{\"a\":1}, \"a\":2}]".into(), Err(Error::InvalidJson)),
        (format!("[{many}\"a\":2}},{many}{{\"a\":1}}]"), Err(Error::InvalidJson)),
        ("[1,2]".into(), Err(Error::InvalidJson)),
        ("[".into(), Err(Error::InvalidJson)),
    ] {
        everywhere(".json", &text, "", want);
    }
}

#[test]
fn an_empty_json_array_has_no_rows() {
    for text in ["[]", " \n[ \n] \n"] {
        everywhere(".json", text, "a", Ok(0));
        assert!(Query::from_bytes(text, scanio_core::Format::Ndjson, QueryOptions::default()).unwrap().header().is_empty());
    }
}

#[test]
fn lines_that_end_with_a_carriage_return_alone() {
    for text in ["a,b\r1,2\r", "a\r1", "\"a\rx\",b\r1,2", "a\r1\r2\n", "a\r\r\n1\r\n", "a,b\n1,2\r3,4\n", "a\n\r1\n", "a\n1\r\r\n", "a\n1\r\r", "a,b\n1,\"x\"\r2,y\n"] {
        everywhere(".csv", text, "", Err(Error::UnsupportedLineEnding));
    }
    for text in ["\"a\rx\",b\r\n1,2\r\n", "a\n1\r", "a,b\n1,\"x\ry\"\n", "a,b\n1,\"x\r\r\n\ry\"\r\n", "5\" a,\"b\rc\"\n1,2\n"] {
        everywhere(".csv", text, "", Ok(1));
    }
    // In each place of a file that several threads read, also where it is cut.
    let many = "1,\"x\ry\"\r\n2,z\n".repeat(30_000);
    everywhere(".csv", &format!("a,b\n{many}"), "", Ok(60_000));
    for at in [0, 15_000, 29_999] {
        let (before, after) = many.split_at(at * 13);
        everywhere(".csv", &format!("a,b\n{before}3,q\r4,r\n{after}"), "", Err(Error::UnsupportedLineEnding));
    }
}

#[cfg(unix)]
#[test]
fn a_device_is_not_a_file() {
    assert_eq!(Query::open("/dev/null", QueryOptions::default()).err(), Some(Error::NotAFile));
    assert_eq!(parallel::count_rows("/dev/null", 1), Err(Error::NotAFile));
}

#[test]
fn blank_and_broken_json_lines_are_the_same_everywhere() {
    let big = "{\"a\":1}\n".repeat(50_000);
    for (text, want) in [
        ("\n \t\r\n{\"a\":1}\n\n\r\n{\"a\":2}\n   ".to_string(), Ok(2)),
        ("{\"a\":1}\n{\"a\":2\n{\"a\":3}\n".into(), Err(Error::InvalidJson)),
        ("{\"a\":1}\nnull\n".into(), Err(Error::InvalidJson)),
        ("\n\n \n".into(), Err(Error::EmptyFile)),
        (format!("{big}\n{big}"), Ok(100_000)),
        (format!("{big}{{\"a\"\n{big}"), Err(Error::InvalidJson)),
    ] {
        let file = TempFile::new(".ndjson", &text);
        let all = [Predicate::new(0, Op::Neq, "x")];
        let scan = || {
            let mut q = Query::open(&file, QueryOptions::default())?;
            let mut n = 0;
            while q.advance()? {
                n += 1;
            }
            Ok(n)
        };
        assert_eq!(scan(), want);
        for threads in THREADS {
            assert_eq!(parallel::count_rows_where(&file, &filter(&all, false), threads), want);
            assert_eq!(parallel::scan_columns(&file, &filter(&[], false), threads).map(|c| c.n_rows), want);
            // Lines are counted without looking at more than whether they are blank.
            if want != Err(Error::InvalidJson) {
                assert_eq!(parallel::count_rows(&file, threads), want);
                assert_eq!(Query::open(&file, QueryOptions::default()).and_then(|mut q| q.count()), want);
            }
        }
    }
    let file = TempFile::new(".json", "[{\"a\":1},{\"a\" 2}]");
    assert_eq!(parallel::count_rows_where(&file, &filter(&[Predicate::new(0, Op::Neq, "x")], false), 1), Err(Error::InvalidJson));
}

#[test]
fn every_function_agrees_with_one_thread() {
    let value = |i: usize| match i % 7 {
        0 => "text".to_string(),
        n => format!("{}", (i * 31 % 50) as f64 * 0.1 + n as f64),
    };
    let rows = || (0..40_000).map(|i| (i, value(i), i * i % 23));
    let csv: String = rows().map(|(i, v, k)| format!("{i},{v},k{k}\n")).collect();
    let json: Vec<String> = rows().map(|(i, v, k)| format!("{{\"id\":{i},\"v\":\"{v}\",\"k\":\"k{k}\"}}")).collect();
    for (suffix, text) in [
        (".csv", format!("id,v,k\n{csv}")),
        (".ndjson", json.join("\n")),
        (".json", format!("[{}]\n", json.join(","))),
    ] {
        let file = TempFile::new(suffix, &text);
        for options in [QueryOptions::default(), filter(&[Predicate::new(1, Op::Gt, "3")], false), filter(&[Predicate::new(2, Op::Eq, "k4")], true)] {
            let open = || Query::open(&file, options.clone()).unwrap();
            let groups = scanio_core::group_by(&mut open(), 2, 1).unwrap().into_entries();
            let total = scanio_core::aggregate(&mut open(), 1).unwrap();
            let top = scanio_core::top_k(&mut open(), 1, 25, true).unwrap();
            let sorted = scanio_core::order_by(&mut open(), 1, true).unwrap();
            let columns = QueryOptions { columns: Some(vec![2, 0, 2]), ..options.clone() };
            let mut q = Query::open(&file, columns.clone()).unwrap();
            let mut ids = Vec::new();
            while q.advance().unwrap() {
                ids.extend_from_slice(q.row().get(1).unwrap());
            }
            for threads in THREADS {
                assert_eq!(parallel::group_by(&file, &options, 2, 1, threads).unwrap().into_entries(), groups);
                assert_eq!(parallel::aggregate(&file, &options, 1, threads).unwrap(), total);
                assert_eq!(parallel::top_k(&file, &options, 1, 25, true, threads).unwrap(), top);
                assert!(parallel::order_by(&file, &options, 1, true, threads).unwrap() == sorted);
                let c = parallel::scan_columns(&file, &columns, threads).unwrap();
                assert!(c.columns.len() == 3 && c.columns[1].data == ids && c.columns[0].data == c.columns[2].data);
            }
        }
    }
}

#[test]
fn broken_rows_are_errors_with_every_number_of_threads() {
    let json = format!("[{}{{\"a\":1", "{\"a\":1},".repeat(60_000));
    let csv = format!("a,b,c\n{}1,2,\"x\n", "1,2,3\n".repeat(60_000));
    for (file, error) in [(TempFile::new(".json", &json), Error::InvalidJson), (TempFile::new(".csv", &csv), Error::UnterminatedQuote)] {
        let options = QueryOptions::default();
        for threads in THREADS {
            assert_eq!(parallel::group_by(&file, &options, 0, 0, threads).err(), Some(error));
            assert_eq!(parallel::top_k(&file, &options, 0, 1, true, threads).err(), Some(error));
            assert_eq!(parallel::scan_columns(&file, &options, threads).err(), Some(error));
            if error == Error::InvalidJson {
                assert_eq!(parallel::count_rows(&file, threads), Err(error));
                assert_eq!(parallel::count_rows_where(&file, &filter(&[Predicate::new(0, Op::Eq, "1")], false), threads), Err(error));
            }
        }
    }
}

#[test]
fn columns_that_only_a_late_record_has() {
    let line = "{\"a\":1}\n".repeat(60_000);
    let text = format!("{line}{{\"a\":2,\"b\":{{\"c\":7}}}}\n{line}");
    for suffix in [".ndjson", ".json"] {
        let text = if suffix == ".json" { format!("[{}]", text.trim_end().replace('\n', ",")) } else { text.clone() };
        let file = TempFile::new(suffix, &text);
        let with = |name: &str| QueryOptions { extra_columns: vec![name.into()], ..filter(&[Predicate::new(1, Op::Eq, "7")], false) };
        for threads in THREADS {
            assert_eq!(parallel::count_rows_where(&file, &with("b.c"), threads), Ok(1));
            assert_eq!(parallel::count_rows_where(&file, &with("b.d"), threads), Err(Error::UnknownColumn));
            let c = parallel::scan_columns(&file, &with("b.c"), threads).unwrap();
            assert_eq!((c.n_rows, c.columns.len(), &c.columns[0].data[..]), (1, 1, &b"2"[..]));
            assert_eq!(parallel::scan_columns(&file, &with("b.d"), threads).err(), Some(Error::UnknownColumn));
        }
    }
    let file = TempFile::new(".csv", "a\n1\n");
    let options = QueryOptions { extra_columns: vec!["b".into()], ..filter(&[Predicate::new(1, Op::Eq, "7")], false) };
    assert_eq!(parallel::count_rows_where(&file, &options, 1), Err(Error::UnknownColumn));
    assert_eq!(parallel::scan_columns(&file, &options, 1).err(), Some(Error::UnknownColumn));
}

#[test]
fn rows_of_the_wrong_length_keep_columns_aligned() {
    let file = TempFile::new(".csv", "a,b\n1\n2,x,extra\n3,y\n");
    let c = parallel::scan_columns(&file, &filter(&[], false), 1).unwrap();
    assert_eq!((c.n_rows, c.columns.len()), (3, 2));
    assert_eq!((&c.columns[0].data[..], &c.columns[0].offsets[..]), (&b"123"[..], &[0, 1, 2, 3][..]));
    assert_eq!((&c.columns[1].data[..], &c.columns[1].offsets[..]), (&b"xy"[..], &[0, 0, 1, 2][..]));
}

#[test]
fn errors() {
    let empty = TempFile::new(".csv", "");
    assert_eq!(parallel::count_rows(&empty, 2), Err(Error::EmptyFile));
    assert_eq!(parallel::scan_columns(&empty, &filter(&[], false), 2).err(), Some(Error::EmptyFile));
    let torn = TempFile::new(".csv", "a,b\n1,\"x\n2,y\n");
    let any = [Predicate::new(1, Op::Eq, "x")];
    assert_eq!(parallel::count_rows_where(&torn, &filter(&any, false), 1), Err(Error::UnterminatedQuote));
    assert_eq!(parallel::scan_columns(&torn, &filter(&[], false), 1).err(), Some(Error::UnterminatedQuote));
}

/// The rows as text, how reading ended, and whether [`parallel::write_rows`] did it.
fn written(path: &Path, options: &QueryOptions, threads: usize, most: usize) -> (String, Result<bool>) {
    let mut text = Vec::new();
    let write = |out: &mut Vec<u8>, row: Row<'_>| {
        out.extend(row.iter().flat_map(|f| [f, &b"|"[..]].concat()));
        out.push(b'\n');
        Ok(())
    };
    let end = parallel::write_rows(path, options, threads, write, |bytes| {
        text.extend_from_slice(bytes);
        text.len() < most
    });
    (String::from_utf8(text).unwrap(), end)
}

fn read(path: &Path, options: &QueryOptions) -> (String, Result<bool>) {
    let mut q = Query::open(path, options.clone()).unwrap();
    let mut text = String::new();
    loop {
        match q.advance() {
            Ok(false) => return (text, Ok(true)),
            Err(e) => return (text, Err(e)),
            Ok(true) => {
                text.extend(q.row().iter().map(|f| std::str::from_utf8(f).unwrap().to_owned() + "|"));
                text.push('\n');
            }
        }
    }
}

#[test]
fn rows_are_written_in_order() {
    // Large enough for several blocks.
    let n = 120_000;
    let csv = |i: usize| format!("{i},\"text {}\",{}\n", if i.is_multiple_of(7) { "\n\"\"" } else { "," }, i % 10);
    let json = |i: usize| format!("{{\"id\":{i},\"text\":\"\\u00e9 {i}\"{}}}\n", if i == n / 2 { ",\"rare\":1" } else { "" });
    let rows = |row: &dyn Fn(usize) -> String| (0..n).map(row).collect::<String>();
    let few = |column| vec![Predicate::new(column, Op::Eq, "3")];

    let first = TempFile::new(".csv", &("id,text,n\n".to_string() + &rows(&csv)));
    let second = TempFile::new(".csv", &("n,id,text\n".to_string() + &rows(&|i| format!("{},{i},x\n", i % 10))));
    let broken = TempFile::new(".csv", &("id,text,n\n".to_string() + &rows(&csv) + "1,\"no end\n" + &csv(1).replace('"', "")));
    let lines = TempFile::new(".ndjson", &(rows(&json)));
    let broken_lines = TempFile::new(".ndjson", &(rows(&json) + "{\"id\":}\n" + &rows(&json)));
    let all = QueryOptions::default;
    let cases: Vec<(&TempFile, QueryOptions)> = vec![
        (&first, all()),
        (&first, QueryOptions { predicates: few(2), ..all() }),
        (&first, QueryOptions { columns: Some(vec![2, 0, 9]), stop_after_column: Some(9), negate: true, predicates: few(2), ..all() }),
        (&first, QueryOptions { more_files: vec![second.0.clone(), first.0.clone()], ..all() }),
        (&broken, all()),
        (&lines, all()),
        (&lines, QueryOptions { extra_columns: vec!["rare".into()], columns: Some(vec![2, 0]), ..all() }),
        (&lines, QueryOptions { extra_columns: vec!["rare".into()], ..all() }),
        (&lines, QueryOptions { extra_columns: vec!["none".into()], ..all() }),
        (&broken_lines, all()),
        (&lines, QueryOptions { more_files: vec![broken_lines.0.clone()], columns: Some(vec![1]), ..all() }),
    ];
    for (i, (file, options)) in cases.iter().enumerate() {
        let want = read(&file.0, options);
        for threads in [2, 3, 8] {
            assert!(written(&file.0, options, threads, usize::MAX) == want, "case {i}, {threads} threads");
        }
        let mut q = Query::open(&file.0, options.clone()).unwrap();
        let mut csv = Vec::new();
        let end = loop {
            match q.advance() {
                Ok(true) => {
                    for (i, field) in q.row().iter().enumerate() {
                        csv.extend((i > 0).then_some(b','));
                        write_field(&mut csv, field, b',');
                    }
                    csv.push(b'\n');
                }
                end => break end.map(|_| true),
            }
        };
        for threads in [2, 8] {
            let mut got = Vec::new();
            let got_end = parallel::write_csv(&file.0, options, threads, |bytes| {
                got.extend_from_slice(bytes);
                true
            });
            assert!((got, got_end) == (csv.clone(), end), "case {i} as CSV, {threads} threads");
        }
        // Whoever reads the output has enough.
        let (text, end) = written(&file.0, options, 4, 1);
        assert!(want.0.starts_with(&text) && (want.0.len() < 1 << 20 || (end == Ok(true) && text.len() < want.0.len())), "case {i}");
    }
}

#[test]
fn rows_that_one_thread_writes() {
    let big = "{\"a\":1}\n".repeat(200_000);
    let list = TempFile::new(".json", &(format!("[{}]", "{\"a\":1},".repeat(100_000) + "{\"a\":1}")));
    let (lines, small) = (TempFile::new(".ndjson", &big), TempFile::new(".csv", "a\n1\n"));
    let limit = QueryOptions { limit: Some(3), ..Default::default() };
    for (file, options, threads) in [(&list, &Default::default(), 4), (&small, &Default::default(), 4), (&lines, &limit, 4), (&lines, &Default::default(), 1)] {
        assert_eq!(written(&file.0, options, threads, usize::MAX), (String::new(), Ok(false)));
    }
}

/// The other threads must not wait for one that is gone.
#[test]
fn a_panic_does_not_hang() {
    let lines = TempFile::new(".ndjson", &"{\"a\":1}\n".repeat(1_000_000));
    let calls = std::sync::atomic::AtomicUsize::new(0);
    let write = |_: &mut Vec<u8>, _: Row<'_>| {
        assert!(calls.fetch_add(1, std::sync::atomic::Ordering::Relaxed) != 300_000, "on purpose");
        Ok(())
    };
    let end = std::panic::catch_unwind(|| parallel::write_rows(&lines.0, &Default::default(), 4, write, |_| true));
    assert!(!matches!(end, Ok(Ok(_))));
}
