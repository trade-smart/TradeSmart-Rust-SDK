//! Repository layout rules for `sdk-rust/` (the public tree rules and the dependency list).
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

/// Every file and folder under `dir`, skipping the build folder `target`.
fn walk(dir: &Path, out: &mut Vec<PathBuf>) {
    for entry in fs::read_dir(dir).unwrap() {
        let path = entry.unwrap().path();
        if path.file_name().is_some_and(|n| n == "target") {
            continue;
        }
        out.push(path.clone());
        if path.is_dir() {
            walk(&path, out);
        }
    }
}

fn all_paths() -> Vec<PathBuf> {
    let mut out = Vec::new();
    walk(&workspace_root(), &mut out);
    out
}

#[test]
fn no_forbidden_folder_names() {
    let forbidden = [
        ["inter", "nal"].concat(),
        "dist".to_owned(),
        "build".to_owned(),
    ];
    let bad: Vec<_> = all_paths()
        .into_iter()
        .filter(|p| p.is_dir())
        .filter(|p| {
            p.file_name()
                .and_then(|n| n.to_str())
                .is_some_and(|n| forbidden.iter().any(|f| f == n))
        })
        .collect();
    assert!(bad.is_empty(), "forbidden folders: {bad:?}");
}

#[test]
fn no_file_names_private_material() {
    let needles = [["intern", "al/"].concat(), [".super", "powers"].concat()];
    let mut bad = Vec::new();
    for path in all_paths().into_iter().filter(|p| p.is_file()) {
        let Ok(text) = fs::read_to_string(&path) else {
            continue; // not text
        };
        if needles.iter().any(|n| text.contains(n.as_str())) {
            bad.push(path);
        }
    }
    assert!(bad.is_empty(), "files naming private material: {bad:?}");
}

#[test]
fn runtime_dependencies_are_exactly_the_allowed_list() {
    let text = fs::read_to_string(workspace_root().join("tradesmart/Cargo.toml")).unwrap();
    let doc: toml::Table = text.parse().unwrap();
    let mut names: Vec<&str> = doc["dependencies"]
        .as_table()
        .unwrap()
        .keys()
        .map(String::as_str)
        .collect();
    names.sort_unstable();
    let mut expected = vec![
        "tokio",
        "hyper",
        "http",
        "http-body-util",
        "bytes",
        "hyper-util",
        "rustls",
        "tokio-rustls",
        "rustls-platform-verifier",
        "ring",
        "tokio-tungstenite",
        "futures-core",
        "futures-util",
        "rust_decimal",
        "chrono",
        "tracing",
        "log",
        "zip",
        "zeroize",
    ];
    expected.sort_unstable();
    assert_eq!(names, expected);
    // Every target table, and the exact keys of each: one OS dependency each, the benchmark build's dev-dependencies.
    let targets = doc["target"].as_table().unwrap();
    let mut target_names: Vec<&str> = targets.keys().map(String::as_str).collect();
    target_names.sort_unstable();
    assert_eq!(
        target_names,
        ["cfg(tradesmart_bench)", "cfg(unix)", "cfg(windows)"]
    );
    for (target, want) in [("cfg(unix)", "libc"), ("cfg(windows)", "windows-sys")] {
        let table = targets[target].as_table().unwrap();
        assert_eq!(
            table.keys().collect::<Vec<_>>(),
            ["dependencies"],
            "{target}"
        );
        assert_eq!(
            table["dependencies"]
                .as_table()
                .unwrap()
                .keys()
                .collect::<Vec<_>>(),
            [want],
            "{target}"
        );
    }
}

/// Both crates are published from their folders: their LICENSE and NOTICE must be there, equal to the workspace's.
#[test]
fn the_crate_ships_the_workspace_license_and_notice() {
    for package in ["tradesmart", "tradesmart-cli"] {
        for name in ["LICENSE", "NOTICE"] {
            let crate_copy = fs::read(workspace_root().join(package).join(name))
                .unwrap_or_else(|_| panic!("{package}/{name} is missing"));
            let workspace = fs::read(workspace_root().join(name)).unwrap();
            assert!(
                crate_copy == workspace,
                "{package}/{name} differs from {name}"
            );
        }
    }
}

