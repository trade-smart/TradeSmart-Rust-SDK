//! Conformance completeness: every vector file of `specifications/conformance/` has a module (there is no list of
//! files left out: a vector file without a module fails), every case of every file was run or is in
//! [`SKIPS`](super::skips::SKIPS) with a reason, a listed name that no longer exists fails, and a skip outside the
//! list fails.

use std::collections::{BTreeSet, HashMap, HashSet};
use std::path::PathBuf;

use super::skips::{self, REASON_PREFIX, SKIPS};
use crate::core::json::parse_json;
use crate::raw::RawValue;
use crate::testsupport::spec_path;

/// How many cases are skipped in all (the length of [`SKIPS`]), pinned so an addition is a visible decision.
const PINNED_SKIP_COUNT: usize = 22;

fn conformance_dir() -> PathBuf {
    spec_path("conformance")
}

/// The vector files (`*.json`) of the conformance folder, sorted.
fn vector_files() -> BTreeSet<String> {
    let mut out = BTreeSet::new();
    for entry in std::fs::read_dir(conformance_dir()).unwrap() {
        let name = entry.unwrap().file_name().to_string_lossy().into_owned();
        if name.ends_with(".json") {
            out.insert(name);
        }
    }
    out
}

/// The case names of a vector file: the `name` of every object in every top-level array (`cases`, and
/// `recenter_cases` in `chain_window.json`).
fn case_names(file: &str) -> Vec<String> {
    let path = conformance_dir().join(file);
    let bytes = std::fs::read(&path).unwrap();
    let root = parse_json(&bytes).unwrap();
    let RawValue::Object(root) = root else {
        panic!("{file}: not a JSON object");
    };
    let mut names = Vec::new();
    for key in root.keys() {
        let Some(RawValue::Array(items)) = root.get(key) else {
            continue;
        };
        for item in items {
            if let RawValue::Object(o) = item {
                if let Some(RawValue::String(n)) = o.get("name") {
                    names.push(n.clone());
                }
            }
        }
    }
    assert!(!names.is_empty(), "{file} has no named cases");
    names
}

/// The files whose tests must have finished before the whole-run check: every vector file with a module, and the
/// completeness tests themselves.
pub(super) fn files_to_finish() -> Vec<String> {
    let mut out: Vec<String> = vector_files().into_iter().collect();
    out.push("completeness".to_owned());
    out
}

/// The cases of the files with a module that nobody reached.
pub(super) fn unreached(reached: &HashMap<String, HashSet<String>>) -> Vec<String> {
    let mut problems = Vec::new();
    for file in vector_files() {
        let seen = reached.get(&file);
        for name in case_names(&file) {
            if !seen.is_some_and(|s| s.contains(&name)) {
                problems.push(format!("{file}: {name}"));
            }
        }
    }
    problems
}

fn module_source_dir() -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .join("src")
        .join("conformance")
}

#[test]
fn every_vector_file_has_a_module() {
    let mod_rs = std::fs::read_to_string(module_source_dir().join("mod.rs")).unwrap();
    let files = vector_files();
    for file in &files {
        let stem = file.trim_end_matches(".json");
        let has_file = module_source_dir().join(format!("{stem}.rs")).is_file();
        let declared = mod_rs.contains(&format!("\nmod {stem};"));
        assert!(has_file, "{file} has no src/conformance/{stem}.rs");
        assert!(declared, "{stem} is not declared in conformance/mod.rs");
    }
    // A module with no vector file is a stray.
    for entry in std::fs::read_dir(module_source_dir()).unwrap() {
        let name = entry.unwrap().file_name().to_string_lossy().into_owned();
        let Some(stem) = name.strip_suffix(".rs") else {
            continue;
        };
        if matches!(stem, "mod" | "completeness" | "skips") {
            continue;
        }
        assert!(
            files.contains(&format!("{stem}.json")),
            "conformance/{name} has no vector file"
        );
    }
}

