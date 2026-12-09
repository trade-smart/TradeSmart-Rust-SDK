//! The read-only live suite never changes anything on the account ("Live read-only").
//!
//! This test scans every file under `livetests/` and fails on any mention of a state-changing method, of
//! `generate_session` (it exchanges an auth code) or of the raw `.request(` call (it can reach any endpoint). A
//! mention counts anywhere in a file, comments included, so the suite's own text never names them either.
#![allow(
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::panic,
    clippy::indexing_slicing
)]

use std::fs;
use std::path::{Path, PathBuf};

/// The methods the live suite must never call, by name (snake_case, as in both clients).
const FORBIDDEN: &[&str] = &[
    "place_order",
    "place_sliced_order",
    "modify_order",
    "cancel_order",
    "exit_order",
    "place_gtt",
    "modify_gtt",
    "cancel_gtt",
    "place_oco",
    "modify_oco",
    "cancel_oco",
    "generate_session",
];

fn is_ident(c: char) -> bool {
    c.is_alphanumeric() || c == '_'
}

/// What is forbidden in `text`: each forbidden name as a whole word (not part of a longer identifier, so
/// `cancel_order_history` would not match), and a method call `.request(` (whitespace allowed inside).
fn violations(text: &str) -> Vec<String> {
    let mut found = Vec::new();
    for name in FORBIDDEN {
        for (at, _) in text.match_indices(name) {
            let before = text[..at].chars().next_back();
            let after = text[at + name.len()..].chars().next();
            if !before.is_some_and(is_ident) && !after.is_some_and(is_ident) {
                found.push((*name).to_owned());
            }
        }
    }
    for (at, _) in text.match_indices('.') {
        let rest = text[at + 1..].trim_start();
        if let Some(after) = rest.strip_prefix("request") {
            let next = after.chars().next();
            let call = after.trim_start().starts_with('(') || after.trim_start().starts_with("::<");
            if !next.is_some_and(is_ident) && call {
                found.push(".request(".to_owned());
            }
        }
    }
    // `request` named through a path in any position: `T::request(..)`, `.map(AsyncTradeSmart::request)`.
    for (at, _) in text.match_indices("::") {
        let rest = text[at + 2..].trim_start();
        if let Some(after) = rest.strip_prefix("request") {
            if !after.chars().next().is_some_and(is_ident) {
                found.push("::request".to_owned());
            }
        }
    }
    // Another file pulled in under a different name: `#[path = ".."]` and the `include` macros.
    for (at, _) in text.match_indices('#') {
        let rest = text[at + 1..].trim_start();
        let rest = rest.strip_prefix('!').unwrap_or(rest).trim_start();
        if let Some(rest) = rest.strip_prefix('[') {
            if let Some(after) = rest.trim_start().strip_prefix("path") {
                if !after.chars().next().is_some_and(is_ident) {
                    found.push("#[path".to_owned());
                }
            }
        }
    }
    for name in ["include", "include_str", "include_bytes"] {
        for (at, _) in text.match_indices(name) {
            let before = text[..at].chars().next_back();
            let after = &text[at + name.len()..];
            if !before.is_some_and(is_ident) && after.trim_start().starts_with('!') {
                found.push("include!".to_owned());
            }
        }
    }
    found
}

fn livetests_dir() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR"))
        .parent()
        .unwrap()
        .join("livetests")
}

fn files_under(dir: &Path, out: &mut Vec<PathBuf>) {
    for entry in fs::read_dir(dir).unwrap() {
        let path = entry.unwrap().path();
        if path.is_dir() {
            files_under(&path, out);
        } else {
            out.push(path);
        }
    }
}

#[test]
fn the_live_suite_calls_nothing_that_changes_the_account() {
    let dir = livetests_dir();
    assert!(dir.is_dir(), "livetests/ is missing: {}", dir.display());
    let mut files = Vec::new();
    files_under(&dir, &mut files);
    let rust: Vec<_> = files
        .iter()
        .filter(|p| p.extension().is_some_and(|e| e == "rs"))
        .collect();
    assert!(
        rust.len() >= 3,
        "the scan found {} Rust files under livetests/, expected the suite (live.rs, recorder.rs, lock.rs)",
        rust.len()
    );
    let mut bad = Vec::new();
    for path in files {
        // Build output never lands here, but a stray binary must not break the scan.
        let Ok(text) = fs::read_to_string(&path) else {
            continue;
        };
        for what in violations(&text) {
            bad.push(format!("{}: {what}", path.display()));
        }
    }
    assert!(
        bad.is_empty(),
        "state-changing calls in the live suite: {bad:#?}"
    );
}

/// The scan covers the read-only live suite only: the live-order driver (`livedriver/`, a sibling folder) makes the
/// state-changing calls the harness asks for by design, and has its own scan (`tests/livedriver_scan.rs`).
#[test]
fn the_scan_covers_the_live_suite_only() {
    let dir = livetests_dir();
    assert_eq!(dir.file_name().and_then(|n| n.to_str()), Some("livetests"));
    let driver = dir.parent().unwrap().join("livedriver");
    assert!(driver.is_dir(), "{}", driver.display());
    assert!(!driver.starts_with(&dir));
}

#[test]
fn the_scan_catches_every_forbidden_name() {
    for name in FORBIDDEN {
        assert_eq!(
            violations(&format!("client.{name}(params)")),
            [*name],
            "{name}"
        );
        assert_eq!(violations(&format!("c.{name}\n    (p)")), [*name], "{name}");
        // Passed as a value or named in a comment, it still counts.
        assert_eq!(
            violations(&format!("// never {name} here")),
            [*name],
            "{name}"
        );
    }
}

