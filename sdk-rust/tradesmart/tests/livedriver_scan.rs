//! The live-order driver (`livedriver/`) by its text: the start-up refusal comes before any client is built, the real
//! driver never touches the offline broker, the offline program never reads an order opt-in or the environment's
//! login, and nothing writes to stdout but the protocol loop's one writer. Also: the driver is a workspace member that
//! is never built by default, never published, and the public API file never shows the response tap.
#![allow(
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::panic,
    clippy::indexing_slicing
)]

use std::fs;
use std::path::{Path, PathBuf};

fn workspace_root() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR"))
        .parent()
        .unwrap()
        .to_path_buf()
}

fn driver_file(relative: &str) -> String {
    let path = workspace_root().join("livedriver").join(relative);
    fs::read_to_string(&path).unwrap_or_else(|e| panic!("{}: {e}", path.display()))
}

/// `text` without its comments (line and block) and string literals' contents are kept: the checks below look for
/// code, and a comment that names a variable must not satisfy them.
fn code_only(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    let mut chars = text.chars().peekable();
    let mut in_string = false;
    while let Some(c) = chars.next() {
        if in_string {
            out.push(c);
            if c == '\\' {
                if let Some(next) = chars.next() {
                    out.push(next);
                }
            } else if c == '"' {
                in_string = false;
            }
            continue;
        }
        match (c, chars.peek()) {
            ('/', Some('/')) => {
                for next in chars.by_ref() {
                    if next == '\n' {
                        out.push('\n');
                        break;
                    }
                }
            }
            ('/', Some('*')) => {
                chars.next();
                let mut last = ' ';
                for next in chars.by_ref() {
                    if last == '*' && next == '/' {
                        break;
                    }
                    last = next;
                }
            }
            ('"', _) => {
                in_string = true;
                out.push(c);
            }
            _ => out.push(c),
        }
    }
    out
}

fn rust_files(dir: &Path, out: &mut Vec<PathBuf>) {
    for entry in fs::read_dir(dir).unwrap() {
        let path = entry.unwrap().path();
        if path.is_dir() {
            rust_files(&path, out);
        } else if path.extension().is_some_and(|e| e == "rs") {
            out.push(path);
        }
    }
}

#[test]
fn main_checks_the_three_variables_before_it_builds_a_client() {
    let main = code_only(&driver_file("src/main.rs"));
    let build = main
        .find("from_env_with")
        .expect("main.rs builds its client with from_env_with");
    for variable in [
        "\"TRADESMART_LIVE_DRIVER_RUN\"",
        "\"TRADESMART_LIVE_TESTS\"",
        "\"TRADESMART_LIVE_ORDER_TESTS\"",
    ] {
        let at = main
            .find(variable)
            .unwrap_or_else(|| panic!("main.rs does not check {variable}"));
        assert!(
            at < build,
            "{variable} is checked after the client is built"
        );
    }
    // The refusal itself: the run's nonce must be non-empty and both opt-ins exactly 1.
    assert!(
        main.contains("== \"1\"") || main.contains("!= \"1\""),
        "the opt-ins are compared with \"1\""
    );
}

#[test]
fn the_real_driver_never_uses_the_offline_broker() {
    let main = code_only(&driver_file("src/main.rs"));
    for word in ["testing", "OfflineBroker", "livedriver-offline"] {
        assert!(!main.contains(word), "main.rs names {word}");
    }
}

#[test]
fn the_offline_program_reads_no_opt_in_and_no_login() {
    let offline = code_only(&driver_file("src/bin/offline.rs"));
    assert!(
        !offline.contains("TRADESMART_LIVE_"),
        "offline.rs names a TRADESMART_LIVE_ variable"
    );
    assert!(
        !offline.contains("from_env"),
        "offline.rs builds a client from the environment"
    );
    assert!(
        offline.contains("OfflineBroker"),
        "offline.rs drives an offline broker"
    );
}

#[test]
fn nothing_writes_to_stdout_but_the_protocol_loop() {
    let mut files = Vec::new();
    rust_files(&workspace_root().join("livedriver/src"), &mut files);
    assert!(files.len() >= 6, "{files:?}");
    let mut taken = 0;
    for path in &files {
        let code = code_only(&fs::read_to_string(path).unwrap());
        // Logs go to stderr only through the masking writer (tracing); no print macro anywhere.
        for forbidden in ["println!", "print!", "eprintln!", "eprint!", "dbg!"] {
            assert!(
                !code.contains(forbidden),
                "{} uses {forbidden}",
                path.display()
            );
        }
        taken += code.matches("stdout()").count();
    }
    // Stdout is taken exactly once: in `serve_stdio`, which hands it to `serve` (the loop with the one writer).
    assert_eq!(
        taken, 1,
        "stdout() is taken more than once in livedriver/src"
    );
    let protocol = code_only(&driver_file("src/protocol.rs"));
    let start = protocol
        .find("pub fn serve_stdio(")
        .expect("protocol.rs has serve_stdio");
    let body = &protocol[start..start + protocol[start..].find("\n}\n").unwrap()];
    assert!(
        body.contains("stdout()") && body.contains("serve("),
        "stdout is taken outside the call to serve: {body}"
    );
    assert_eq!(
        protocol.matches("write_all(").count(),
        1,
        "protocol.rs has exactly one writer of the protocol stream"
    );
    assert!(!protocol.contains("writeln!") && !protocol.contains("write!("));
}