#[test]
fn every_skip_exists() {
    assert_eq!(
        SKIPS.len(),
        PINNED_SKIP_COUNT,
        "the skip list changed: a decision to record"
    );
    let mut seen = HashSet::new();
    for s in SKIPS {
        assert!(
            seen.insert((s.file, s.name)),
            "{} {} is listed twice",
            s.file,
            s.name
        );
        assert!(
            s.reason.starts_with(REASON_PREFIX),
            "{} {}: a skip reason starts with {REASON_PREFIX:?}",
            s.file,
            s.name
        );
        assert!(
            case_names(s.file).iter().any(|n| n == s.name),
            "{} is no longer in {}",
            s.name,
            s.file
        );
    }
}

#[test]
fn no_module_keeps_its_own_skip_list() {
    for entry in std::fs::read_dir(module_source_dir()).unwrap() {
        let path = entry.unwrap().path();
        let name = path.file_name().unwrap().to_string_lossy().into_owned();
        if !name.ends_with(".rs") || matches!(name.as_str(), "completeness.rs" | "skips.rs") {
            continue;
        }
        let text = std::fs::read_to_string(&path).unwrap();
        assert!(
            !text.contains("SKIPPED"),
            "conformance/{name} keeps a skip list of its own: route skips through skips::reach"
        );
    }
}

#[test]
fn skipped_counts_match_the_modules() {
    // The files with skips are exactly the ones that run `reach`, the rest run `ran`: every module's source says which.
    for entry in std::fs::read_dir(module_source_dir()).unwrap() {
        let path = entry.unwrap().path();
        let name = path.file_name().unwrap().to_string_lossy().into_owned();
        let Some(stem) = name.strip_suffix(".rs") else {
            continue;
        };
        if matches!(stem, "mod" | "completeness" | "skips") {
            continue;
        }
        let text = std::fs::read_to_string(&path).unwrap();
        let file = format!("{stem}.json");
        if skips::count(&file) == 0 {
            assert!(
                text.contains("skips::ran(") && !text.contains("skips::reach("),
                "conformance/{name} has no listed skip: it reaches its cases with skips::ran"
            );
        } else {
            assert!(
                text.contains("skips::reach("),
                "conformance/{name} has listed skips: it reaches its cases with skips::reach"
            );
        }
    }
}

/// Every module's source calls `skips::finish("<stem>.json")` exactly as many times as the file has parts
/// (`skips::parts`): a missing call would silently switch the whole-run reach check off.
#[test]
fn every_module_finishes_its_file_as_often_as_it_has_parts() {
    for entry in std::fs::read_dir(module_source_dir()).unwrap() {
        let path = entry.unwrap().path();
        let name = path.file_name().unwrap().to_string_lossy().into_owned();
        let Some(stem) = name.strip_suffix(".rs") else {
            continue;
        };
        if matches!(stem, "mod" | "completeness" | "skips") {
            continue;
        }
        let text = std::fs::read_to_string(&path).unwrap();
        let file = format!("{stem}.json");
        let call = format!("skips::finish(\"{file}\")");
        assert_eq!(
            text.matches(&call).count(),
            skips::parts(&file),
            "conformance/{name} must call {call} once per part"
        );
        // And no call for another file.
        assert_eq!(
            text.matches("skips::finish(").count(),
            skips::parts(&file),
            "conformance/{name} finishes a file other than {file}"
        );
    }
}

/// Finishes the completeness tests; the last conformance test to finish checks every case was reached.
///
/// The whole-run check needs every conformance test in one process (`cargo test` runs them as threads). A runner that
/// starts one process per test (nextest) never sees every `finish`, so the reach check does not fire there; the
/// static checks above (a module per file, `finish` called per part, no private skip list) still run.
#[test]
fn whole_run_reached_every_case() {
    skips::finish("completeness");
}

