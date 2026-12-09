//! `time_conversion.json`: request times (`to_epoch`) through [`TimeInput`], response times through the field
//! converters (`parse_ist`, `parse_epoch`). A `{"datetime": ...}` value with an offset is a [`DateTime`], one without
//! an offset (the naive case) a [`NaiveDateTime`]; `{"date": ...}` is a [`NaiveDate`]; `{"epoch": n}` is
//! [`TimeInput::epoch`].

use super::skips;
use chrono::{DateTime, NaiveDate, NaiveDateTime};

use crate::core::fields::{field_epoch_time, field_ist_datetime};
use crate::raw::{RawObject, RawValue};
use crate::testsupport::{load_vectors, object, string};
use crate::time_input::TimeInput;

#[test]
fn every_case() {
    let vectors = load_vectors("time_conversion.json");
    assert!(!vectors.cases.is_empty());
    for case in &vectors.cases {
        skips::ran("time_conversion.json", &case.name);
        let input = object(&case.input);
        let expected = object(&case.expected);
        let value = input
            .get("value")
            .unwrap_or_else(|| panic!("{}: no value", case.name));
        match string(input.get("function").unwrap()) {
            "to_epoch" => to_epoch(&case.name, object(value), expected),
            "parse_ist" => {
                let mut shapes = Vec::new();
                let got = field_ist_datetime(value, &mut |s: &str| shapes.push(s.to_owned()))
                    .unwrap_or_else(|e| panic!("{}: {e}", case.name));
                check_datetime(&case.name, got.map(|t| t.to_rfc3339()), expected, "+05:30");
            }
            "parse_epoch" => {
                let got = field_epoch_time(value);
                if let Some(error) = expected.get("error") {
                    assert_eq!(string(error), "ValueError", "{}", case.name);
                    assert!(got.is_err(), "{}: got {got:?}, want an error", case.name);
                    continue;
                }
                let got = got.unwrap_or_else(|e| panic!("{}: {e}", case.name));
                check_datetime(&case.name, got.map(|t| t.to_rfc3339()), expected, "+00:00");
            }
            other => panic!("{}: unknown function {other}", case.name),
        }
    }
    skips::finish("time_conversion.json");
}

fn to_epoch(name: &str, value: &RawObject, expected: &RawObject) {
    assert_eq!(
        value.len(),
        1,
        "{name}: value has keys {:?}",
        value.keys().collect::<Vec<_>>()
    );
    let key = value.keys().next().unwrap();
    let raw = value.get(key).unwrap();
    let input = match key {
        "datetime" => {
            let text = string(raw);
            match DateTime::parse_from_rfc3339(text) {
                Ok(t) => TimeInput::from(t),
                Err(_) => TimeInput::from(
                    NaiveDateTime::parse_from_str(text, "%Y-%m-%dT%H:%M:%S")
                        .unwrap_or_else(|e| panic!("{name}: {text}: {e}")),
                ),
            }
        }
        "date" => TimeInput::from(
            NaiveDate::parse_from_str(string(raw), "%Y-%m-%d")
                .unwrap_or_else(|e| panic!("{name}: {e}")),
        ),
        "epoch" => match raw {
            RawValue::Number(n) => TimeInput::epoch(n.as_str().parse().unwrap()),
            other => panic!("{name}: epoch {other:?}"),
        },
        other => panic!("{name}: unknown value key {other}"),
    };
    let got = input.epoch_seconds();
    if let Some(error) = expected.get("error") {
        assert_eq!(string(error), "RequestValidationError", "{name}");
        let err = got.unwrap_err();
        assert_eq!(err.field, "time", "{name}");
        return;
    }
    let want = string(expected.get("epoch").unwrap());
    assert_eq!(got.map(|s| s.to_string()), Ok(want.to_owned()), "{name}");
}

/// Compares `got` (RFC 3339 text) with `expected.datetime` (ISO text with an offset, or null) and checks the offset.
fn check_datetime(name: &str, got: Option<String>, expected: &RawObject, offset: &str) {
    match expected.get("datetime") {
        Some(RawValue::Null) => assert_eq!(got, None, "{name}"),
        Some(RawValue::String(want)) => {
            assert_eq!(got.as_deref(), Some(want.as_str()), "{name}");
            assert!(want.ends_with(offset), "{name}: {want} is not at {offset}");
        }
        other => panic!("{name}: expected.datetime {other:?}"),
    }
}
