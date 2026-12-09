//! `script_master_parse.json`: every case through the script-master parser (contract §8.3), plus the parser's own
//! rules beyond the vectors (the CSV rules of Python's `csv` module, not strict; its field limit; the error order).

use super::skips;
use std::collections::BTreeMap;
use std::io::{self, Read};

use crate::error::Error;
use crate::instruments::parse::{FIELD_LIMIT, InstrumentRow, parse_script_master};
use crate::models::Exchange;
use crate::raw::RawValue;
use crate::testsupport::{load_vectors, object, string};

/// The bytes of a hex text.
fn from_hex(text: &str) -> Vec<u8> {
    (0..text.len())
        .step_by(2)
        .map(|i| u8::from_str_radix(&text[i..i + 2], 16).unwrap())
        .collect()
}

/// A row as a sorted map (the vectors list keys alphabetically).
fn sorted(row: &InstrumentRow) -> BTreeMap<String, String> {
    row.iter()
        .map(|(k, v)| (k.to_owned(), v.to_owned()))
        .collect()
}

fn parse(text: &str) -> Result<Vec<InstrumentRow>, Error> {
    parse_script_master(text.as_bytes(), &Exchange::Nse)
}

/// Rows as (key, value) lists in their own order.
fn pairs(rows: &[InstrumentRow]) -> Vec<Vec<(String, String)>> {
    rows.iter()
        .map(|r| {
            r.iter()
                .map(|(k, v)| (k.to_owned(), v.to_owned()))
                .collect()
        })
        .collect()
}

fn row(items: &[(&str, &str)]) -> Vec<(String, String)> {
    items
        .iter()
        .map(|(k, v)| ((*k).to_owned(), (*v).to_owned()))
        .collect()
}

#[test]
fn every_case() {
    let file = load_vectors("script_master_parse.json");
    assert_eq!(file.cases.len(), 25, "the vector file's case count");
    let mut ran = 0;
    for case in &file.cases {
        skips::ran("script_master_parse.json", &case.name);
        let input = object(&case.input);
        let data = match input.get("text") {
            Some(text) => string(text).as_bytes().to_vec(),
            None => from_hex(string(input.get("bytes_hex").unwrap())),
        };
        let result = parse_script_master(data.as_slice(), &Exchange::Nse);
        let expected = object(&case.expected);
        if let Some(want) = expected.get("error") {
            let err = result
                .err()
                .unwrap_or_else(|| panic!("{}: no error", case.name));
            assert_eq!(err.contract_name(), string(want), "{}", case.name);
            let text = err.to_string();
            assert!(
                text.contains("NSE_symbols.txt")
                    && text.contains("delete it and download the instruments again"),
                "{}: {text}",
                case.name
            );
            let Error::ResponseParse(parse) = &err else {
                panic!("{}: {err:?}", case.name)
            };
            assert_eq!(parse.endpoint, "script_master", "{}", case.name);
            assert_eq!(parse.http_status, Some(200), "{}", case.name);
            assert_eq!(parse.body, "", "{}", case.name);
        } else {
            let rows = result.unwrap_or_else(|e| panic!("{}: {e}", case.name));
            let Some(RawValue::Array(want)) = expected.get("rows") else {
                panic!("{}: no rows", case.name)
            };
            assert_eq!(rows.len(), want.len(), "{}", case.name);
            for (got, want) in rows.iter().zip(want) {
                let want: BTreeMap<String, String> = object(want)
                    .iter()
                    .map(|(k, v)| (k.to_owned(), string(v).to_owned()))
                    .collect();
                assert_eq!(sorted(got), want, "{}", case.name);
                assert_eq!(got.len(), want.len(), "{}", case.name);
            }
        }
        ran += 1;
    }
    assert_eq!(ran, 25);
    skips::finish("script_master_parse.json");
}

