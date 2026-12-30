//! Several files must give exactly what one file with all of their rows gives.

mod common;

use common::{all_rows, in_every_format, TempFile};
use scanio_core::{parallel, Error, Format, Op, Predicate, Query, QueryOptions};

const HEADER: [&str; 3] = ["g", "v", "note"];

fn table(rows: std::ops::Range<usize>) -> Vec<Vec<String>> {
    let row = |i: usize| vec![format!("g{}", i * 31 % 17), format!("{}", (i * 7919 % 10007) as f64 / 10.0), "a, \"b\"".repeat(i % 3)];
    rows.map(row).collect()
}

fn together(files: &[TempFile], options: QueryOptions) -> QueryOptions {
    QueryOptions { more_files: files[1..].iter().map(|f| f.0.clone()).collect(), ..options }
}

#[test]
fn like_one_file() {
    let n = 60_000;
    for (kind, (suffix, text)) in in_every_format(&HEADER, &table(0..n)).into_iter().enumerate() {
        let whole = TempFile::new(suffix, &text);
        // One without rows, small ones and large ones.
        let cuts = [0, 1, 1, 40, 41, 30_000, n];
        let files: Vec<_> = cuts.windows(2).map(|w| TempFile::new(suffix, &in_every_format(&HEADER, &table(w[0]..w[1]))[kind].1)).collect();
        for predicates in [vec![], vec![Predicate::new(1, Op::Gt, "500")]] {
            let one = QueryOptions { predicates, ..Default::default() };
            let all = together(&files, one.clone());
            let open = || Query::open(&files[0], all.clone()).unwrap();
            let sequential = || Query::open(&whole, one.clone()).unwrap();

            let rows = all_rows(&mut sequential()).unwrap();
            assert!(rows.len() > 20_000);
            assert_eq!(all_rows(&mut open()).unwrap(), rows, "{suffix}");
            assert_eq!(open().count(), Ok(rows.len()));
            let limit = 35_000.min(rows.len());
            let mut limited = Query::open(&files[0], QueryOptions { limit: Some(limit), ..all.clone() }).unwrap();
            assert_eq!(all_rows(&mut limited).unwrap(), rows[..limit]);

            let groups = |g: scanio_core::Groups| format!("{:?}", g.into_entries());
            let want = groups(scanio_core::group_by(&mut sequential(), 0, 1).unwrap());
            assert_eq!(groups(scanio_core::group_by(&mut open(), 0, 1).unwrap()), want);
            let top = format!("{:?}", scanio_core::top_k(&mut sequential(), 1, 50, true).unwrap());
            assert_eq!(format!("{:?}", scanio_core::top_k(&mut open(), 1, 50, true).unwrap()), top);
            let stats = format!("{:?}", scanio_core::stats(&mut sequential()).unwrap());
            assert_eq!(format!("{:?}", scanio_core::stats(&mut open()).unwrap()), stats);
            let list = |f: scanio_core::Frequencies| f.iter().map(|(value, n)| (value.to_vec(), n)).collect::<Vec<_>>();
            let counts = list(scanio_core::frequencies(&mut sequential(), 0).unwrap());
            assert_eq!(list(scanio_core::frequencies(&mut open(), 0).unwrap()), counts);
            let columns = parallel::scan_columns(&whole, &one, 1).unwrap();
            let sum = format!("{:?}", parallel::aggregate(&whole, &one, 1, 1).unwrap());

            for threads in [0, 1, 2, 7] {
                let path = &files[0];
                assert_eq!(parallel::count_rows_where(path, &all, threads), Ok(rows.len()), "{suffix} {threads}");
                assert_eq!(groups(parallel::group_by(path, &all, 0, 1, threads).unwrap()), want);
                assert_eq!(format!("{:?}", parallel::top_k(path, &all, 1, 50, true, threads).unwrap()), top);
                assert_eq!(format!("{:?}", parallel::stats(path, &all, threads).unwrap()), stats);
                assert_eq!(list(parallel::frequencies(path, &all, 0, threads).unwrap()), counts);
                assert_eq!(format!("{:?}", parallel::aggregate(path, &all, 1, threads).unwrap()), sum);
                let got = parallel::scan_columns(path, &all, threads).unwrap();
                assert_eq!((got.n_rows, got.ragged), (columns.n_rows, columns.ragged));
                for (a, b) in got.columns.iter().zip(&columns.columns) {
                    assert!(a.data == b.data && a.offsets == b.offsets);
                }
            }
        }
    }
}