#[test]
fn the_scan_catches_the_raw_request_call() {
    assert_eq!(violations("client.request(\"X\", p, o)"), [".request("]);
    assert_eq!(violations("client . request (\"X\")"), [".request("]);
    assert_eq!(violations("client.request::<T>(1)"), [".request("]);
    assert_eq!(violations("client\n    .request(\"X\")"), [".request("]);
}

#[test]
fn the_scan_leaves_longer_names_and_plain_words_alone() {
    assert!(violations("client.order_history(id)").is_empty());
    assert!(violations("fn cancel_order_history() {}").is_empty());
    assert!(violations("let my_place_order = 1;").is_empty());
    assert!(violations("RequestOptions::read(); let request = 1;").is_empty());
    assert!(violations("x.requested(1); x.request_id").is_empty());
}

// ---- more ways to reach a forbidden call, and the dependency list ----

#[test]
fn the_scan_catches_request_as_a_path_in_any_position() {
    for text in [
        "calls.map(AsyncTradeSmart::request)",
        "let f = TradeSmart::request;",
        "T::request(&c, \"X\", p, o)",
        "<TradeSmart>::request (&c)",
        "x :: request",
        "AsyncTradeSmart\n    ::request",
    ] {
        assert_eq!(violations(text), ["::request"], "{text}");
    }
    assert!(violations("RequestOptions::request_id; a::requested").is_empty());
}

#[test]
fn the_scan_catches_attributes_and_macros_that_pull_in_other_files() {
    for text in [
        "#[path = \"elsewhere.rs\"]\nmod elsewhere;",
        "#[ path=\"x.rs\" ] mod x;",
        "#![path = \"x.rs\"]",
        "include!(\"../../other/file.rs\");",
        "include ! (\"x.rs\")",
        "const S: &str = include_str!(\"x\");",
        "const B: &[u8] = include_bytes!(\"x\");",
    ] {
        assert_eq!(violations(text).len(), 1, "{text}: {:?}", violations(text));
    }
    assert!(violations("let path = 1; fn include() {} #[test] fn f() {}").is_empty());
}

/// Every dependency the manifest names, as `<table>.<name>` (with `(package=..)` for a renamed one), in every
/// dependency table, plain or under `target.*`.
fn dependencies(manifest: &str) -> std::collections::BTreeSet<String> {
    const TABLES: [&str; 3] = ["dependencies", "dev-dependencies", "build-dependencies"];
    let doc: toml::Table = manifest.parse().unwrap();
    let mut out = std::collections::BTreeSet::new();
    let mut take = |table: &str, deps: &toml::Table| {
        for (name, spec) in deps {
            let renamed = spec
                .get("package")
                .and_then(toml::Value::as_str)
                .map(|p| format!("(package={p})"))
                .unwrap_or_default();
            out.insert(format!("{table}.{name}{renamed}"));
        }
    };
    for table in TABLES {
        if let Some(deps) = doc.get(table).and_then(toml::Value::as_table) {
            take(table, deps);
        }
    }
    if let Some(targets) = doc.get("target").and_then(toml::Value::as_table) {
        for (cfg, body) in targets {
            for table in TABLES {
                if let Some(deps) = body.get(table).and_then(toml::Value::as_table) {
                    take(&format!("target.{cfg}.{table}"), deps);
                }
            }
        }
    }
    out
}

/// What `livetests/Cargo.toml` may depend on: the SDK under test and the test tools, nothing that could reach the
/// server another way (an HTTP client, a second SDK) and no runtime or build dependency at all.
const EXPECTED_DEPENDENCIES: &[&str] = &[
    "dev-dependencies.chrono",
    "dev-dependencies.futures-util",
    "dev-dependencies.rust_decimal",
    "dev-dependencies.serde_json",
    "dev-dependencies.tempfile",
    "dev-dependencies.tokio",
    "dev-dependencies.tradesmart",
];

fn unexpected_dependencies(manifest: &str) -> Vec<String> {
    dependencies(manifest)
        .into_iter()
        .filter(|d| !EXPECTED_DEPENDENCIES.contains(&d.as_str()))
        .collect()
}

#[test]
fn the_live_suite_depends_on_exactly_the_expected_crates() {
    let text = fs::read_to_string(livetests_dir().join("Cargo.toml")).unwrap();
    assert_eq!(unexpected_dependencies(&text), Vec::<String>::new());
    let found = dependencies(&text);
    let missing: Vec<_> = EXPECTED_DEPENDENCIES
        .iter()
        .filter(|d| !found.contains(**d))
        .collect();
    assert!(missing.is_empty(), "expected but not declared: {missing:?}");
}

#[test]
fn the_dependency_check_catches_every_form_of_extra_dependency() {
    let base = "[package]\nname = \"livetests\"\n[dev-dependencies]\ntokio = \"1\"\n";
    assert!(unexpected_dependencies(base).is_empty());
    for (extra, what) in [
        ("reqwest = \"0.12\"\n", "dev-dependencies.reqwest"),
        ("[dependencies]\ntokio = \"1\"\n", "dependencies.tokio"),
        (
            "[build-dependencies]\ncc = \"1\"\n",
            "build-dependencies.cc",
        ),
        (
            "[target.'cfg(unix)'.dependencies]\nlibc = \"0.2\"\n",
            "target.cfg(unix).dependencies.libc",
        ),
        (
            "http = { package = \"reqwest\", version = \"0.12\" }\n",
            "dev-dependencies.http(package=reqwest)",
        ),
    ] {
        // A bare key goes under the existing [dev-dependencies]; a table header starts its own table.
        let manifest = format!("{base}{extra}");
        assert_eq!(unexpected_dependencies(&manifest), [what], "{extra}");
    }
}
