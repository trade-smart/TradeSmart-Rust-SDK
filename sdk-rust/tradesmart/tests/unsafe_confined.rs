//! `unsafe` stays where it is reviewed: `unsafe_code` is denied for the whole workspace, and only the operating-system
//! layer (`tradesmart/src/os/`) and the allocation budgets' counting allocator (`tradesmart/src/alloc_budget_tests.rs`)
//! may allow it. A module-level `allow(unsafe_code)` anywhere else, or an `unsafe` block, function, impl, trait,
//! extern block or attribute in any other Rust file of the workspace, fails this test. (Clippy's
//! `undocumented_unsafe_blocks` and `multiple_unsafe_ops_per_block`, denied in `[workspace.lints.clippy]`, hold each
//! allowed block to one operation with a `// SAFETY:` comment.)
#![forbid(unsafe_code)]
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

/// Every `.rs` file under `dir`, skipping the build folder `target`.
fn rust_files(dir: &Path, out: &mut Vec<PathBuf>) {
    for entry in fs::read_dir(dir).unwrap() {
        let path = entry.unwrap().path();
        if path.file_name().is_some_and(|n| n == "target") {
            continue;
        }
        if path.is_dir() {
            rust_files(&path, out);
        } else if path.extension().is_some_and(|e| e == "rs") {
            out.push(path);
        }
    }
}

fn is_ident(c: char) -> bool {
    c.is_alphanumeric() || c == '_'
}

/// `src` with its comments (line, doc and block, nested) and the contents of its string, raw string and character
/// literals blanked to spaces; newlines are kept, so line numbers stay. Lifetimes and labels stay code.
fn code_only(src: &str) -> String {
    let c: Vec<char> = src.chars().collect();
    let at = |k: usize| c.get(k).copied();
    let mut out = String::with_capacity(src.len());
    let blank = |out: &mut String, ch: char| out.push(if ch == '\n' { '\n' } else { ' ' });
    let mut i = 0;
    while i < c.len() {
        let ch = c[i];
        let after_ident = i > 0 && is_ident(c[i - 1]);
        if ch == '/' && at(i + 1) == Some('/') {
            while i < c.len() && c[i] != '\n' {
                out.push(' ');
                i += 1;
            }
        } else if ch == '/' && at(i + 1) == Some('*') {
            let mut depth = 0usize;
            while i < c.len() {
                if c[i] == '/' && at(i + 1) == Some('*') {
                    depth += 1;
                    out.push_str("  ");
                    i += 2;
                } else if c[i] == '*' && at(i + 1) == Some('/') {
                    depth -= 1;
                    out.push_str("  ");
                    i += 2;
                    if depth == 0 {
                        break;
                    }
                } else {
                    blank(&mut out, c[i]);
                    i += 1;
                }
            }
        } else if ch == '"' {
            out.push('"');
            i += 1;
            while i < c.len() && c[i] != '"' {
                if c[i] == '\\' {
                    blank(&mut out, c[i]);
                    i += 1;
                    if i >= c.len() {
                        break;
                    }
                }
                blank(&mut out, c[i]);
                i += 1;
            }
            if i < c.len() {
                out.push('"');
                i += 1;
            }
        } else if !after_ident
            && (ch == 'r' || (ch == 'b' && at(i + 1) == Some('r')))
            && raw_string_hashes(&c, i + usize::from(ch == 'b') + 1).is_some()
        {
            let open = i + usize::from(ch == 'b') + 1;
            let hashes = raw_string_hashes(&c, open).unwrap();
            let body = open + hashes + 1;
            out.extend(&c[i..body]);
            i = body;
            while i < c.len() {
                if c[i] == '"' && (1..=hashes).all(|k| at(i + k) == Some('#')) {
                    out.extend(&c[i..=i + hashes]);
                    i += hashes + 1;
                    break;
                }
                blank(&mut out, c[i]);
                i += 1;
            }
        } else if ch == '\'' && (at(i + 1) == Some('\\') || at(i + 2) == Some('\'')) {
            // A character literal ('x', '"', '\n', '\u{..}'); a lifetime or label ('a) stays code.
            out.push('\'');
            i += 1;
            if at(i) == Some('\\') {
                out.push_str("  ");
                i += 2;
            }
            while i < c.len() && c[i] != '\'' {
                blank(&mut out, c[i]);
                i += 1;
            }
            if i < c.len() {
                out.push('\'');
                i += 1;
            }
        } else {
            out.push(ch);
            i += 1;
        }
    }
    out
}

/// The number of `#` of a raw string whose `#`s start at `from` (`r"`, `r#"`, ...), or `None` when no `"` follows.
fn raw_string_hashes(c: &[char], from: usize) -> Option<usize> {
    let hashes = c[from.min(c.len())..]
        .iter()
        .take_while(|&&h| h == '#')
        .count();
    (c.get(from + hashes) == Some(&'"')).then_some(hashes)
}

