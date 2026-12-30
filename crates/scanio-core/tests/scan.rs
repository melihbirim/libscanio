//! Reading, filtering, projecting, sorting and aggregating.

mod common;

use common::{all_rows, in_every_format, query, rows, TempFile};
use scanio_core::Format::{Csv, Ndjson};
use scanio_core::{
    aggregate, group_by, last_column, order_by, read_rows, top_k, BatchOptions, Error, Format, Op, Predicate, Query,
    QueryOptions, Scanner, ScannerOptions,
};

const PEOPLE: &str = "id,name,age\n1,Alice,30\n2,Bob,25\n3,Carol,35\n4,Dave,\n5,Eve,9\n";

fn filter(predicates: Vec<Predicate>) -> QueryOptions {
    QueryOptions { predicates, ..Default::default() }
}

fn everything() -> QueryOptions {
    QueryOptions::default()
}

#[test]
fn lines() {
    for (text, want) in [
        ("a,b\n1,2\n3,4\n", &["1|2", "3|4"][..]),
        ("a,b\r\n1,2\r\n3,4\r\n", &["1|2", "3|4"]),
        ("a,b\n1,2\n3,4", &["1|2", "3|4"]),
        ("a,b\n1,2\r", &["1|2"]),
        ("a,b\n1\n1,2,3\n\n", &["1", "1|2|3", ""]),
        ("a,b\n\"x,y\",\"say \"\"hi\"\"\"\n", &["x,y|say \"hi\""]),
        ("a,b\n", &[]),
        ("a,b", &[]),
    ] {
        for chunk_size in [1, 2, 3, 5, 7, 64] {
            let options = QueryOptions { chunk_size: Some(chunk_size), ..Default::default() };
            assert_eq!(rows(text, Csv, options), want, "{text:?} in chunks of {chunk_size}");
        }
    }
}

#[test]
fn headers() {
    assert_eq!(query("a,\"b,c\"\n1,2\n", Csv, everything()).header(), [b"a".to_vec(), b"b,c".to_vec()]);
    assert_eq!(query("{\"x\":1,\"y\":null}\n", Ndjson, everything()).header(), [b"x".to_vec(), b"y".to_vec()]);
    let q = query(PEOPLE, Csv, everything());
    assert_eq!((q.column_index(b"age"), q.column_index(b"Age")), (Some(2), None));
}

#[test]
fn files_that_cannot_be_read() {
    let empty = TempFile::new(".csv", "");
    assert_eq!(Query::open(&empty, everything()).err(), Some(Error::EmptyFile));
    assert_eq!(Query::open(TempFile::unwritten(".csv"), everything()).err(), Some(Error::FileNotFound));
    let mut q = query("a,b\n1,2\n3,\"4\n", Csv, everything());
    assert_eq!(all_rows(&mut q), Err(Error::UnterminatedQuote));
}

#[test]
fn other_delimiters() {
    let options = QueryOptions { delimiter: Some(b'\t'), ..Default::default() };
    assert_eq!(rows("a\tb\n1,5\t2\n", Csv, options), ["1,5|2"]);
}

