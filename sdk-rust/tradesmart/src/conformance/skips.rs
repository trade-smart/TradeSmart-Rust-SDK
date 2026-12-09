//! The one list of conformance cases this SDK skips, each with its reason, and the record of every case a
//! conformance module reached.
//!
//! A case may be skipped only when its input cannot be written in Rust at all (`specifications/conformance/README.md`,
//! "Inexpressible cases"); the contract rule itself is unchanged. Every module routes its cases through [`reach`] (or
//! [`ran`]): a skip is only what [`SKIPS`] lists, a listed name that no longer exists in its file fails
//! (`completeness::every_skip_exists`), and a module that keeps a list of its own fails
//! (`completeness::no_module_keeps_its_own_skip_list`).
//!
//! The record is test-only process state (a `Mutex` behind a `OnceLock`, never in library code); the check that every
//! case was reached runs in the last conformance test of a whole run to finish (see [`finish`]).

use std::collections::{HashMap, HashSet};
use std::sync::{Mutex, OnceLock};

/// Every skipped case reason starts with this: only an inexpressible input may be skipped.
pub(super) const REASON_PREFIX: &str = "not expressible in Rust";

/// One skipped case.
pub(super) struct Skip {
    /// The vector file, e.g. `scrip_keys.json`.
    pub file: &'static str,
    /// The case name in that file.
    pub name: &'static str,
    /// Why Rust cannot write the input.
    pub reason: &'static str,
}

const fn skip(file: &'static str, name: &'static str, reason: &'static str) -> Skip {
    Skip { file, name, reason }
}

/// The skipped cases (22). A new entry needs its reason here and in the commit message.
pub(super) const SKIPS: &[Skip] = &[
    skip(
        "jdata_encoding.json",
        "nested_lone_surrogate_is_refused_on_the_top_level_key",
        "not expressible in Rust: strings are always valid UTF-8, so a lone surrogate cannot be built",
    ),
    skip(
        "jdata_encoding.json",
        "nested_lone_surrogate_in_a_list_is_refused_on_the_top_level_key",
        "not expressible in Rust: strings are always valid UTF-8, so a lone surrogate cannot be built",
    ),
    skip(
        "request_names.json",
        "null_value_is_a_type_error",
        "not expressible in Rust's type system: a request Value has no null, the compiler refuses it",
    ),
    skip(
        "scrip_keys.json",
        "pair_with_non_string_token",
        "not expressible in Rust's type system: a ScripKey token is a String, a number cannot be passed",
    ),
    skip(
        "read_payloads.json",
        "error_order_history_integer_id",
        "not expressible in Rust's type system: order_id is a &str, an integer cannot be passed",
    ),
    skip(
        "read_payloads.json",
        "error_quote_integer_token",
        "not expressible in Rust's type system: token is a &str, an integer cannot be passed",
    ),
    skip(
        "read_payloads.json",
        "error_historical_data_float_time",
        "not expressible in Rust's type system: a TimeInput is never built from a float",
    ),
    skip(
        "order_validation.json",
        "error_integer_algo_id",
        "not expressible in Rust's type system: algo_id is text, an integer cannot be passed",
    ),
    skip(
        "order_validation.json",
        "error_boolean_algo_id",
        "not expressible in Rust's type system: algo_id is text, a boolean cannot be passed",
    ),
    skip(
        "order_validation.json",
        "error_boolean_quantity",
        "not expressible in Rust's type system: a quantity is an i64, a boolean cannot be passed",
    ),
    skip(
        "order_validation.json",
        "gtt_error_place_integer_tag",
        "not expressible in Rust's type system: tag is text, an integer cannot be passed",
    ),
    skip(
        "order_validation.json",
        "gtt_error_place_boolean_trigger_value",
        "not expressible in Rust's type system: trigger_value is impl Into<Price>, never a boolean",
    ),
    skip(
        "order_validation.json",
        "gtt_error_modify_integer_alert_id",
        "not expressible in Rust's type system: an alert id is a &str, an integer cannot be passed",
    ),
    skip(
        "order_validation.json",
        "gtt_error_cancel_integer_alert_id",
        "not expressible in Rust's type system: an alert id is a &str, an integer cannot be passed",
    ),
    skip(
        "oco_requests.json",
        "error_place_boolean_quantity",
        "not expressible in Rust's type system: a quantity is an i64, a boolean cannot be passed",
    ),
    skip(
        "oco_requests.json",
        "error_place_boolean_trigger_value",
        "not expressible in Rust's type system: OcoLeg's trigger_value is impl Into<Price>, never a boolean",
    ),
    skip(
        "oco_requests.json",
        "error_cancel_integer_alert_id",
        "not expressible in Rust's type system: an alert id is a &str, an integer cannot be passed",
    ),
    skip(
        "slice_plan.json",
        "quantity_fraction_is_an_error",
        "not expressible in Rust's type system: a quantity is an i64, a fraction cannot be passed",
    ),
    skip(
        "slice_plan.json",
        "quantity_boolean_is_an_error",
        "not expressible in Rust's type system: a quantity is an i64, a boolean cannot be passed",
    ),
    skip(
        "slice_plan.json",
        "max_slices_boolean_is_an_error",
        "not expressible in Rust's type system: max_slices is a u32, a boolean cannot be passed",
    ),
    skip(
        "transport_failures.json",
        "read_hook_exception",
        "not expressible in Rust: there is no caller hook or injected HTTP client, so a read has no non-SDK failure",
    ),
    skip(
        "transport_failures.json",
        "read_hook_sdk_error",
        "not expressible in Rust: there is no caller hook or injected HTTP client, so no SDK error is raised inside the send",
    ),
];