#[test]
fn columns_in_another_order() {
    let files = [TempFile::new(".csv", "a,b,c\n1,2,3\n"), TempFile::new(".csv", "c,a,b\n\"6\"\"\",4,5\n9\n7,8,9,more\n")];
    let want = [vec!["1", "2", "3"], vec!["4", "5", "6\""], vec!["", "", "9"], vec!["8", "9", "7", "more"]];
    let options = together(&files, QueryOptions::default());
    assert_eq!(all_rows(&mut Query::open(&files[0], options.clone()).unwrap()).unwrap(), want);
    // Columns are looked at that are behind the last one asked for in this file.
    let filter = QueryOptions { predicates: vec![Predicate::new(0, Op::Gte, "4")], ..options };
    assert_eq!(parallel::count_rows_where(&files[0], &filter, 1), Ok(2));
    let c = parallel::scan_columns(&files[0], &QueryOptions { predicates: vec![], columns: Some(vec![0]), stop_after_column: Some(0), ..filter }, 1).unwrap();
    assert_eq!(c.columns[0].data, b"148");
}

#[test]
fn files_that_do_not_fit() {
    let csv = |text| TempFile::new(".csv", text);
    for (second, error) in [("a\n1\n", Error::ColumnsDiffer), ("a,b\n1,\"x\n", Error::UnterminatedQuote), ("a,b\r1,2\r", Error::UnsupportedLineEnding)] {
        let files = [csv("a,b\n1,2\n"), csv(second)];
        let options = together(&files, QueryOptions { predicates: vec![Predicate::new(0, Op::Eq, "1")], ..Default::default() });
        let sequential = Query::open(&files[0], options.clone()).and_then(|mut q| q.count());
        assert_eq!((sequential, parallel::count_rows_where(&files[0], &options, 0)), (Err(error), Err(error)), "{second:?}");
    }
    let files = [csv("a\n1\n"), TempFile::unwritten(".csv")];
    assert_eq!(Query::open(&files[0], together(&files, QueryOptions::default())).err(), Some(Error::FileNotFound));
}

#[test]
fn files_without_records() {
    let json = |text| TempFile::new(".json", text);
    for texts in [["", "[]", "{\"a\":1}"], ["[]", " \n", "[{\"a\":1}]"], ["{\"a\":1}", "[]", "\n"]] {
        let files = texts.map(json);
        let options = together(&files, QueryOptions { format: Some(Format::Ndjson), ..Default::default() });
        assert_eq!(all_rows(&mut Query::open(&files[0], options.clone()).unwrap()).unwrap(), [["1"]], "{texts:?}");
        assert_eq!(parallel::count_rows_where(&files[0], &options, 0), Ok(1), "{texts:?}");
        let filter = QueryOptions { predicates: vec![Predicate::new(0, Op::Eq, "1")], ..options };
        assert_eq!(parallel::count_rows_where(&files[0], &filter, 0), Ok(1), "{texts:?}");
    }
    let broken = ["[] x", "{\"a\":1}"].map(json);
    let options = together(&broken, QueryOptions::default());
    assert_eq!(Query::open(&broken[0], options.clone()).err(), Some(Error::InvalidJson));
    assert_eq!(parallel::count_rows_where(&broken[0], &options, 0), Err(Error::InvalidJson));
}