/// Keys come in header order (the first column of a duplicate name), the value of its last column.
#[test]
fn keys_keep_the_header_order() {
    let rows = parse("B,A,B,C\n1,2,3,4\n5,6\n").unwrap();
    assert_eq!(
        pairs(&rows),
        vec![
            row(&[("B", "3"), ("A", "2"), ("C", "4")]),
            row(&[("B", "5"), ("A", "6")]),
        ]
    );
    let first = &rows[0];
    assert_eq!(first.get("C"), Some("4"));
    assert_eq!(first.get("D"), None);
    assert_eq!(first.keys().collect::<Vec<_>>(), vec!["B", "A", "C"]);
    assert!(!first.is_empty());
    assert_eq!(
        rows[1].get("C"),
        None,
        "a short row has no key for the missing columns"
    );
    assert_eq!(first.clone(), *first);
    assert_ne!(rows[0], rows[1]);
    assert_eq!(format!("{first:?}"), r#"{"B": "3", "A": "2", "C": "4"}"#);
}

/// The CSV rules of Python's `csv` module (not strict) beyond the vectors.
#[test]
fn csv_rules() {
    let replacement = "\u{FFFD}";
    let bom = "\u{FEFF}";
    type Case = (&'static str, String, Vec<Vec<(String, String)>>);
    let cases: Vec<Case> = vec![
        (
            "text after a closing quote is appended",
            "A,B\n\"x\"y,2\n".into(),
            vec![row(&[("A", "xy"), ("B", "2")])],
        ),
        (
            "a quote inside an unquoted field is literal",
            "A,B\nx\"y,2\n".into(),
            vec![row(&[("A", "x\"y"), ("B", "2")])],
        ),
        (
            "an unterminated quoted field ends with the text",
            "A,B\n1,\"open".into(),
            vec![row(&[("A", "1"), ("B", "open")])],
        ),
        (
            "a lone CR ends a record",
            "A,B\r1,2\r3,4".into(),
            vec![
                row(&[("A", "1"), ("B", "2")]),
                row(&[("A", "3"), ("B", "4")]),
            ],
        ),
        (
            "a CRLF inside a quoted field is kept",
            "A,B\n\"x\r\ny\",2\n".into(),
            vec![row(&[("A", "x\r\ny"), ("B", "2")])],
        ),
        (
            "a trailing delimiter at the end opens an empty field",
            "A,B,\n1,2,".into(),
            vec![row(&[("A", "1"), ("B", "2"), ("", "")])],
        ),
        (
            "no final line break",
            "A,B\n1,2".into(),
            vec![row(&[("A", "1"), ("B", "2")])],
        ),
        (
            "blank CRLF lines before the header",
            "\r\n \t\r\nA|B\r\n1|2\r\n".into(),
            vec![row(&[("A", "1"), ("B", "2")])],
        ),
        (
            "a vertical tab ends the sample line",
            "x,y\u{b}A|B|C\n1,2\n".into(),
            vec![row(&[("x", "1"), ("y\u{b}A|B|C", "2")])],
        ),
        (
            "a legitimate replacement character is text",
            format!("A\n{replacement}\n"),
            vec![row(&[("A", replacement)])],
        ),
        (
            "a byte-order mark only at the start is dropped",
            format!("{bom}A\n{bom}x\n"),
            vec![vec![("A".to_owned(), format!("{bom}x"))]],
        ),
        (
            "unicode whitespace is trimmed",
            "\u{a0}A\u{2003},B\n1,\u{3000}2\n".into(),
            vec![row(&[("A", "1"), ("B", "2")])],
        ),
        (
            "a quoted header and multi-byte text",
            "\"Na,me\",B\n\"\u{20b9}\u{900}\",x\u{1F600}\n".into(),
            vec![row(&[("Na,me", "\u{20b9}\u{900}"), ("B", "x\u{1F600}")])],
        ),
        (
            "an empty quoted field",
            "A,B\n\"\",2\n".into(),
            vec![row(&[("A", ""), ("B", "2")])],
        ),
    ];
    for (name, text, want) in cases {
        let rows = parse(&text).unwrap_or_else(|e| panic!("{name}: {e}"));
        assert_eq!(pairs(&rows), want, "{name}");
    }
}

/// The delimiter is chosen within the first 4096 characters: a header line longer than that counts only its first
/// 4096 characters.
#[test]
fn delimiter_sample_is_4096_characters() {
    let header = format!("{}|a|b{}", "x".repeat(4090), ",c".repeat(10));
    let rows = parse(&format!("{header}\n1|2|3\n")).unwrap();
    assert_eq!(rows.len(), 1);
    assert_eq!(rows[0].get("a"), Some("2"));
    // Characters, not bytes: a multi-byte character counts once.
    let header = format!("{}|a|b{}", "\u{20b9}".repeat(4090), ",c".repeat(10));
    let rows = parse(&format!("{header}\n1|2|3\n")).unwrap();
    assert_eq!(rows[0].get("a"), Some("2"));
}

fn parse_error(text: &[u8]) -> String {
    match parse_script_master(text, &Exchange::Nse) {
        Err(e @ Error::ResponseParse(_)) => e.to_string(),
        other => panic!("{other:?}"),
    }
}

/// A field longer than Python's csv field limit is not a valid script master; invalid UTF-8 anywhere is reported as
/// such even when a CSV error comes first; otherwise the first CSV error in the file is the one reported (a NUL is
/// found when the parser reaches its line, as Python's line check does).
#[test]
fn limits_and_error_order() {
    assert_eq!(FIELD_LIMIT, 131_072);
    let long = format!("A\n{}\n", "x".repeat(FIELD_LIMIT + 1));
    assert!(
        parse_error(long.as_bytes()).contains(
            "script master file NSE_symbols.txt is not a valid script master (field larger than field limit \
             (131072)); delete it and download the instruments again"
        ),
        "{}",
        parse_error(long.as_bytes())
    );
    let exact = format!("A\n{}\n", "x".repeat(FIELD_LIMIT));
    assert_eq!(
        parse(&exact).unwrap()[0].get("A").unwrap().len(),
        FIELD_LIMIT
    );
    // Characters, not bytes.
    let wide = format!("A\n{}\n", "\u{20b9}".repeat(FIELD_LIMIT));
    assert_eq!(
        parse(&wide).unwrap()[0].get("A").unwrap().chars().count(),
        FIELD_LIMIT
    );
    let quoted = format!("A\n\"{}\"\n", "x".repeat(FIELD_LIMIT + 1));
    assert!(parse_error(quoted.as_bytes()).contains("(field larger than field limit (131072))"));

    let nul_then_bad = b"A\nx\x00y\nz\xff\n";
    assert!(
        parse_error(nul_then_bad).contains(
            "script master file NSE_symbols.txt is not valid UTF-8 text; delete it and download the instruments \
             again"
        ),
        "{}",
        parse_error(nul_then_bad)
    );
    let long_then_nul = format!("A\n{}\n\0\n", "x".repeat(FIELD_LIMIT + 1));
    assert!(
        parse_error(long_then_nul.as_bytes()).contains("(field larger than field limit (131072))")
    );
    let nul_then_long = format!("A\n\0\n{}\n", "x".repeat(FIELD_LIMIT + 1));
    assert!(parse_error(nul_then_long.as_bytes()).contains("(line contains NUL)"));
    // A NUL on the same line as an over-long field: the line is checked before it is parsed.
    let same_line = format!("A,B\n{},\0\n", "x".repeat(FIELD_LIMIT + 1));
    assert!(parse_error(same_line.as_bytes()).contains("(line contains NUL)"));
    // A NUL in the header line.
    assert!(parse_error(b"A\0,B\n1,2\n").contains("(line contains NUL)"));
    // A NUL after a CRLF line ending.
    assert!(parse_error(b"A,B\r\n1,2\r\n3,\x004\r\n").contains("(line contains NUL)"));
}

/// A read failure that is not a decoding error is not a parse error: it names the file and the failure.
#[test]
fn read_failure_is_not_a_parse_error() {
    struct Failing(Vec<u8>);
    impl Read for Failing {
        fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
            if self.0.is_empty() {
                return Err(io::Error::other("disk failed"));
            }
            let n = self.0.len().min(buf.len());
            buf[..n].copy_from_slice(&self.0[..n]);
            self.0.drain(..n);
            Ok(n)
        }
    }
    let err = parse_script_master(Failing(b"A,B\n1,2\n".to_vec()), &Exchange::Nse).unwrap_err();
    assert!(matches!(err, Error::TradeSmart(_)), "{err:?}");
    let text = err.to_string();
    assert!(
        text.contains("NSE_symbols.txt") && text.contains("disk failed"),
        "{text}"
    );
}