/// Whether `text` holds `word` as a whole identifier.
fn has_word(text: &str, word: &str) -> bool {
    text.match_indices(word).any(|(at, _)| {
        !text[..at].chars().next_back().is_some_and(is_ident)
            && !text[at + word.len()..].chars().next().is_some_and(is_ident)
    })
}

/// The 1-based numbers of the lines of `code` that use `unsafe` as code (a block, `unsafe fn`, `unsafe impl`,
/// `unsafe trait`, `unsafe extern`, an `unsafe(...)` attribute) or name the `unsafe_code` lint anywhere but in a
/// one-line `forbid(unsafe_code)` or `deny(unsafe_code)` (so an `allow` or `expect` spread over several lines counts).
/// Comments and the contents of literals are left out first, so "unsafe permissions" in a message or a doc comment,
/// or a `//` inside a string, changes nothing.
fn unsafe_uses(code: &str) -> Vec<usize> {
    let mut lines = Vec::new();
    for (i, text) in code_only(code).lines().enumerate() {
        let strict = text.contains("forbid(") || text.contains("deny(");
        let loosened = ["allow(", "expect(", "warn("]
            .iter()
            .any(|w| text.contains(w));
        let names_lint = has_word(text, "unsafe_code") && (loosened || !strict);
        let mut used = false;
        for (at, _) in text.match_indices("unsafe") {
            let before = text[..at].chars().next_back();
            let rest = &text[at + "unsafe".len()..];
            if before.is_some_and(is_ident) || rest.chars().next().is_some_and(is_ident) {
                continue;
            }
            let rest = rest.trim_start();
            if rest.starts_with('{')
                || rest.starts_with('(')
                || ["fn", "impl", "trait", "extern"]
                    .iter()
                    .any(|w| rest.starts_with(w))
                || rest.is_empty()
            {
                used = true;
            }
        }
        if names_lint || used {
            lines.push(i + 1);
        }
    }
    lines
}

/// Whether `rel` (a path below the workspace root, `/`-separated) may hold `unsafe`.
fn may_hold_unsafe(rel: &str) -> bool {
    rel.starts_with("tradesmart/src/os/") || rel == "tradesmart/src/alloc_budget_tests.rs"
}

#[test]
fn the_scan_finds_code_uses_and_skips_text() {
    let code = "fn a() {\n    // SAFETY: fine\n    let x = unsafe { f() };\n}\nunsafe fn g() {}\nunsafe impl Send for X {}\n\
                #[unsafe(no_mangle)]\nextern \"C\" fn h() {}\n#![allow(unsafe_code)]\n\
                let m = \"has unsafe permissions\";\n/// Never unsafe here.\nlet unsafe_ok = 1;\n\
                let v = unsafe\n    { f() };\n";
    assert_eq!(unsafe_uses(code), [3, 5, 6, 7, 9, 13]);
}

#[test]
fn a_double_slash_inside_a_string_hides_nothing_after_it() {
    let code = "let u = \"https://example.invalid\"; let p = unsafe { f() };\nlet v = 1;\n";
    assert_eq!(unsafe_uses(code), [1]);
}

#[test]
fn the_lint_name_counts_on_its_own_and_only_forbid_or_deny_is_fine() {
    let code = "#![allow(\n    unsafe_code,\n)]\n#![forbid(unsafe_code)]\n#![deny(unsafe_code)]\n\
                #[expect(unsafe_code)]\n";
    assert_eq!(unsafe_uses(code), [2, 6]);
}

#[test]
fn strings_chars_and_block_comments_are_not_code() {
    let code = "let q = '\"'; let s = \"unsafe { }\";\nlet r = r#\"unsafe { \"quoted\" }\"#;\n\
                /* unsafe { } */ let t = 1;\nlet m = \"two\nunsafe {\n lines\";\nfn f<'a>(x: &'a u8) {}\n";
    assert_eq!(unsafe_uses(code), Vec::<usize>::new());
}

#[test]
fn unsafe_is_only_in_the_os_layer_and_the_counting_allocator() {
    let root = workspace_root();
    let mut files = Vec::new();
    rust_files(&root, &mut files);
    assert!(files.len() > 50, "found only {} Rust files", files.len());
    let mut found = Vec::new();
    let mut allowed_seen = false;
    for file in files {
        let rel = file
            .strip_prefix(&root)
            .unwrap()
            .to_string_lossy()
            .replace('\\', "/");
        // Scanned like every other file: its patterns and samples are literals, which the scan leaves out.
        let text = fs::read_to_string(&file).unwrap();
        if rel == "tradesmart/tests/unsafe_confined.rs" {
            assert!(
                text.lines().any(|l| l == "#![forbid(unsafe_code)]"),
                "the scanner itself must forbid unsafe code"
            );
        }
        let lines = unsafe_uses(&text);
        if may_hold_unsafe(&rel) {
            allowed_seen |= !lines.is_empty();
        } else {
            found.extend(lines.into_iter().map(|n| format!("{rel}:{n}")));
        }
    }
    assert!(found.is_empty(), "unsafe outside src/os/: {found:?}");
    assert!(allowed_seen, "the scan found no unsafe even in src/os/");
}