/// The login command's crate depends on exactly the library (feature `cli`, without its default features) and tokio
/// (`rt` and `signal`, for Ctrl+C), and builds the `tradesmart` binary; the workspace builds it by default.
#[test]
fn the_cli_crate_depends_on_the_library_and_tokio_only() {
    let text = fs::read_to_string(workspace_root().join("tradesmart-cli/Cargo.toml")).unwrap();
    let doc: toml::Table = text.parse().unwrap();
    let deps = doc["dependencies"].as_table().unwrap();
    let mut names: Vec<&str> = deps.keys().map(String::as_str).collect();
    names.sort_unstable();
    assert_eq!(names, ["tokio", "tradesmart"]);
    assert!(doc.get("target").is_none(), "no target-specific dependency");
    let features = |name: &str| -> Vec<&str> {
        let mut list: Vec<&str> = deps[name]["features"]
            .as_array()
            .unwrap()
            .iter()
            .map(|v| v.as_str().unwrap())
            .collect();
        list.sort_unstable();
        list
    };
    assert_eq!(features("tradesmart"), ["cli"]);
    assert_eq!(features("tokio"), ["rt", "signal"]);
    for name in ["tradesmart", "tokio"] {
        assert_eq!(
            deps[name]["default-features"].as_bool(),
            Some(false),
            "{name}"
        );
    }
    assert_eq!(deps["tradesmart"]["path"].as_str(), Some("../tradesmart"));
    let bins = doc["bin"].as_array().unwrap();
    assert_eq!(bins.len(), 1);
    assert_eq!(bins[0]["name"].as_str(), Some("tradesmart"));
    // Lock-stepped with the library.
    assert_eq!(doc["package"]["version"]["workspace"].as_bool(), Some(true));
    let workspace: toml::Table = fs::read_to_string(workspace_root().join("Cargo.toml"))
        .unwrap()
        .parse()
        .unwrap();
    for key in ["members", "default-members"] {
        let list = workspace["workspace"][key].as_array().unwrap();
        assert!(
            list.iter().any(|m| m.as_str() == Some("tradesmart-cli")),
            "{key}"
        );
    }
}

/// The library enables a feature of a dependency only behind its own feature: `cli` adds hyper's server side and the
/// Windows console calls, `testing` hyper's server side, nothing else; the default adds only the blocking client.
#[test]
fn the_cli_feature_enables_only_what_the_command_needs() {
    let text = fs::read_to_string(workspace_root().join("tradesmart/Cargo.toml")).unwrap();
    let doc: toml::Table = text.parse().unwrap();
    let feature = |name: &str| -> Vec<String> {
        doc["features"][name]
            .as_array()
            .unwrap()
            .iter()
            .map(|v| v.as_str().unwrap().to_owned())
            .collect()
    };
    assert_eq!(
        feature("cli"),
        [
            "hyper/server",
            "windows-sys/Win32_System_Console",
            "windows-sys/Win32_Networking_WinSock"
        ]
    );
    assert_eq!(feature("testing"), ["hyper/server"]);
    assert_eq!(feature("default"), ["blocking"]);
    let mut names: Vec<&str> = doc["features"]
        .as_table()
        .unwrap()
        .keys()
        .map(String::as_str)
        .collect();
    names.sort_unstable();
    assert_eq!(names, ["blocking", "cli", "default", "testing"]);
}

/// The tests that read files outside the crate (the workspace, `specifications/`) are left out of the packaged crate,
/// so a build from the package never looks for them.
#[test]
fn the_package_leaves_out_the_tests_that_read_outside_the_crate() {
    let text = fs::read_to_string(workspace_root().join("tradesmart/Cargo.toml")).unwrap();
    let doc: toml::Table = text.parse().unwrap();
    let exclude: Vec<&str> = doc["package"]["exclude"]
        .as_array()
        .unwrap()
        .iter()
        .map(|v| v.as_str().unwrap())
        .collect();
    for path in [
        "tests/layout.rs",
        "tests/live_scan.rs",
        "tests/livedriver_scan.rs",
        "tests/no_float.rs",
        "tests/public_text.rs",
        "src/conformance/",
    ] {
        assert!(exclude.contains(&path), "package.exclude lacks {path}");
    }
}

#[test]
fn the_benchmark_build_adds_dev_dependencies_only() {
    let text = fs::read_to_string(workspace_root().join("tradesmart/Cargo.toml")).unwrap();
    let doc: toml::Table = text.parse().unwrap();
    let bench = doc["target"]["cfg(tradesmart_bench)"].as_table().unwrap();
    let keys: Vec<&String> = bench.keys().collect();
    assert_eq!(keys, ["dev-dependencies"]);
}

#[test]
fn every_runtime_dependency_turns_default_features_off() {
    let text = fs::read_to_string(workspace_root().join("tradesmart/Cargo.toml")).unwrap();
    let doc: toml::Table = text.parse().unwrap();
    let mut tables = vec![doc["dependencies"].as_table().unwrap()];
    // A target table may hold only dev-dependencies (the benchmark build's).
    for target in doc["target"].as_table().unwrap().values() {
        if let Some(deps) = target.get("dependencies") {
            tables.push(deps.as_table().unwrap());
        }
    }
    let mut bad = Vec::new();
    for table in tables {
        for (name, spec) in table {
            let off = spec
                .as_table()
                .and_then(|t| t.get("default-features"))
                .and_then(toml::Value::as_bool)
                == Some(false);
            if !off {
                bad.push(name.clone());
            }
        }
    }
    assert!(
        bad.is_empty(),
        "dependencies without default-features = false: {bad:?}"
    );
}

