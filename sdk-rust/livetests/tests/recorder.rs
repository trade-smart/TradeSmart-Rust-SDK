//! The recorder: shapes, counts and latencies of what the live run observed, appended to
//! `sdk-rust/.live-results/rust-live.jsonl` (gitignored, local only, never public). Values read from the account are
//! never written: a shape has types and list lengths only, and every account-id key (`client_id`, `user_id`,
//! `account_id`, `uid`, `actid`, in any letter case, with or without underscores) is reduced to `<name>_matches`,
//! whether it equals one of the run's own ids.

use std::fs::{self, OpenOptions};
use std::io::Write;
use std::path::{Path, PathBuf};

use serde_json::{Map, Value, json};
use tradesmart::{RawObject, RawValue};

/// The results file in the results folder.
pub const RESULTS_FILE_NAME: &str = "rust-live.jsonl";

/// Nesting deeper than this is written as `<too deep>`.
const MAX_SHAPE_DEPTH: usize = 12;

/// The account-id keys, lower case without underscores.
const ID_KEYS: [&str; 5] = ["clientid", "userid", "accountid", "uid", "actid"];

/// Whether `name` is an account-id key.
pub fn is_id_key(name: &str) -> bool {
    let plain = name.replace('_', "").to_lowercase();
    ID_KEYS.contains(&plain.as_str())
}

/// Whether the wire value is one of the run's own ids (never returns the value).
fn matches_own(value: &RawValue, own: &[String]) -> bool {
    match value {
        RawValue::String(text) => {
            let text = text.trim();
            !text.is_empty() && own.iter().any(|id| id.eq_ignore_ascii_case(text))
        }
        _ => false,
    }
}

/// The shape of a wire value: `"string"`, `"number"`, `"boolean"`, `"null"`, a list as `["length n", shape of the
/// first]` or `["empty"]`, an object as its keys' shapes.
pub fn shape_of_value(value: &RawValue, own: &[String], depth: usize) -> Value {
    if depth > MAX_SHAPE_DEPTH {
        return json!("<too deep>");
    }
    match value {
        RawValue::String(_) => json!("string"),
        RawValue::Number(_) => json!("number"),
        RawValue::Bool(_) => json!("boolean"),
        RawValue::Null => json!("null"),
        RawValue::Array(items) => match items.first() {
            None => json!(["empty"]),
            Some(first) => json!([
                format!("length {}", items.len()),
                shape_of_value(first, own, depth + 1)
            ]),
        },
        RawValue::Object(object) => shape_of_object_at(object, own, depth + 1),
        // The value type is open to later wire kinds: an unknown one is named, never written.
        _ => json!("other"),
    }
}

fn shape_of_object_at(object: &RawObject, own: &[String], depth: usize) -> Value {
    if depth > MAX_SHAPE_DEPTH {
        return json!("<too deep>");
    }
    let mut out = Map::new();
    for key in object.keys() {
        let Some(value) = object.get(key) else {
            continue;
        };
        if is_id_key(key) {
            out.insert(format!("{key}_matches"), json!(matches_own(value, own)));
        } else {
            out.insert(key.to_owned(), shape_of_value(value, own, depth));
        }
    }
    Value::Object(out)
}

/// The shape of a model's wire object (`model.raw()`).
pub fn shape_of_object(object: &RawObject, own: &[String]) -> Value {
    shape_of_object_at(object, own, 0)
}

/// The shape of a list of models' wire objects: its length and the shape of the first.
pub fn shape_of_list<'a>(
    objects: impl ExactSizeIterator<Item = &'a RawObject>,
    own: &[String],
) -> Value {
    let length = objects.len();
    match objects.into_iter().next() {
        None => json!(["empty"]),
        Some(first) => json!([format!("length {length}"), shape_of_object(first, own)]),
    }
}

/// One record: the time (milliseconds since the epoch), the test, then `data` with every account-id key reduced to
/// `<name>_matches`. Pass shapes, counts and latencies, never values read from the account.
pub fn record_line(at_ms: u64, test: &str, data: &Map<String, Value>, own: &[String]) -> Value {
    let mut line = Map::new();
    line.insert("at_ms".into(), json!(at_ms));
    line.insert("test".into(), json!(test));
    for (key, value) in data {
        if key == "at_ms" || key == "test" {
            continue;
        }
        if is_id_key(key) {
            let own_id = value
                .as_str()
                .is_some_and(|text| own.iter().any(|id| id.eq_ignore_ascii_case(text.trim())));
            line.insert(format!("{key}_matches"), json!(own_id));
        } else {
            line.insert(key.clone(), value.clone());
        }
    }
    Value::Object(line)
}

/// Appends `line` as one JSON line to `<folder>/rust-live.jsonl`, creating the folder.
pub fn append_record(folder: &Path, line: &Value) -> std::io::Result<()> {
    fs::create_dir_all(folder)?;
    let mut file = OpenOptions::new()
        .create(true)
        .append(true)
        .open(folder.join(RESULTS_FILE_NAME))?;
    let mut text = line.to_string();
    text.push('\n');
    file.write_all(text.as_bytes())
}

/// `sdk-rust/.live-results`: next to the workspace manifest (this package sits one folder below it).
pub fn results_folder() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).parent().map_or_else(
        || PathBuf::from(".live-results"),
        |root| root.join(".live-results"),
    )
}