/// The skip reason of `name` in `file`, if listed.
pub(super) fn reason(file: &str, name: &str) -> Option<&'static str> {
    SKIPS
        .iter()
        .find(|s| s.file == file && s.name == name)
        .map(|s| s.reason)
}

/// How many cases of `file` are skipped.
pub(super) fn count(file: &str) -> usize {
    SKIPS.iter().filter(|s| s.file == file).count()
}

/// How many `finish` calls a vector file's tests make before it is done (default 1).
const FINISH_PARTS: &[(&str, usize)] = &[("chain_window.json", 2)];

#[derive(Default)]
struct Record {
    reached: HashMap<String, HashSet<String>>,
    finished: HashMap<String, usize>,
    checked: bool,
}

fn record() -> &'static Mutex<Record> {
    static RECORD: OnceLock<Mutex<Record>> = OnceLock::new();
    RECORD.get_or_init(|| Mutex::new(Record::default()))
}

/// Marks case `name` of `file` as reached and returns its skip reason: `Some` means the module must skip it (and
/// may check the case is still the refusal it was), `None` means it must run it.
pub(super) fn reach(file: &str, name: &str) -> Option<&'static str> {
    record()
        .lock()
        .unwrap()
        .reached
        .entry(file.to_owned())
        .or_default()
        .insert(name.to_owned());
    reason(file, name)
}

/// [`reach`] for a module that skips nothing of `file`: a listed skip for it would not be honoured, so it panics.
pub(super) fn ran(file: &str, name: &str) {
    assert!(
        reach(file, name).is_none(),
        "{file}: {name} is a listed skip but this module runs it"
    );
}

/// Marks one part of `file`'s conformance tests as complete. When every vector file with a module has finished
/// (and the completeness tests, as the file `completeness`), the last test to finish checks that every case of every
/// file was reached and panics with the unreached ones. A filtered run (not every test ran) never gets there.
pub(super) fn finish(file: &str) {
    assert!(
        super::completeness::files_to_finish()
            .iter()
            .any(|f| f == file),
        "skips::finish({file:?}): not a file a conformance module finishes"
    );
    let problems = {
        let mut rec = record().lock().unwrap();
        *rec.finished.entry(file.to_owned()).or_default() += 1;
        let all_done = super::completeness::files_to_finish()
            .iter()
            .all(|f| rec.finished.get(f.as_str()).copied().unwrap_or(0) >= parts(f));
        if !all_done || rec.checked {
            return;
        }
        rec.checked = true;
        super::completeness::unreached(&rec.reached)
    };
    assert!(
        problems.is_empty(),
        "conformance completeness: cases no test reached:\n  {}",
        problems.join("\n  ")
    );
}

pub(super) fn parts(file: &str) -> usize {
    FINISH_PARTS
        .iter()
        .find(|(f, _)| *f == file)
        .map_or(1, |(_, n)| *n)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn reason_finds_a_listed_case_only_in_its_file() {
        assert!(reason("scrip_keys.json", "pair_with_non_string_token").is_some());
        assert!(reason("slice_plan.json", "pair_with_non_string_token").is_none());
    }

    #[test]
    fn count_is_per_file() {
        assert_eq!(count("order_validation.json"), 7);
        assert_eq!(count("checksum.json"), 0);
    }
}