// ---- Packaging and release tooling: what crates.io and docs.rs receive, and the checks before a publish. ----

fn read(path: &str) -> String {
    fs::read_to_string(workspace_root().join(path)).unwrap_or_else(|e| panic!("{path}: {e}"))
}

fn manifest(path: &str) -> toml::Table {
    read(path).parse().unwrap()
}

fn strings(value: &toml::Value) -> Vec<&str> {
    value
        .as_array()
        .unwrap()
        .iter()
        .map(|v| v.as_str().unwrap())
        .collect()
}

/// Both crates carry what crates.io shows and searches: at most five valid keywords, valid category slugs, the
/// homepage (the same signup link on both), a description and a README; docs.rs builds the library with every feature
/// and `--cfg docsrs`, so feature-gated items carry their feature badge.
#[test]
fn both_crates_carry_the_registry_metadata() {
    let library = manifest("tradesmart/Cargo.toml");
    let cli = manifest("tradesmart-cli/Cargo.toml");
    for (name, doc, categories) in [
        (
            "tradesmart",
            &library,
            &["api-bindings", "asynchronous", "finance"][..],
        ),
        (
            "tradesmart-cli",
            &cli,
            &["command-line-utilities", "finance"][..],
        ),
    ] {
        let package = &doc["package"];
        let keywords = strings(&package["keywords"]);
        assert!((1..=5).contains(&keywords.len()), "{name}: 1 to 5 keywords");
        for keyword in &keywords {
            let valid = (1..=20).contains(&keyword.len())
                && keyword.starts_with(|c: char| c.is_ascii_alphabetic())
                && keyword
                    .chars()
                    .all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || "-_+".contains(c));
            assert!(valid, "{name}: keyword {keyword:?}");
        }
        let mut got = strings(&package["categories"]);
        got.sort_unstable();
        assert_eq!(got, categories, "{name}: categories");
        for key in ["description", "readme", "homepage"] {
            assert!(package.get(key).is_some(), "{name}: {key}");
        }
    }
    assert_eq!(
        cli["package"]["homepage"].as_str(),
        library["package"]["homepage"].as_str(),
        "the two crates link the same homepage"
    );
    let docs_rs = &library["package"]["metadata"]["docs"]["rs"];
    assert_eq!(docs_rs["all-features"].as_bool(), Some(true));
    assert_eq!(strings(&docs_rs["rustdoc-args"]), ["--cfg", "docsrs"]);
    // The `docsrs` switch turns on the automatic feature badges (docs.rs builds with a nightly rustdoc).
    let lib = read("tradesmart/src/lib.rs");
    assert!(
        lib.lines()
            .any(|l| l.trim() == "#![cfg_attr(docsrs, feature(doc_cfg))]"),
        "lib.rs lacks #![cfg_attr(docsrs, feature(doc_cfg))]"
    );
}

/// The development image installs its pinned system packages from one fixed Debian snapshot, so the exact versions
/// stay downloadable after a Debian point release replaces them in the live index.
#[test]
fn the_dev_image_takes_its_system_packages_from_a_fixed_snapshot() {
    let text = read("Dockerfile");
    let snapshot = text
        .lines()
        .find_map(|l| l.strip_prefix("ARG DEBIAN_SNAPSHOT="))
        .expect("ARG DEBIAN_SNAPSHOT=<YYYYMMDDTHHMMSSZ>");
    let digit = |i: usize| snapshot.as_bytes().get(i).is_some_and(u8::is_ascii_digit);
    assert!(
        snapshot.len() == 16
            && snapshot.as_bytes()[8] == b'T'
            && snapshot.ends_with('Z')
            && (0..8).chain(9..15).all(digit),
        "DEBIAN_SNAPSHOT {snapshot:?} is not YYYYMMDDTHHMMSSZ"
    );
    for needle in [
        "http://snapshot.debian.org/archive/debian/${DEBIAN_SNAPSHOT}",
        "http://snapshot.debian.org/archive/debian-security/${DEBIAN_SNAPSHOT}",
        "Acquire::Check-Valid-Until=false",
        "ARG VALGRIND_VERSION=1:3.19.0-1",
        "ARG MINGW_W64_VERSION=10.0.0-3",
        "ARG MUSL_TOOLS_VERSION=1.2.3-1",
        "valgrind=${VALGRIND_VERSION}",
        "mingw-w64=${MINGW_W64_VERSION}",
        "musl-tools=${MUSL_TOOLS_VERSION}",
    ] {
        assert!(text.contains(needle), "Dockerfile lacks {needle}");
    }
}