#[test]
fn the_driver_is_a_member_never_built_by_default_and_never_published() {
    let workspace: toml::Table = fs::read_to_string(workspace_root().join("Cargo.toml"))
        .unwrap()
        .parse()
        .unwrap();
    let list = |key: &str| -> Vec<String> {
        workspace["workspace"][key]
            .as_array()
            .unwrap()
            .iter()
            .map(|m| m.as_str().unwrap().to_owned())
            .collect()
    };
    assert!(list("members").contains(&"livedriver".to_owned()));
    assert!(!list("default-members").contains(&"livedriver".to_owned()));
    let manifest: toml::Table = driver_file("Cargo.toml").parse().unwrap();
    assert_eq!(manifest["package"]["publish"].as_bool(), Some(false));
    // The offline program is built only on request (its feature pulls in the offline broker).
    let bins = manifest["bin"].as_array().unwrap();
    let offline = bins
        .iter()
        .find(|b| b["name"].as_str() == Some("livedriver-offline"))
        .unwrap();
    assert_eq!(
        offline["required-features"].as_array().unwrap()[0].as_str(),
        Some("offline")
    );
}

#[test]
fn the_public_api_file_never_shows_the_tap() {
    let api = fs::read_to_string(workspace_root().join("api/tradesmart.txt")).unwrap();
    for word in [
        "livedriver",
        "tap_responses",
        "WireTap",
        "WireEntry",
        "from_env_with_token_file",
        "standard_token_file",
        "token_file_of",
    ] {
        assert!(!api.contains(word), "api/tradesmart.txt shows {word}");
    }
    let script = fs::read_to_string(workspace_root().join("scripts/api-check.sh")).unwrap();
    assert!(
        script.contains("-u RUSTFLAGS") && script.contains("-u RUSTDOCFLAGS"),
        "api-check.sh renders the API with the driver's flags removed"
    );
}

#[test]
fn the_tap_is_compiled_only_behind_its_flag() {
    let lib = fs::read_to_string(workspace_root().join("tradesmart/src/lib.rs")).unwrap();
    let at = lib
        .find("mod livedriver_tap")
        .expect("lib.rs declares the tap");
    let before = &lib[..at];
    let attributes = &before[before
        .rfind(";\n")
        .or_else(|| before.rfind("}\n"))
        .unwrap_or(0)..];
    assert!(
        attributes.contains("#[cfg(all(tradesmart_livedriver"),
        "{attributes}"
    );
    assert!(attributes.contains("#[doc(hidden)]"), "{attributes}");
    // Not a Cargo feature: no crate in a user's dependency tree can switch it on.
    let manifest: toml::Table = fs::read_to_string(workspace_root().join("tradesmart/Cargo.toml"))
        .unwrap()
        .parse()
        .unwrap();
    let features = manifest["features"].to_string();
    assert!(!features.contains("livedriver"), "{features}");
}

/// Every public item of the seam is hidden from the documentation (docs.rs builds without the flag anyway, so this
/// holds even if the flag were ever set there).
#[test]
fn every_public_item_of_the_seam_is_doc_hidden() {
    let text = code_only(
        &fs::read_to_string(workspace_root().join("tradesmart/src/livedriver_tap.rs")).unwrap(),
    );
    let lines: Vec<&str> = text.lines().collect();
    let mut public = 0;
    for (n, line) in lines.iter().enumerate() {
        let item = line.trim_start();
        if item.starts_with("pub fn ")
            || item.starts_with("pub struct ")
            || item.starts_with("pub enum ")
        {
            assert!(
                !line.starts_with(' '),
                "only top-level items are public: {line}"
            );
            public += 1;
            let attributes: Vec<&str> = lines[..n]
                .iter()
                .rev()
                .take_while(|l| l.trim_start().starts_with("#[") || l.trim().is_empty())
                .copied()
                .collect();
            assert!(
                attributes.iter().any(|l| l.contains("#[doc(hidden)]")),
                "not doc(hidden): {line}"
            );
        }
    }
    assert!(public >= 6, "{public} public items found");
}

/// The driver selects the token file through the seam: it never restarts itself, never changes its environment and
/// never runs the login command.
#[test]
fn the_driver_never_restarts_itself_or_changes_its_environment() {
    let main = code_only(&driver_file("src/main.rs"));
    for word in [
        ".exec(",
        "Command::new",
        "set_var",
        "remove_var",
        "cli::run",
        "current_exe",
    ] {
        assert!(!main.contains(word), "main.rs uses {word}");
    }
    assert!(main.contains("from_env_with_token_file"));
    let manifest: toml::Table = driver_file("Cargo.toml").parse().unwrap();
    let features = manifest["dependencies"]["tradesmart"]["features"].to_string();
    assert!(!features.contains("cli"), "{features}");
}

#[test]
fn the_scan_helpers_see_code_not_comments() {
    assert_eq!(code_only("a // b\nc"), "a \nc");
    assert_eq!(code_only("a /* b */ c"), "a  c");
    assert_eq!(
        code_only("x(\"// not a comment\")"),
        "x(\"// not a comment\")"
    );
}
