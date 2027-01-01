//! Validation rules, reports and routing rows to files.

mod common;

use common::{strings, TempFile};
use scanio_core::ErrorKind::*;
use scanio_core::Format::{self, Csv, Ndjson};
use scanio_core::{read_validated_rows, validate_to_files, BatchOptions, Error, ErrorKind, Report, Validator};

fn open(text: &str, format: Format, schema: &str) -> Validator {
    Validator::from_bytes(text, format, schema.as_bytes()).unwrap()
}

fn report(text: &str, schema: &str) -> Report {
    open(text, Csv, schema).report(100).unwrap()
}

/// Row, kind and value of each error.
fn errors(text: &str, schema: &str) -> Vec<(u64, ErrorKind, String)> {
    let value = |v: &[u8]| String::from_utf8_lossy(v).into_owned();
    report(text, schema).errors.iter().map(|e| (e.row, e.error.kind, value(&e.value))).collect()
}

/// Whether one value passes `rule`.
fn passes(rule: &str, value: &str) -> bool {
    errors(&format!("v\n\"{value}\"\n"), &format!("{{\"v\":{rule}}}")).is_empty()
}

fn found(list: &[(u64, ErrorKind, &str)]) -> Vec<(u64, ErrorKind, String)> {
    list.iter().map(|(r, k, v)| (*r, *k, v.to_string())).collect()
}

#[test]
fn a_clean_file() {
    let r = report("id,amount\n1,10\n2,20\n", r#"{"id":{"type":"integer","required":true},"amount":{"min":0}}"#);
    assert_eq!((r.rows_total(), r.rows_valid, r.rows_invalid, r.errors_total), (2, 2, 0, 0));
    assert!(!r.truncated());
}

#[test]
fn each_rule_has_its_own_kind() {
    let text = "id,amount,status,code\nabc,5,new,XY\n2,-1,new,XY\n3,5,bogus,XY\n4,5,new,TOOLONG\n5,5,new,\n6,99,new,X\n";
    let schema = r#"{"id":{"type":"integer"},"amount":{"type":"float","min":0,"max":50},
        "status":{"one_of":["new","paid"]},"code":{"required":true,"min_len":2,"max_len":4}}"#;
    assert_eq!(
        errors(text, schema),
        found(&[
            (1, BadType, "abc"),
            (2, BelowMin, "-1"),
            (3, NotInSet, "bogus"),
            (4, TooLong, "TOOLONG"),
            (5, MissingRequired, ""),
            (6, AboveMax, "99"),
            (6, TooShort, "X"),
        ])
    );
}