/// Clippy lints the Windows-only code too (the Linux gate never compiles it).
#[test]
fn the_cross_check_lints_the_windows_target() {
    let text = read("scripts/cross-check.sh");
    assert!(text.contains(
        "cargo clippy --workspace --all-targets --all-features --locked --target x86_64-pc-windows-gnu -- -D warnings"
    ));
}

/// The changelog follows Keep a Changelog: its header names the format and semantic versioning, every version
/// heading is `## [X.Y.Z] — YYYY-MM-DD` (or `— unreleased` until the release dates it), and the package version has
/// one.
#[test]
fn the_changelog_is_in_keep_a_changelog_form() {
    let text = read("CHANGELOG.md");
    assert!(text.starts_with("# Changelog\n"));
    assert!(text.contains("[Keep a Changelog](https://keepachangelog.com/en/1.1.0/)"));
    assert!(text.contains("[Semantic Versioning](https://semver.org/"));
    let is_version = |v: &str| {
        let parts: Vec<&str> = v.split('.').collect();
        parts.len() == 3
            && parts
                .iter()
                .all(|p| !p.is_empty() && p.chars().all(|c| c.is_ascii_digit()))
    };
    let is_date = |d: &str| {
        d.len() == 10
            && d.char_indices().all(|(i, c)| {
                if i == 4 || i == 7 {
                    c == '-'
                } else {
                    c.is_ascii_digit()
                }
            })
    };
    let mut versions = Vec::new();
    for line in text.lines().filter(|l| l.starts_with("## ")) {
        if line == "## [Unreleased]" {
            continue;
        }
        let rest = line
            .strip_prefix("## [")
            .unwrap_or_else(|| panic!("heading {line:?}"));
        let (version, when) = rest
            .split_once("] — ")
            .unwrap_or_else(|| panic!("heading {line:?}"));
        assert!(is_version(version), "heading {line:?}");
        assert!(when == "unreleased" || is_date(when), "heading {line:?}");
        versions.push(version.to_owned());
    }
    assert!(
        versions.iter().any(|v| v == env!("CARGO_PKG_VERSION")),
        "no CHANGELOG heading for {}",
        env!("CARGO_PKG_VERSION")
    );
}

/// Every place a public page names the crate's own version agrees with the package version: the `User-Agent`, the
/// printed `VERSION`, the README's version line, the versioning page and the dependency lines (major.minor).
#[test]
fn the_pages_name_the_package_version() {
    let version = env!("CARGO_PKG_VERSION");
    let major_minor = version.rsplit_once('.').unwrap().0;
    let mut pages = vec![
        "README.md".to_owned(),
        "tradesmart/README.md".to_owned(),
        "tradesmart-cli/README.md".to_owned(),
    ];
    for entry in fs::read_dir(workspace_root().join("docs/guide")).unwrap() {
        let name = entry.unwrap().file_name().into_string().unwrap();
        if name.ends_with(".md") {
            pages.push(format!("docs/guide/{name}"));
        }
    }
    let version_at = |s: &str| -> String {
        s.chars()
            .take_while(|c| c.is_ascii_digit() || *c == '.')
            .collect::<String>()
            .trim_end_matches('.')
            .to_owned()
    };
    // (the text before the version, whether the full version is required rather than major.minor)
    let after = [
        ("tradesmart-rust/", true),
        ("tradesmart::VERSION); // ", true),
        ("Version ", true),
        ("tradesmart = { version = \"", false),
        ("tradesmart = \"", false),
    ];
    let implements = " implements \"TradeSmart SDK behaviour";
    let mut seen = std::collections::BTreeSet::new();
    let mut bad = Vec::new();
    for page in &pages {
        let text = read(page);
        for (marker, full) in after {
            for (at, _) in text.match_indices(marker) {
                let found = version_at(&text[at + marker.len()..]);
                if found.is_empty() {
                    continue; // "Version numbers", not a version
                }
                seen.insert(marker);
                let want = if full { version } else { major_minor };
                if found != want {
                    bad.push(format!("{page}: {marker}{found} (want {want})"));
                }
            }
        }
        // "2.3.0 implements \"TradeSmart SDK behaviour ..."
        for (at, _) in text.match_indices(implements) {
            let mut before: Vec<char> = text[..at]
                .chars()
                .rev()
                .take_while(|c| c.is_ascii_digit() || *c == '.')
                .collect();
            before.reverse();
            let before: String = before.into_iter().collect();
            seen.insert(implements);
            if before != version {
                bad.push(format!("{page}: {before}{implements} (want {version})"));
            }
        }
    }
    assert!(bad.is_empty(), "version mentions that differ: {bad:?}");
    for marker in [
        "tradesmart-rust/",
        "tradesmart::VERSION); // ",
        "Version ",
        "tradesmart = { version = \"",
        implements,
    ] {
        assert!(
            seen.contains(marker),
            "no page has {marker:?} any more: update this test"
        );
    }
}