/// The fields of `models.json`'s record `name`: name, contract type, nullable, in order.
fn record_fields(name: &str) -> Vec<(String, String, bool)> {
    use crate::testsupport::{object, string};
    let root = parse_json(&std::fs::read(spec_path("models.json")).unwrap()).unwrap();
    let RawValue::Array(records) = object(&root).get("records").unwrap() else {
        panic!("records is not a list");
    };
    let record = records
        .iter()
        .map(object)
        .find(|r| string(r.get("name").unwrap()) == name)
        .unwrap_or_else(|| panic!("no {name} record"));
    let RawValue::Array(fields) = record.get("fields").unwrap() else {
        panic!("fields is not a list");
    };
    fields
        .iter()
        .map(object)
        .map(|f| {
            (
                string(f.get("name").unwrap()).to_owned(),
                string(f.get("type").unwrap()).to_owned(),
                matches!(f.get("nullable"), Some(RawValue::Bool(true))),
            )
        })
        .collect()
}

fn want(rows: &[(&str, &str, bool)]) -> Vec<(String, String, bool)> {
    rows.iter()
        .map(|(n, t, null)| ((*n).to_owned(), (*t).to_owned(), *null))
        .collect()
}

/// `ChainRow` and `OptionChainSnapshot` (hand-written, not generated) have exactly the fields of their `models.json`
/// records, in order, with the Rust type each contract type stands for (`Decimal`, `str` a `String`, `datetime` a
/// `DateTime<FixedOffset>`, nullable an `Option`). `OcoSide` and `SlicedOrderResult` have
/// theirs beside their code.
#[test]
fn live_chain_records_match_models_json() {
    use crate::{ChainRow, OptionChainSnapshot};
    use chrono::{DateTime, FixedOffset};
    use rust_decimal::Decimal;

    assert_eq!(
        record_fields("ChainRow"),
        want(&[
            ("strike", "Decimal", false),
            ("option_type", "str", false),
            ("tradingsymbol", "str", false),
            ("token", "str", false),
            ("last_price", "Decimal", true),
            ("open_interest", "Decimal", true),
            ("volume", "Decimal", true),
            ("close", "Decimal", true),
            ("bid", "Decimal", true),
            ("ask", "Decimal", true),
            ("previous_open_interest", "Decimal", true),
            ("updated_at", "datetime", true),
        ])
    );
    assert_eq!(
        record_fields("OptionChainSnapshot"),
        want(&[
            ("exchange", "str", false),
            ("tradingsymbol", "str", false),
            ("fetched_at", "datetime", false),
            ("rows", "list[ChainRow]", false),
            ("missing", "list[str]", false),
        ])
    );
    // Compile-time: every field exists with this type and there is no other (the pattern has no `..`). The order of the
    // fields is pinned by the `record_fields` comparison above, not by these named patterns.
    type Row = (
        Decimal,
        String,
        String,
        String,
        Option<Decimal>,
        Option<Decimal>,
        Option<Decimal>,
        Option<Decimal>,
        Option<Decimal>,
        Option<Decimal>,
        Option<Decimal>,
        Option<DateTime<FixedOffset>>,
    );
    let _ = |r: ChainRow| -> Row {
        let ChainRow {
            strike,
            option_type,
            tradingsymbol,
            token,
            last_price,
            open_interest,
            volume,
            close,
            bid,
            ask,
            previous_open_interest,
            updated_at,
        } = r;
        (
            strike,
            option_type,
            tradingsymbol,
            token,
            last_price,
            open_interest,
            volume,
            close,
            bid,
            ask,
            previous_open_interest,
            updated_at,
        )
    };
    type Snapshot = (
        String,
        String,
        DateTime<FixedOffset>,
        Vec<ChainRow>,
        Vec<String>,
    );
    let _ = |s: OptionChainSnapshot| -> Snapshot {
        let OptionChainSnapshot {
            exchange,
            tradingsymbol,
            fetched_at,
            rows,
            missing,
        } = s;
        (exchange, tradingsymbol, fetched_at, rows, missing)
    };
}