#[test]
fn text_after_a_closing_quote() {
    let text = "a,b\n\"1\"x,\"2\"\n\"1\",\"p\"\"q\"r\n1,\"p\"\"q\"\n";
    assert_eq!(
        errors(text, r#"{"a":{"type":"integer"}}"#),
        found(&[(1, TextAfterQuote, "1x"), (1, BadType, "1x"), (2, TextAfterQuote, "p\"qr")])
    );
}

#[test]
fn blank_values_are_missing_values() {
    // Not an error for each rule of a column that is allowed to be empty.
    let text = "id,note\n1,\n2,   \n3,hello\n";
    assert_eq!(errors(text, r#"{"note":{"type":"integer","min_len":3}}"#), found(&[(3, BadType, "hello")]));
    assert_eq!(errors("n\n   \nBob\n\"\"\n", r#"{"n":{"required":true}}"#).len(), 2);
}

#[test]
fn rows_of_the_wrong_length_are_one_error() {
    let r = report("a,b,c\n1,2,3\n4,5\n6,7,8,9\n", r#"{"a":{"required":true},"c":{"required":true}}"#);
    assert_eq!((r.rows_total(), r.rows_valid, r.errors_total), (3, 1, 2));
    assert_eq!(r.errors.iter().map(|e| (e.error.column, e.error.kind)).collect::<Vec<_>>(), [
        (None, TooFewFields),
        (None, TooManyFields)
    ]);
    assert_eq!(&r.counts[..2], [1, 1]);
}

#[test]
fn reports_are_capped_but_count_everything() {
    let text = "id\n".to_string() + &"nope\n".repeat(5000);
    let r = open(&text, Csv, r#"{"id":{"type":"integer"}}"#).report(10).unwrap();
    assert_eq!((r.errors.len(), r.errors_total, r.rows_invalid), (10, 5000, 5000));
    assert_eq!(r.errors.last().unwrap().row, 10);
    assert_eq!(r.counts[BadType as usize], 5000);
    assert!(r.truncated());
}

#[test]
fn types() {
    for (kind, good, bad) in [
        ("integer", &["42", "-42", "+42", " 7 "][..], &["4.2", "1e3", "-", "0x10", "1 2"][..]),
        ("float", &["1e3", "-0.5", "7", " 7 "], &["nan", "inf", "x", "1,5"]),
        ("boolean", &["TRUE", "false", "True"], &["1", "yes", "t"]),
        (
            "datetime",
            &[
                "2024-01-31",
                "2024-02-29",
                "2000-02-29",
                "2024-01-31T12:30:00Z",
                "2024-01-31 12:30",
                "2024-01-31T12:30:00.123+02:00",
                "2024-12-31T23:59:60Z",
            ],
            &[
                "2024-13-01",
                "2024-01-32",
                "2023-02-29",
                "1900-02-29",
                "2024-04-31",
                "2024-00-01",
                "2024-01-00",
                "31/01/2024",
                "2024-01-31T99:00",
                "2024-01-31T12:60",
                "2024-01-31T12:30:61",
                "2024-01-31T12:30:00+24:00",
                "2024-01-31Tnonsense",
                "2024-1-31",
            ],
        ),
    ] {
        let rule = format!("{{\"type\":\"{kind}\"}}");
        for v in good {
            assert!(passes(&rule, v), "{v:?} is a {kind}");
        }
        for v in bad {
            assert!(!passes(&rule, v), "{v:?} is not a {kind}");
        }
    }
}

#[test]
fn ranges_lengths_and_sets() {
    let range = r#"{"min":10,"max":100}"#;
    assert!(passes(range, "10") && passes(range, " 100 ") && !passes(range, "9.99") && !passes(range, "100.1"));
    assert_eq!(errors("n\nxyz\n", &format!("{{\"n\":{range}}}")), found(&[(1, BadType, "xyz")]));
    // Characters, not bytes.
    assert!(passes(r#"{"max_len":6}"#, "Zürich") && !passes(r#"{"max_len":5}"#, "Zürich"));
    assert!(passes(r#"{"one_of":[1,"x, y"]}"#, "1") && passes(r#"{"one_of":[1,"x, y"]}"#, "x, y"));
    assert!(!passes(r#"{"one_of":[1,2]}"#, "9"));
    let many: Vec<String> = (0..500).map(|i| format!("\"v{i}\"")).collect();
    let many = format!("{{\"one_of\":[{}]}}", many.join(","));
    assert!(passes(&many, "v0") && passes(&many, "v499") && !passes(&many, "v500"));
}

#[test]
fn schemas_that_would_check_nothing_are_errors() {
    let open = |schema: &str| Validator::from_bytes("id,name\n1,x\n", Csv, schema.as_bytes()).err();
    assert_eq!(open(r#"{"nope":{"required":true}}"#), Some(Error::UnknownColumn));
    for schema in [r#"{"id":{"requred":true}}"#, r#"{"id":{"type":"intger"}}"#, "not json", "[]", ""] {
        assert_eq!(open(schema), Some(Error::BadSchema), "{schema}");
    }
    assert_eq!(open("{}"), None);
}

#[test]
fn streaming() {
    let mut v = open("id,amount\n1,10\n2,oops\n3,30\n", Csv, r#"{"amount":{"type":"float"}}"#);
    let mut seen = Vec::new();
    while v.advance().unwrap() {
        seen.push((v.row_number(), strings(v.row()).join("|"), v.errors().len()));
    }
    assert_eq!(seen, [(1, "1|10".into(), 0), (2, "2|oops".into(), 1), (3, "3|30".into(), 0)]);
    assert_eq!((v.rows_valid(), v.rows_invalid()), (2, 1));
    // A report covers the whole file or nothing.
    let mut started = open("a\n1\n2\n", Csv, "{}");
    started.advance().unwrap();
    assert_eq!(started.report(1).err(), Some(Error::ValidatorAlreadyStarted));
}

#[test]
fn json_rows_follow_the_same_rules() {
    let text = "{\"id\": 1, \"amount\": 10}\n{\"id\": 2, \"amount\": \"oops\"}\n";
    let r = open(text, Ndjson, r#"{"amount":{"type":"float"}}"#).report(9).unwrap();
    assert_eq!((r.rows_total(), r.rows_invalid, r.errors[0].error.kind), (2, 1, BadType));
}

#[test]
fn json_output() {
    let json = |text: &str, schema: &str| {
        let mut out = Vec::new();
        report(text, schema).write_json(&mut out).unwrap();
        String::from_utf8(out).unwrap()
    };
    assert_eq!(
        json("id,amount\n1,10\nx,20\n", r#"{"id":{"type":"integer"}}"#),
        concat!(
            r#"{"rows_total":2,"rows_valid":1,"rows_invalid":1,"errors_total":1,"truncated":false,"counts":{"bad_type":1},"#,
            r#""errors":[{"row":2,"column":0,"column_name":"id","rule":"bad_type","value":"x"}]}"#
        )
    );
    assert!(json("a,b\n1\n", "{}").contains(r#""column":null"#));

    let mut v = open("a\n1\nx\n", Csv, r#"{"a":{"type":"integer"}}"#);
    let batch = read_validated_rows(&mut v, BatchOptions::default()).unwrap().unwrap();
    assert_eq!(
        String::from_utf8(batch).unwrap(),
        concat!(
            r#"[{"number":1,"values":["1"]},"#,
            r#"{"number":2,"values":["x"],"errors":[{"row":2,"column":0,"column_name":"a","rule":"bad_type","value":"x"}]}]"#
        )
    );
}

#[test]
fn routing_to_files() {
    let schema = br#"{"a":{"type":"integer"}}"#;
    let source = TempFile::new(".csv", "a,b\n1,\"x,y\"\nz,2\n3,4\n");
    let (good, bad) = (TempFile::unwritten(".good.csv"), TempFile::unwritten(".bad.jsonl"));
    let run = |source: &TempFile| validate_to_files(&source.0, schema, &good.0, &bad.0);
    let stats = run(&source).unwrap();
    assert_eq!((stats.rows_total, stats.rows_valid, stats.rows_invalid, stats.errors_total), (3, 2, 1, 1));
    assert_eq!(std::fs::read_to_string(&good).unwrap(), "a,b\r\n1,\"x,y\"\r\n3,4\r\n");
    assert!(std::fs::read_to_string(&bad).unwrap().starts_with(r#"{"values":["z","2"],"errors":["#));

    // Existing files are never overwritten.
    assert!(run(&source).is_err());
    assert_eq!(std::fs::read_to_string(&good).unwrap(), "a,b\r\n1,\"x,y\"\r\n3,4\r\n");

    // A failed run leaves nothing behind.
    std::fs::remove_file(&good).unwrap();
    std::fs::remove_file(&bad).unwrap();
    assert_eq!(run(&TempFile::new(".csv", "a,b\n1,2\n3,\"4\n")).err(), Some(Error::UnterminatedQuote));
    assert!(!good.0.exists() && !bad.0.exists());
}

#[test]
fn every_number_of_threads_gives_the_same_result() {
    const SCHEMA: &[u8] = br#"{"n":{"type":"integer","max":90},"s":{"required":true,"max_len":3}}"#;
    let n = |i: usize| if i % 1000 == 999 { "x".to_string() } else { (i * 7 % 93).to_string() };
    let s = |i: usize| ["ab", "", "abc", "\u{e9}\u{e9}\u{e9}", "abcd"][i * i % 5];
    let rows = 60_000;
    let csv: String = (0..rows).map(|i| format!("{},{}{}\n", n(i), s(i), if i % 777 == 0 { ",more" } else { "" })).collect();
    let json: Vec<String> = (0..rows).map(|i| format!("{{\"n\":\"{}\",\"s\":\"{}\"}}", n(i), s(i))).collect();
    let good: String = "1,ab\n".repeat(rows);
    for (suffix, text) in [
        (".csv", format!("n,s\n{csv}")),
        (".ndjson", json.join("\n")),
        (".json", format!("[{}]", json.join(","))),
        (".csv", format!("n,s\n{good}")),
        (".csv", format!("n,s\n{good}x,ab\n{good}")),
        // The first of two problems decides.
        (".csv", format!("n,s\n{good}1,\"x\n{good}x,ab\n")),
        (".csv", format!("n,s\n{good}x,ab\n1,\"x\n{good}")),
        (".json", format!("[{},{{\"n\":", json.join(","))),
    ] {
        let file = TempFile::new(suffix, &text);
        let outcome = |threads: usize, full: bool| {
            let mut out = Vec::new();
            Validator::open(&file, SCHEMA).unwrap().with_threads(threads).write_outcome(&mut out, full).map(|()| out)
        };
        let report = |threads: usize, max_errors: usize| {
            let mut v = Validator::open(&file, SCHEMA).unwrap().with_threads(threads);
            let mut out = Vec::new();
            v.report(max_errors)?.write_json(&mut out)?;
            assert!(!v.advance().unwrap() && v.report(1).is_err());
            Ok::<_, Error>(out)
        };
        // Row by row, without any of the shared code.
        let mut v = Validator::open(&file, SCHEMA).unwrap();
        let mut errors = 0;
        let end = loop {
            match v.advance() {
                Ok(true) => errors += v.errors().len(),
                end => break end,
            }
        };
        let r = Validator::open(&file, SCHEMA).unwrap().with_threads(4).report(usize::MAX);
        match end {
            Ok(_) => assert_eq!((r.as_ref().unwrap().rows_invalid, r.as_ref().unwrap().errors.len()), (v.rows_invalid(), errors)),
            Err(e) => assert_eq!(r.err(), Some(e)),
        }
        for threads in [2, 3, 8] {
            assert!(outcome(threads, true) == outcome(1, true));
            assert_eq!(outcome(threads, false), outcome(1, false));
            for max_errors in [1, 100, usize::MAX] {
                assert!(report(threads, max_errors) == report(1, max_errors), "{suffix} {threads} {max_errors}");
            }
        }
    }
}

#[test]
fn rules_for_columns_that_the_first_record_lacks() {
    let rows = 60_000;
    let line = "{\"id\":1}\n".repeat(rows);
    let text = format!("{line}{{\"id\":2,\"user\":{{\"mail\":\"a@b\"}}}}\n{{\"id\":3,\"user\":{{\"mail\":\"far too long\"}}}}\n{line}");
    for suffix in [".ndjson", ".json"] {
        let text = if suffix == ".json" { format!("[{}]", text.trim_end().replace('\n', ",")) } else { text.clone() };
        let file = TempFile::new(suffix, &text);
        let open = |schema: &str, threads| Validator::open(&file, schema.as_bytes()).unwrap().with_threads(threads);
        for threads in [1, 2, 3, 8] {
            let r = open(r#"{"user.mail":{"max_len":5}}"#, threads).report(10).unwrap();
            assert_eq!((r.rows_total(), r.rows_invalid, r.errors.len()), (2 * rows as u64 + 2, 1, 1));
            assert_eq!((r.errors[0].row, &r.errors[0].value[..]), (rows as u64 + 2, &b"far too long"[..]));
            assert_eq!(r.errors[0].error.column_name(&r.header), b"user.mail");
            let r = open(r#"{"user.mail":{"required":true}}"#, threads).report(10).unwrap();
            assert_eq!((r.rows_valid, r.rows_invalid), (2, 2 * rows as u64));
            // No record has it, so the rule never ran. An invalid row that ends
            // the search comes first.
            let typo = r#"{"user.mial":{"max_len":5}}"#;
            assert_eq!(open(typo, threads).report(10).err(), Some(Error::UnknownColumn));
            for full in [false, true] {
                assert_eq!(open(typo, threads).write_outcome(&mut Vec::new(), full), Err(Error::UnknownColumn));
            }
            let mut out = Vec::new();
            open(r#"{"user.mial":{"required":true}}"#, threads).write_outcome(&mut out, false).unwrap();
            assert_eq!(out, b"false");
        }
    }
}

#[test]
fn rows_have_the_columns_that_only_the_rules_name() {
    let text = "{\"id\":1}\n{\"id\":2,\"x\":\"y,z\",\"w\":0}\n{\"x\":\"long\"}\n";
    let schema = r#"{"x":{"max_len":3},"id":{"required":true}}"#;
    let mut v = open(text, Ndjson, schema);
    assert_eq!((v.header().to_vec(), v.extra_columns().to_vec()), (vec![b"id".to_vec(), b"x".to_vec()], vec![b"x".to_vec()]));
    let mut rows = Vec::new();
    while v.advance().unwrap() {
        rows.push((strings(v.row()), v.errors().len()));
    }
    assert_eq!(rows, [(vec!["1".into(), "".into()], 0), (vec!["2".into(), "y,z".into()], 0), (vec!["".into(), "long".into()], 2)]);

    let file = TempFile::new(".ndjson", text);
    let (good, bad) = (file.0.with_extension("good"), file.0.with_extension("bad"));
    validate_to_files(&file.0, schema.as_bytes(), &good, &bad).unwrap();
    assert_eq!(std::fs::read_to_string(&good).unwrap(), "id,x\r\n1,\r\n2,\"y,z\"\r\n");
    std::fs::remove_file(&good).unwrap();
    std::fs::remove_file(&bad).unwrap();
    assert_eq!(validate_to_files(&file.0, br#"{"nope":{}}"#, &good, &bad).err(), Some(Error::UnknownColumn));
    assert!(!good.exists() && !bad.exists());
}