/// The package check forbids every path the library's manifest leaves out of the package, and both release scripts
/// are in the contributor commands.
#[test]
fn the_release_scripts_are_wired_in() {
    let rules = read("scripts/package-rules.sh");
    let doc = manifest("tradesmart/Cargo.toml");
    for path in strings(&doc["package"]["exclude"]) {
        assert!(
            rules.contains(path),
            "scripts/package-rules.sh does not forbid {path}"
        );
    }
    let contributing = read("CONTRIBUTING.md");
    for line in [
        "docker compose run --rm dev sh scripts/package-check.sh",
        "docker compose run --rm deps sh scripts/package-check.sh --release",
        "docker compose run --rm dev sh scripts/releasecheck.sh 2.3.0",
    ] {
        assert!(contributing.contains(line), "CONTRIBUTING.md lacks {line}");
    }
}

/// The workspace declares every `cfg` the code uses, so no Rust version warns about one: `docsrs` (the docs.rs build,
/// `src/lib.rs`) among them.
#[test]
fn the_workspace_declares_the_docsrs_cfg() {
    let workspace = manifest("Cargo.toml");
    let check_cfg =
        strings(&workspace["workspace"]["lints"]["rust"]["unexpected_cfgs"]["check-cfg"]);
    assert!(check_cfg.contains(&"cfg(docsrs)"), "{check_cfg:?}");
}

/// Dependabot reads the workspace with a placeholder `src/main.rs` in every member, and cargo names that binary after
/// the package: `examples`, a name cargo forbids, so the whole update failed (first public run, 2026-12-09). The
/// examples crate turns automatic binaries off and lists every program in `src/bin/` instead.
#[test]
fn the_examples_crate_lists_every_program_and_infers_none() {
    let examples = manifest("examples/Cargo.toml");
    assert_eq!(
        examples["package"]
            .get("autobins")
            .and_then(toml::Value::as_bool),
        Some(false)
    );
    let mut listed: Vec<(String, String)> = examples["bin"]
        .as_array()
        .unwrap()
        .iter()
        .map(|bin| {
            (
                bin["name"].as_str().unwrap().to_owned(),
                bin["path"].as_str().unwrap().to_owned(),
            )
        })
        .collect();
    listed.sort();
    let mut programs: Vec<(String, String)> =
        fs::read_dir(workspace_root().join("examples/src/bin"))
            .unwrap()
            .map(|entry| entry.unwrap().file_name().into_string().unwrap())
            .filter_map(|file| file.strip_suffix(".rs").map(str::to_owned))
            .map(|stem| (stem.clone(), format!("src/bin/{stem}.rs")))
            .collect();
    programs.sort();
    assert_eq!(listed, programs);
}

// The release check is tested on a synthetic tree, never on the repository's own text: the repository is unreleased
// on every commit but the release commit, and these tests must pass on both. One test reads the real files, normalised
// to a released state whatever state they are in, so a change of their format is still caught.

/// The version of the synthetic tree.
#[cfg(unix)]
const SYNTHETIC: &str = "9.8.7";

/// A released tree of version `SYNTHETIC` holding every file the release check reads, with the script itself.
#[cfg(unix)]
fn released_tree() -> tempfile::TempDir {
    let dir = tempfile::tempdir().unwrap();
    let v = SYNTHETIC;
    let files = [
        (
            "Cargo.toml",
            format!(
                "[workspace]\nmembers = [\"tradesmart\"]\n\n[workspace.package]\nversion = \"{v}\"\nedition = \"2024\"\n"
            ),
        ),
        (
            "Cargo.lock",
            format!(
                "version = 4\n\n[[package]]\nname = \"tradesmart\"\nversion = \"{v}\"\n\n[[package]]\nname = \"tradesmart-cli\"\nversion = \"{v}\"\n"
            ),
        ),
        (
            "CHANGELOG.md",
            format!(
                "# Changelog\n\n## [Unreleased]\n\n## [{v}] — 2026-12-31\n\n- Added.\n\n## [9.8.6] — 2026-11-30\n\n- Older.\n"
            ),
        ),
        ("README.md", "# Workspace\n".to_owned()),
        (
            "tradesmart/README.md",
            format!("# Library\n\nVersion {v}.\n"),
        ),
        (
            "tradesmart/src/version.rs",
            format!("//! The version.\n\npub const VERSION: &str = \"{v}\";\n"),
        ),
        (
            "tradesmart-cli/Cargo.toml",
            format!(
                "[package]\nname = \"tradesmart-cli\"\n\n[dependencies]\ntradesmart = {{ path = \"../tradesmart\", version = \"{v}\", default-features = false }}\n"
            ),
        ),
        ("tradesmart-cli/README.md", "# Command\n".to_owned()),
        ("docs/guide/one.md", "# One\n\nText.\n".to_owned()),
        ("docs/guide/two.md", "# Two\n".to_owned()),
    ];
    for (file, text) in files {
        let to = dir.path().join(file);
        fs::create_dir_all(to.parent().unwrap()).unwrap();
        fs::write(&to, text).unwrap();
    }
    copy_script(dir.path());
    dir
}