#[test]
fn json_values_are_text() {
    let text = concat!(
        r#"{"s":"x\u00e9\n\"q\"","n":-1.50,"t":true,"z":"x"}"#, "\n",
        r#"{"n":1e3,"s":"\ud83d\ude00","z":null}"#, "\n",
        r#"{"other":1}"#, "\n",
    );
    let want = ["xé\n\"q\"|-1.50|true|x", "😀|1e3||", "|||"];
    for chunk_size in [1, 3, 8, 4096] {
        let options = QueryOptions { chunk_size: Some(chunk_size), ..Default::default() };
        assert_eq!(rows(text, Ndjson, options), want);
    }
    let mut nested = query("{\"a\":1}\n{\"a\":{\"b\":1}}\n", Ndjson, everything());
    assert_eq!(all_rows(&mut nested).unwrap(), [["1"], [r#"{"b":1}"#]]);
    let mut cut = query("{\"a\":1}\n{\"a\":2\n", Ndjson, everything());
    assert!(all_rows(&mut cut).is_err());
}

#[test]
fn json_null_is_empty_wherever_it_stands() {
    let lines = [
        r#"{"a":1,"b":"x"}"#,
        r#"{"a":null,"b":"x"}"#,
        r#"{"b":"x","a":null}"#,
        "{\"a\":null\t,\"b\":\"x\"}",
        r#"{"a" : null , "b":"\u0078"}"#,
        r#"{"a":"null","b":"x"}"#,
    ];
    let want = ["1|x", "|x", "|x", "|x", "|x", "null|x"];
    for text in [lines.join("\n"), format!("[{}]", lines.join(",\n"))] {
        assert_eq!(rows(&text, Ndjson, everything()), want);
        for (value, n) in [("null", 1), ("", 4)] {
            let options = || QueryOptions { predicates: vec![Predicate::new(0, Op::Eq, value)], ..Default::default() };
            assert_eq!(rows(&text, Ndjson, options()).len(), n);
            assert_eq!(query(&text, Ndjson, options()).count().unwrap(), n);
        }
    }
}

#[test]
fn json_arrays_in_any_layout() {
    for text in [
        r#"[{"a":1,"b":"x"},{"a":2,"b":"}{],"}]"#,
        "[\n  {\n    \"a\": 1,\n    \"b\": \"x\"\n  },\n  {\n    \"a\": 2,\n    \"b\": \"}{],\"\n  }\n]\n",
        " \n\t[ {\"a\":1,\"b\":\"x\"} , {\"a\":2,\"b\":\"}{],\"} ] ",
    ] {
        for chunk_size in [1, 2, 7, 4096] {
            // The first chunk has to reach the `[`.
            let chunk_size = chunk_size + text.find('[').unwrap();
            let options = || QueryOptions { chunk_size: Some(chunk_size), ..Default::default() };
            assert_eq!(rows(text, Ndjson, options()), ["1|x", "2|}{],"], "{text}");
            assert_eq!(query(text, Ndjson, options()).count(), Ok(2), "{text}");
        }
    }
}

#[test]
fn filters() {
    let run = |predicates| rows(PEOPLE, Csv, QueryOptions { columns: Some(vec![0]), ..filter(predicates) });
    // Numbers compare as numbers: 9 is less than 25.
    assert_eq!(run(vec![Predicate::new(2, Op::Gt, "25")]), ["1", "3"]);
    assert_eq!(run(vec![Predicate::new(2, Op::Eq, "25.0")]), ["2"]);
    assert_eq!(run(vec![Predicate::new(1, Op::Gte, "Carol")]), ["3", "4", "5"]);
    assert_eq!(run(vec![Predicate::new(1, Op::Neq, "Bob"), Predicate::new(0, Op::Lte, "3")]), ["1", "3"]);
    assert_eq!(run(vec![Predicate::is_in(1, ["Bob", "Eve", "bob"])]), ["2", "5"]);
    assert_eq!(run(vec![Predicate::is_in(2, ["9.0", "3e1"])]), ["1", "5"]);
    assert_eq!(run(vec![Predicate::is_in(0, ["1", "2"]), Predicate::new(2, Op::Lt, "30")]), ["2"]);
    assert_eq!(run(vec![Predicate::is_in(0, [""; 0])]), [""; 0]);
    // "nan" and "inf" are text.
    let text = "v\nnan\ninf\n5\n";
    assert_eq!(rows(text, Csv, filter(vec![Predicate::new(0, Op::Eq, "nan")])), ["nan"]);
}

#[test]
fn negated_filters_return_the_rest() {
    let ragged = format!("{PEOPLE}6\n");
    for predicates in [
        vec![Predicate::new(2, Op::Gt, "20")],
        vec![Predicate::new(2, Op::Gt, "20"), Predicate::new(0, Op::Eq, "1")],
        vec![Predicate::is_in(1, ["Bob"])],
        vec![],
    ] {
        let options = |negate| QueryOptions { negate, ..filter(predicates.clone()) };
        let (kept, rejected) = (rows(&ragged, Csv, options(false)), rows(&ragged, Csv, options(true)));
        assert_eq!(kept.len() + rejected.len(), 6);
        assert!(kept.iter().all(|r| !rejected.contains(r)));
        assert_eq!(query(&ragged, Csv, options(true)).count(), Ok(rejected.len()));
        // A row without the column cannot match.
        assert_eq!(rejected.contains(&"6".to_string()), !predicates.is_empty());
    }
}

#[test]
fn projection_and_limit() {
    let options = QueryOptions { columns: Some(vec![2, 0, 2]), limit: Some(2), ..Default::default() };
    assert_eq!(rows(PEOPLE, Csv, options), ["30|1|30", "25|2|25"]);
    assert_eq!(rows(PEOPLE, Csv, QueryOptions { limit: Some(0), ..Default::default() }), [""; 0]);
    let options = QueryOptions { negate: true, limit: Some(1), ..filter(vec![Predicate::new(0, Op::Eq, "1")]) };
    assert_eq!(rows(PEOPLE, Csv, options), ["2|Bob|25"]);
}

#[test]
fn stopping_after_a_column() {
    let stop = |stop| QueryOptions { stop_after_column: Some(stop), ..Default::default() };
    assert_eq!(rows("a,b,c\n1,2,\"3\"\"\",4\n\"5\"\"\",6,\"7\"\"\"\n8\n", Csv, stop(1)), ["1|2", "5\"|6", "8"]);
    // A bad quote is an error wherever it is.
    for text in ["a,b,c\n1,2,\"3\n4\n", "a,b,c\n1,2,\"3\",\"4\n"] {
        assert_eq!(query(text, Csv, stop(1)).advance(), Err(Error::UnterminatedQuote), "{text}");
    }
    assert_eq!(rows("a,b\n1,2\n", Csv, stop(9)), ["1|2"]);
    assert_eq!(rows("{\"a\":1,\"b\":2,\"c\":3}\n", Ndjson, stop(1)), ["1|2"]);
    assert_eq!(rows("{\"a\":1,\"b\":2}\n", Ndjson, stop(9)), ["1|2"]);
    let mut cut = query("{\"a\":1,\"b\":2}\n{\"a\":1,\"b\"\n", Ndjson, stop(0));
    assert!(all_rows(&mut cut).is_err());

    let predicates = [Predicate::new(3, Op::Eq, "x"), Predicate::new(1, Op::Eq, "x")];
    assert_eq!(last_column(&[], []), None);
    assert_eq!(last_column(&[], [4]), Some(4));
    assert_eq!(last_column(&predicates, []), Some(3));
    assert_eq!(last_column(&predicates, [2, 7]), Some(7));
}

#[test]
fn counts() {
    for (text, want) in [("a\n1\n2\n", 2), ("a\n1\n2", 2), ("a\n", 0), ("a", 0), ("a\n\n\n", 2)] {
        assert_eq!(query(text, Csv, everything()).count(), Ok(want), "{text:?}");
        let mut one_byte_at_a_time = query(text, Csv, QueryOptions { chunk_size: Some(1), ..Default::default() });
        assert_eq!(one_byte_at_a_time.count(), Ok(want), "{text:?}");
    }
    let limited = QueryOptions { limit: Some(2), ..Default::default() };
    assert_eq!(query(PEOPLE, Csv, limited).count(), Ok(2));
    let filtered = QueryOptions { limit: Some(1), ..filter(vec![Predicate::new(0, Op::Gt, "1")]) };
    assert_eq!(query(PEOPLE, Csv, filtered).count(), Ok(1));
}

#[test]
fn formats_by_file_name() {
    for (name, want) in [("a.csv", Csv), ("a.ndjson", Ndjson), ("a.jsonl", Ndjson), ("a.json", Ndjson), ("A.JSON", Ndjson), ("a.NdJson", Ndjson), ("a", Csv), ("json", Csv)] {
        assert_eq!(Format::of(name.as_ref()), want, "{name}");
    }
    let file = TempFile::new(".txt", "{\"a\":1}\n");
    let q = Query::open(&file, QueryOptions { format: Some(Ndjson), ..Default::default() }).unwrap();
    assert_eq!(q.header(), [b"a".to_vec()]);
}

#[test]
fn every_format_gives_the_same_rows() {
    let table: Vec<Vec<String>> =
        (0..500).map(|i| vec![i.to_string(), format!("n, \"{}\"", i % 7), (i * 37 % 101).to_string()]).collect();
    let options = || QueryOptions { columns: Some(vec![1, 0]), ..filter(vec![Predicate::new(2, Op::Lt, "50")]) };
    let files = in_every_format(&["id", "name", "v"], &table).map(|(suffix, text)| TempFile::new(suffix, &text));
    let results = files.each_ref().map(|f| all_rows(&mut Query::open(f, options()).unwrap()).unwrap());
    let want: Vec<Vec<String>> = table
        .iter()
        .filter(|r| r[2].parse::<i32>().unwrap() < 50)
        .map(|r| vec![r[1].clone(), r[0].clone()])
        .collect();
    for got in results {
        assert_eq!(got, want);
    }
}

#[test]
fn aggregates() {
    let run = |text: &str, column| aggregate(&mut query(text, Csv, everything()), column).unwrap();
    let a = run(PEOPLE, 2);
    assert_eq!((a.count, a.sum, a.min, a.max, a.avg()), (4, 99.0, Some(9.0), Some(35.0), Some(24.75)));
    let a = run("v\nnan\ninf\nx\n\n-2\n", 0);
    assert_eq!((a.count, a.sum), (1, -2.0));
    let none = run("v\nx\n", 0);
    assert_eq!((none.count, none.min, none.max, none.avg()), (0, None, None, None));
    let mut filtered = query(PEOPLE, Csv, filter(vec![Predicate::new(0, Op::Lt, "3")]));
    assert_eq!(aggregate(&mut filtered, 2).unwrap().sum, 55.0);
}

#[test]
fn groups() {
    let text = "g,v\nb,1\na,2\nb,x\nb,3\nc,\n";
    let groups = group_by(&mut query(text, Csv, everything()), 0, 1).unwrap().into_entries();
    let got: Vec<_> = groups.iter().map(|(k, a)| (k.as_slice(), a.count, a.sum, a.avg())).collect();
    // In order of appearance; a group exists even if none of its values is a number.
    assert_eq!(got, [(&b"b"[..], 2, 4.0, Some(2.0)), (b"a", 1, 2.0, Some(2.0)), (b"c", 0, 0.0, None)]);
    let nothing = filter(vec![Predicate::new(0, Op::Eq, "z")]);
    assert!(group_by(&mut query(text, Csv, nothing), 0, 1).unwrap().entries().is_empty());
    let json = "{\"g\":\"x\",\"v\":1}\n{\"g\":\"x\",\"v\":2}\n";
    assert_eq!(group_by(&mut query(json, Ndjson, everything()), 0, 1).unwrap().entries()[0].1.sum, 3.0);
}

#[test]
fn best_rows() {
    let run = |k, descending, options| -> Vec<(f64, String)> {
        let top = top_k(&mut query(PEOPLE, Csv, options), 2, k, descending).unwrap();
        top.iter().map(|(key, row)| (*key, String::from_utf8_lossy(row.get(1).unwrap()).into_owned())).collect()
    };
    let named = |v: &[(f64, &str)]| v.iter().map(|(k, n)| (*k, n.to_string())).collect::<Vec<_>>();
    assert_eq!(run(2, true, everything()), named(&[(35.0, "Carol"), (30.0, "Alice")]));
    assert_eq!(run(2, false, everything()), named(&[(9.0, "Eve"), (25.0, "Bob")]));
    assert_eq!(run(99, true, everything()).len(), 4); // Dave has no age
    assert_eq!(run(0, true, everything()), []);
    assert_eq!(run(1, true, filter(vec![Predicate::new(0, Op::Neq, "3")])), named(&[(30.0, "Alice")]));
    let nan = top_k(&mut query("v\nnan\n1\n2\n", Csv, everything()), 0, 1, true).unwrap();
    assert_eq!(nan[0].0, 2.0);
}

#[test]
fn sorted_rows() {
    let sort = |text: &str, format, column, descending| -> Vec<String> {
        let sorted = order_by(&mut query(text, format, everything()), column, descending).unwrap();
        sorted.iter().map(|r| String::from_utf8_lossy(r.get(0).unwrap()).into_owned()).collect()
    };
    assert_eq!(sort("v\n10\n9\n1.5\n", Csv, 0, false), ["1.5", "9", "10"]);
    assert_eq!(sort("v\n10\n9\n1.5\n", Csv, 0, true), ["10", "9", "1.5"]);
    assert_eq!(sort("v\nb\nB\na\n", Csv, 0, false), ["B", "a", "b"]);
    assert_eq!(sort("{\"v\":2}\n{\"v\":1}\n", Ndjson, 0, false), ["1", "2"]);
    assert_eq!(sort("v\n", Csv, 0, false), [""; 0]);
    // Equal keys keep their order.
    assert_eq!(sort("n,k\n1,x\n2,x\n3,a\n4,x\n", Csv, 1, false), ["3", "1", "2", "4"]);
}

/// Numbers and text do not compare consistently with each other (`9 < 10`,
/// `10 < 9a`, `9a < 9`... ), so the order is unspecified, but no row may be lost
/// and nothing may crash.
#[test]
fn sorting_a_mixed_column_keeps_every_row() {
    let mut text = String::from("v\n");
    let mut n = 12345u64;
    for _ in 0..20_000 {
        n = n.wrapping_mul(6364136223846793005).wrapping_add(1442695040888963407);
        let v = n >> 40;
        text += &(if v % 3 == 0 { format!("{}a\n", v % 1000) } else { format!("{}\n", v % 1000) });
    }
    let sorted = order_by(&mut query(&text, Csv, everything()), 0, false).unwrap();
    let mut got: Vec<Vec<u8>> = sorted.iter().map(|r| r.get(0).unwrap().to_vec()).collect();
    let mut want: Vec<Vec<u8>> = text.lines().skip(1).map(|l| l.as_bytes().to_vec()).collect();
    got.sort();
    want.sort();
    assert_eq!(got, want);
}

#[test]
fn batches() {
    let batch = |q: &mut Query, max_rows, target_bytes| {
        read_rows(q, BatchOptions { max_rows, target_bytes }).map(|b| b.map(|b| String::from_utf8(b).unwrap()))
    };
    let mut q = query("a,b\n1,\"x\"\"y\"\n2,z\n3,w\n", Csv, everything());
    assert_eq!(batch(&mut q, 0, 1), Err(Error::InvalidBatchSize));
    assert_eq!(batch(&mut q, 1, 0), Err(Error::InvalidBatchSize));
    assert_eq!(batch(&mut q, 65537, 1), Err(Error::InvalidBatchSize));
    // Refused requests consume nothing, and one row always fits.
    assert_eq!(batch(&mut q, 10, 1).unwrap().unwrap(), r#"[["1","x\"y"]]"#);
    assert_eq!(batch(&mut q, 10, 1000).unwrap().unwrap(), r#"[["2","z"],["3","w"]]"#);
    assert_eq!(batch(&mut q, 10, 1000), Ok(None));
}

#[test]
fn scanner() {
    let mut s = Scanner::from_bytes("a,b\n1,2\n3,4\n5,6", ScannerOptions::default()).unwrap();
    assert!(s.advance().unwrap());
    assert_eq!((s.line(), s.row().get(1), s.row().get(2)), (&b"1,2"[..], Some(&b"2"[..]), None));
    assert_eq!(s.count_remaining(), Ok(2));
    assert_eq!(s.advance(), Ok(false));
}