#[cfg(unix)]
fn copy_script(dir: &Path) {
    fs::create_dir_all(dir.join("scripts")).unwrap();
    fs::copy(
        workspace_root().join("scripts/releasecheck.sh"),
        dir.join("scripts/releasecheck.sh"),
    )
    .unwrap();
}

#[cfg(unix)]
fn edit(dir: &Path, file: &str, from: &str, to: &str) {
    let path = dir.join(file);
    let text = fs::read_to_string(&path).unwrap();
    assert!(text.contains(from), "{file} lacks {from:?}");
    fs::write(&path, text.replacen(from, to, 1)).unwrap();
}

/// Runs `sh <args>` in `dir`: (passed, everything it printed).
#[cfg(unix)]
fn run_sh(dir: &Path, args: &[&std::ffi::OsStr]) -> (bool, String) {
    let out = std::process::Command::new("sh")
        .args(args)
        .current_dir(dir)
        .output()
        .unwrap();
    let text = format!(
        "{}{}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    );
    (out.status.success(), text)
}

/// Runs the tree's own copy of the release check from outside the tree (the script finds its folder itself).
#[cfg(unix)]
fn releasecheck(dir: &Path, version: &str) -> (bool, String) {
    let script = dir.join("scripts/releasecheck.sh");
    run_sh(
        dir.parent().unwrap(),
        &[script.as_os_str(), version.as_ref()],
    )
}

/// A released tree passes; a wrong argument names every version place; a bad argument is a usage error.
#[cfg(unix)]
#[test]
fn releasecheck_passes_a_released_tree() {
    let dir = released_tree();
    let (ok, out) = releasecheck(dir.path(), SYNTHETIC);
    assert!(ok, "{out}");
    assert!(
        out.contains(&format!("release check ok: {SYNTHETIC}")),
        "{out}"
    );

    let (ok, out) = releasecheck(dir.path(), "9.9.9");
    assert!(!ok, "{out}");
    for place in [
        "Cargo.toml:",
        "tradesmart/src/version.rs:",
        "tradesmart-cli/Cargo.toml:",
        "Cargo.lock:",
        "no heading \"## [9.9.9] — YYYY-MM-DD\"",
    ] {
        assert!(out.contains(place), "{place}: {out}");
    }

    let (ok, out) = releasecheck(dir.path(), "9.8");
    assert!(!ok && out.contains("usage"), "{out}");
}

/// Every version place that does not follow the version fails, naming its file.
#[cfg(unix)]
#[test]
fn releasecheck_names_each_version_place_that_differs() {
    let v = SYNTHETIC;
    let lock_entry = |name: &str| format!("name = \"{name}\"\nversion = \"{v}\"");
    for (file, from, to) in [
        (
            "Cargo.toml",
            format!("version = \"{v}\""),
            "version = \"0.0.1\"".to_owned(),
        ),
        (
            "tradesmart/src/version.rs",
            format!("= \"{v}\";"),
            "= \"0.0.1\";".to_owned(),
        ),
        (
            "tradesmart-cli/Cargo.toml",
            format!("version = \"{v}\""),
            "version = \"0.0.1\"".to_owned(),
        ),
        (
            "Cargo.lock",
            lock_entry("tradesmart"),
            "name = \"tradesmart\"\nversion = \"0.0.1\"".to_owned(),
        ),
        (
            "Cargo.lock",
            lock_entry("tradesmart-cli"),
            "name = \"tradesmart-cli\"\nversion = \"0.0.1\"".to_owned(),
        ),
    ] {
        let dir = released_tree();
        edit(dir.path(), file, &from, &to);
        let (ok, out) = releasecheck(dir.path(), v);
        assert!(!ok, "{file}: {out}");
        assert!(out.contains(&format!("{file}:")), "{file}: {out}");
        assert!(out.contains("0.0.1"), "{file}: {out}");
    }
}

/// "unreleased" in any page the release shows fails with its file and line; so do an unreleased, undated, duplicated
/// or not-first heading for the version.
#[cfg(unix)]
#[test]
fn releasecheck_refuses_unreleased_text_and_bad_headings() {
    let v = SYNTHETIC;
    for file in [
        "README.md",
        "tradesmart/README.md",
        "tradesmart-cli/README.md",
        "docs/guide/one.md",
        "docs/guide/two.md",
    ] {
        let dir = released_tree();
        let path = dir.path().join(file);
        let text = fs::read_to_string(&path).unwrap();
        fs::write(&path, text + "Not yet released: Unreleased.\n").unwrap();
        let (ok, out) = releasecheck(dir.path(), v);
        assert!(!ok, "{file}: {out}");
        assert!(out.contains(&format!("{file}:")), "{file}: {out}");
        assert!(out.contains("says unreleased"), "{file}: {out}");
    }

    let heading = format!("## [{v}] — 2026-12-31");
    for (to, says) in [
        (format!("## [{v}] — unreleased"), "says unreleased"),
        (format!("## [{v}]"), "is not \"## ["),
        (format!("## [{v}] — 31-12-2026"), "is not \"## ["),
        (
            format!("## [9.8.8] — 2027-01-01\n\n- Newer.\n\n{heading}"),
            "the first version heading is 9.8.8",
        ),
        (
            format!("{heading}\n\n- Twice.\n\n{heading}"),
            "more than one heading",
        ),
    ] {
        let dir = released_tree();
        edit(dir.path(), "CHANGELOG.md", &heading, &to);
        let (ok, out) = releasecheck(dir.path(), v);
        assert!(!ok, "{to}: {out}");
        assert!(out.contains("CHANGELOG.md"), "{to}: {out}");
        assert!(out.contains(says), "{to}: {out}");
    }

    let dir = released_tree();
    edit(dir.path(), "CHANGELOG.md", &heading, "## Notes");
    let (ok, out) = releasecheck(dir.path(), v);
    assert!(!ok && out.contains("no heading"), "{out}");
}

/// The repository's own files, normalised to a released state whatever state they are in (the version's heading
/// dated, every other line that says "unreleased" dropped), pass the check: the release check still reads their
/// format. Nothing here depends on whether the repository is released.
#[cfg(unix)]
#[test]
fn releasecheck_reads_the_repository_files() {
    let version = env!("CARGO_PKG_VERSION");
    let dir = tempfile::tempdir().unwrap();
    let mut files = vec![
        "Cargo.toml".to_owned(),
        "Cargo.lock".to_owned(),
        "CHANGELOG.md".to_owned(),
        "README.md".to_owned(),
        "tradesmart/README.md".to_owned(),
        "tradesmart/src/version.rs".to_owned(),
        "tradesmart-cli/Cargo.toml".to_owned(),
        "tradesmart-cli/README.md".to_owned(),
    ];
    for entry in fs::read_dir(workspace_root().join("docs/guide")).unwrap() {
        let name = entry.unwrap().file_name().into_string().unwrap();
        files.push(format!("docs/guide/{name}"));
    }
    let heading = format!("## [{version}]");
    for file in files {
        let text = fs::read_to_string(workspace_root().join(&file)).unwrap();
        let released: Vec<String> = text
            .lines()
            .filter_map(|line| {
                if file == "CHANGELOG.md" && line.starts_with(&heading) {
                    Some(format!("{heading} — 2026-12-31"))
                } else if line.to_lowercase().contains("unreleased") {
                    None
                } else {
                    Some(line.to_owned())
                }
            })
            .collect();
        let to = dir.path().join(&file);
        fs::create_dir_all(to.parent().unwrap()).unwrap();
        fs::write(&to, released.join("\n") + "\n").unwrap();
    }
    copy_script(dir.path());
    let (ok, out) = releasecheck(dir.path(), version);
    assert!(ok, "{out}");
}

/// Runs the packed-manifest check on `text`: (passed, everything it printed).
#[cfg(unix)]
fn manifest_check(text: &str) -> (bool, String) {
    let dir = tempfile::tempdir().unwrap();
    let file = dir.path().join("Cargo.toml");
    fs::write(&file, text).unwrap();
    run_sh(
        &workspace_root(),
        &[
            "-c".as_ref(),
            ". scripts/package-rules.sh && package_manifest_check \"$1\"".as_ref(),
            "sh".as_ref(),
            file.as_os_str(),
        ],
    )
}

/// The packed manifest keeps no path dependency of any table or form; a target's own `path` is fine.
#[cfg(unix)]
#[test]
fn package_manifest_check_refuses_every_path_dependency() {
    let good = "[package]\nname = \"x\"\n\n[lib]\nname = \"x\"\npath = \"src/lib.rs\"\n\n[[bin]]\nname = \"x\"\npath = \"src/main.rs\"\n\n[[test]]\nname = \"t\"\npath = \"tests/t.rs\"\n\n[dependencies.tokio]\nversion = \"1\"\n";
    let (ok, out) = manifest_check(good);
    assert!(ok, "{out}");
    for bad in [
        "[dependencies.tradesmart]\nversion = \"1\"\npath = \"../tradesmart\"\n",
        "[dependencies]\ntradesmart = { version = \"1\", path = \"/abs/tradesmart\" }\n",
        "[dev-dependencies.genmodels]\npath = \"genmodels\"\n",
        "[build-dependencies]\nb = { path = \"b\" }\n",
        "[target.\"cfg(unix)\".dependencies.libc]\npath = \"libc\"\n",
        "[target.'cfg(unix)'.dependencies]\nlibc = {path=\"libc\"}\n",
    ] {
        let (ok, out) = manifest_check(&format!("{good}\n{bad}"));
        assert!(!ok, "{bad}: {out}");
        assert!(out.contains("path dependency"), "{bad}: {out}");
    }
}

/// Runs the package list rules for `krate` on `files`: (passed, everything it printed).
#[cfg(unix)]
fn package_rules(krate: &str, files: &[&str]) -> (bool, String) {
    let dir = tempfile::tempdir().unwrap();
    let list = dir.path().join("list.txt");
    fs::write(&list, files.join("\n") + "\n").unwrap();
    run_sh(
        &workspace_root(),
        &[
            "-c".as_ref(),
            ". scripts/package-rules.sh && package_list_check \"$1\" \"$2\"".as_ref(),
            "sh".as_ref(),
            krate.as_ref(),
            list.as_os_str(),
        ],
    )
}

/// The package list rules: the required files present, every file allowed, nothing forbidden.
#[cfg(unix)]
#[test]
fn package_rules_accept_a_good_list_and_name_each_bad_file() {
    let base = [
        ".cargo_vcs_info.json",
        "Cargo.lock",
        "Cargo.toml",
        "Cargo.toml.orig",
        "LICENSE",
        "NOTICE",
        "README.md",
        "src/lib.rs",
        "src/client/mod.rs",
        "tests/offline_broker.rs",
        "benches/instructions.rs",
    ];
    let (ok, out) = package_rules("tradesmart", &base);
    assert!(ok, "{out}");

    for (extra, why) in [
        ("src/conformance/mod.rs", "forbidden"),
        ("tests/layout.rs", "forbidden"),
        ("tests/public_text.rs", "forbidden"),
        ("bin/livedriver", "forbidden"),
        ("target/debug/x", "forbidden"),
        (".live-results/run.json", "forbidden"),
        ("src/credentials.json", "forbidden"),
        (".env", "forbidden"),
        // Letter case never hides a forbidden path; a new binary target is refused.
        ("src/Credentials.JSON", "forbidden"),
        (".ENV", "forbidden"),
        ("Tests/Layout.rs", "forbidden"),
        ("SRC/Conformance/mod.rs", "forbidden"),
        ("src/bin/extra.rs", "forbidden"),
        ("src/data.json", "not allowed"),
        ("notes.txt", "not allowed"),
    ] {
        let mut files = base.to_vec();
        files.push(extra);
        let (ok, out) = package_rules("tradesmart", &files);
        assert!(!ok, "{extra}: {out}");
        assert!(out.contains(extra) && out.contains(why), "{extra}: {out}");
    }

    let without_notice: Vec<&str> = base.iter().copied().filter(|f| *f != "NOTICE").collect();
    let (ok, out) = package_rules("tradesmart", &without_notice);
    assert!(
        !ok && out.contains("NOTICE") && out.contains("missing"),
        "{out}"
    );

    let cli = [
        "Cargo.lock",
        "Cargo.toml",
        "Cargo.toml.orig",
        "LICENSE",
        "NOTICE",
        "README.md",
        "src/main.rs",
    ];
    let (ok, out) = package_rules("tradesmart-cli", &cli);
    assert!(ok, "{out}");
    let mut with_test = cli.to_vec();
    with_test.push("tests/x.rs");
    let (ok, out) = package_rules("tradesmart-cli", &with_test);
    assert!(!ok && out.contains("tests/x.rs"), "{out}");
    let mut with_bin = cli.to_vec();
    with_bin.push("src/bin/second.rs");
    let (ok, out) = package_rules("tradesmart-cli", &with_bin);
    assert!(
        !ok && out.contains("src/bin/second.rs") && out.contains("forbidden"),
        "{out}"
    );
    let (ok, out) = package_rules("genmodels", &cli);
    assert!(!ok && out.contains("unknown crate"), "{out}");
}
