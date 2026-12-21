//! What the public tree may say: no other broker's name, no internal path, no non-production
//! host, no token-shaped value in any file under `sdk-rust/`; and the documentation rules the compiler cannot see
//! (no `ignore`d examples, every guide page compiled as a doctest, absolute links on the crate page, a marked test
//! account on every example that places an order).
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

/// Every file under `dir`, skipping the build folder `target`.
fn walk(dir: &Path, out: &mut Vec<PathBuf>) {
    for entry in fs::read_dir(dir).unwrap() {
        let path = entry.unwrap().path();
        if path.file_name().is_some_and(|n| n == "target") {
            continue;
        }
        if path.is_dir() {
            walk(&path, out);
        } else {
            out.push(path);
        }
    }
}

fn text_files() -> Vec<(PathBuf, String)> {
    let mut all = Vec::new();
    walk(&workspace_root(), &mut all);
    all.into_iter()
        .filter_map(|p| fs::read_to_string(&p).ok().map(|t| (p, t)))
        .collect()
}

fn relative(path: &Path) -> String {
    path.strip_prefix(workspace_root())
        .unwrap()
        .to_string_lossy()
        .replace('\\', "/")
}

/// Spelled in pieces so that this file does not name them itself.
fn broker_words() -> Vec<String> {
    vec![
        ["zero", "dha"].concat(),
        ["ki", "te"].concat(),
        ["dh", "an"].concat(),
        ["dh", "anhq"].concat(),
        ["up", "stox"].concat(),
    ]
}

fn is_word_byte(b: u8) -> bool {
    b.is_ascii_alphanumeric() || b == b'_'
}

/// Whether `word` occurs in `text` as a whole word, ignoring case.
fn has_word(text: &str, word: &str) -> bool {
    let lower = text.to_ascii_lowercase();
    let bytes = lower.as_bytes();
    let mut from = 0;
    while let Some(at) = lower[from..].find(word) {
        let start = from + at;
        let end = start + word.len();
        let before = start == 0 || !is_word_byte(bytes[start - 1]);
        let after = end == bytes.len() || !is_word_byte(bytes[end]);
        if before && after {
            return true;
        }
        from = start + 1;
    }
    false
}

#[test]
fn no_file_names_another_broker() {
    let words = broker_words();
    let mut bad = Vec::new();
    for (path, text) in text_files() {
        if let Some(w) = words.iter().find(|w| has_word(&text, w)) {
            bad.push(format!("{} names {w}", relative(&path)));
        }
    }
    assert!(bad.is_empty(), "other brokers named: {bad:?}");
}

/// The three sandbox addresses (the sandbox switch's public constants, owner decision 2026-12-11): the only place
/// the private test host may appear in a file's text. The pattern is derived from the crate's constants, so no file
/// writes the host on its own.
fn sandbox_urls() -> [&'static str; 3] {
    [
        tradesmart::SANDBOX_BASE_URL,
        tradesmart::SANDBOX_WS_URL,
        tradesmart::SANDBOX_AUTHORIZE_URL,
    ]
}

/// Whether `tail`, the text after a sandbox address and its optional slash, is an allowed ending: any run of marks
/// (`. , ; : ! ) ] '`, a double quote or an escaped one) followed by a stop (the end of the text, ASCII white space,
/// a backtick, `<` or `>`). The same allow-list as the export's check (`_ends_the_url`).
fn ends_the_url(tail: &str) -> bool {
    let mut rest = tail;
    loop {
        let mut chars = rest.chars();
        let Some(c) = chars.next() else {
            return true;
        };
        if ".,;:!)]'\"".contains(c) {
            rest = chars.as_str();
        } else if let Some(after) = rest.strip_prefix("\\\"") {
            rest = after;
        } else {
            return matches!(
                c,
                ' ' | '\t' | '\r' | '\n' | '\u{b}' | '\u{c}' | '`' | '<' | '>'
            );
        }
    }
}

/// Whether `text` names the private test host anywhere but inside one of the three sandbox addresses (allowed in the
/// text of a file when `allow_sandbox_urls`, never in a file name). An address counts only when no letter, digit,
/// `+`, `.` or `-` comes right before it and an allowed ending follows it (and its optional slash).
fn names_private_host(text: &str, allow_sandbox_urls: bool) -> bool {
    let host = ["kambala", "-uat"].concat();
    let mut lower = text.to_ascii_lowercase();
    if allow_sandbox_urls {
        let mut spans: Vec<(usize, usize)> = Vec::new();
        for url in sandbox_urls() {
            let url = url.trim_end_matches('/').to_ascii_lowercase();
            for (start, _) in lower.match_indices(&url) {
                let glued = start > 0
                    && lower
                        .as_bytes()
                        .get(start - 1)
                        .is_some_and(|b| b.is_ascii_alphanumeric() || b"+.-".contains(b));
                let mut end = start + url.len();
                if lower.as_bytes().get(end) == Some(&b'/') {
                    end += 1;
                }
                if !glued && ends_the_url(&lower[end..]) {
                    spans.push((start, end));
                }
            }
        }
        spans.sort_unstable();
        // Blank each allowed address (same length, so the later spans keep their places).
        let mut bytes = lower.into_bytes();
        for (start, end) in spans {
            for b in &mut bytes[start..end] {
                *b = b' ';
            }
        }
        lower = String::from_utf8(bytes).unwrap();
    }
    lower.contains(&host)
}

#[test]
fn no_file_names_an_internal_path_or_the_non_production_host() {
    let needles = [
        ["intern", "al/"].concat(),
        [".super", "powers"].concat(),
        ["plot", ".md"].concat(),
        ["Master_", "Prompt"].concat(),
        [".claude", "/"].concat(),
        ["CLAUDE", ".md"].concat(),
        ["docs/super", "powers"].concat(),
    ];
    let mut bad = Vec::new();
    for (path, text) in text_files() {
        let lower = text.to_ascii_lowercase();
        let name = relative(&path).to_ascii_lowercase();
        for n in &needles {
            let n = n.to_ascii_lowercase();
            if lower.contains(&n) || name.contains(&n) {
                bad.push(format!("{} names {n}", relative(&path)));
            }
        }
        if names_private_host(&text, true) {
            bad.push(format!(
                "{} names the non-production host outside the three sandbox addresses",
                relative(&path)
            ));
        }
        if names_private_host(&name, false) {
            bad.push(format!(
                "{} is named after the non-production host",
                relative(&path)
            ));
        }
    }
    assert!(bad.is_empty(), "private material named: {bad:?}");
}

fn sandbox_host() -> String {
    tradesmart::SANDBOX_BASE_URL
        .split_once("://")
        .unwrap()
        .1
        .split('/')
        .next()
        .unwrap()
        .to_owned()
}

#[test]
fn the_three_sandbox_addresses_are_allowed_only_with_an_ending() {
    let (base, ws, authorize) = (
        tradesmart::SANDBOX_BASE_URL,
        tradesmart::SANDBOX_WS_URL,
        tradesmart::SANDBOX_AUTHORIZE_URL,
    );
    let host = sandbox_host();
    let allowed = [
        base.to_owned(),
        ws.to_owned(),
        authorize.to_owned(),
        base.to_ascii_uppercase(),
        ws.trim_end_matches('/').to_owned(),
        format!("see {base}."),
        format!("({base})"),
        format!("{base},"),
        format!("'{base}'"),
        format!("\"{base}\";"),
        format!("(\"{authorize}\")"),
        format!("\\\"{ws}\\\","),
        format!("`{base}`"),
        format!("<{base}>"),
        format!("[{base}] {base}"),
        format!("{base} and {ws}"),
        format!("x {base}\t"),
        format!("{base}\r\nnext line"),
        format!("{base}.\u{c}"),
        format!("BaseURL = \"{base}\""),
    ];
    for line in &allowed {
        assert!(!names_private_host(line, true), "{line:?} is refused");
        assert!(
            names_private_host(line, false),
            "{line:?} is allowed in a file name"
        );
    }
    let refused = [
        host.clone(),
        format!("https://{host}"),
        format!("https://{host}/"),
        format!("https://{host}/Other"),
        format!("{base}Other"),
        format!("{base}/Orders"),
        format!("{base}?x=1"),
        format!("{base};x"),
        format!("{base}:x"),
        format!("{base}$x"),
        format!("{base}(x)"),
        format!("{base}!x"),
        format!("{base}..x"),
        format!("{base}\\x"),
        format!("{ws}*"),
        format!("{authorize}'x"),
        format!("'{base}'x"),
        format!("\"{base}\".x"),
        format!("\"{base}\".to_string()"),
        format!("\"{base}\"/Orders"),
        format!("\\\"{base}\\\"/Orders"),
        format!("{base}.\\\"x"),
        format!("x{base}"),
        format!("a.{base}"),
        format!("a-{base}"),
        format!("+{base}"),
        format!("http://{host}/NorenWClientAPIV2"),
        format!("https://{host}:8443/NorenWClientAPIV2"),
        format!("{base} {host}"),
        format!("{base} https://{host}/x"),
        format!("{ws}/"),
        format!("[{base}]({base})"),
        // ASCII-only case and white space: U+017F is not "s"; U+00A0, U+3000, U+0085, U+2028 do not end a URL.
        base.replacen("https", "http\u{17f}", 1),
        format!("{base}\u{a0}/PlaceOrder"),
        format!("{base}\u{3000}/PlaceOrder"),
        format!("{base}\u{85}/PlaceOrder"),
        format!("{base}\u{2028}/PlaceOrder"),
    ];
    for line in &refused {
        assert!(names_private_host(line, true), "{line:?} is allowed");
    }
}

/// Hex that decodes to UTF-8 text (an encoded request body) is test data, not a secret.
fn hex_is_text(run: &str) -> bool {
    if run.len() % 2 != 0 {
        return false;
    }
    let bytes: Option<Vec<u8>> = (0..run.len())
        .step_by(2)
        .map(|i| u8::from_str_radix(&run[i..i + 2], 16).ok())
        .collect();
    bytes.is_some_and(|b| String::from_utf8(b).is_ok())
}

/// The longest run of `[A-Za-z0-9+/]` (or `_-` too, when `url_safe`) in each token of `line`.
fn runs(line: &str, url_safe: bool) -> Vec<&str> {
    let ok = |c: char| {
        c.is_ascii_alphanumeric() || c == '+' || c == '/' || (url_safe && (c == '_' || c == '-'))
    };
    let mut out = Vec::new();
    let mut start = None;
    for (i, c) in line.char_indices() {
        match (ok(c), start) {
            (true, None) => start = Some(i),
            (false, Some(s)) => {
                out.push(&line[s..i]);
                start = None;
            }
            _ => {}
        }
    }
    if let Some(s) = start {
        out.push(&line[s..]);
    }
    out
}

fn mixed(run: &str) -> bool {
    run.chars().any(|c| c.is_ascii_lowercase())
        && run.chars().any(|c| c.is_ascii_uppercase())
        && run.chars().any(|c| c.is_ascii_digit())
}

fn letters_and_digits(run: &str) -> bool {
    run.chars().any(|c| c.is_ascii_digit()) && run.chars().any(|c| c.is_ascii_alphabetic())
}

const CREDENTIAL_WORDS: [&str; 12] = [
    "bearer",
    "authorization",
    "susertoken",
    "jkey",
    "access_token",
    "access-token",
    "refresh_token",
    "api_key",
    "app_key",
    "private_key",
    "secret",
    "checksum",
];

/// `eyJ`, at least eight URL-safe characters, a dot, at least eight more (the export's JWT shape).
fn is_jwt(line: &str) -> bool {
    let safe = |c: char| c.is_ascii_alphanumeric() || c == '_' || c == '-';
    let mut from = 0;
    while let Some(at) = line[from..].find("eyJ") {
        let rest = &line[from + at + 3..];
        let head = rest.chars().take_while(|c| safe(*c)).count();
        if head >= 8 && rest[head..].starts_with('.') {
            let tail = rest[head + 1..].chars().take_while(|c| safe(*c)).count();
            if tail >= 8 {
                return true;
            }
        }
        from += at + 3;
    }
    false
}

/// Lines that look secret-shaped but are public or synthetic: image digests (public hashes of published images)
/// and four synthetic values in the SDK's own tests (a base64 alphabet table, redaction test inputs).
fn known_harmless(name: &str, line: &str) -> bool {
    (name == "Dockerfile" && line.contains("@sha256:"))
        || (name == "tradesmart/src/net/proxy.rs" && line.contains("const ALPHABET"))
        || (name == "tradesmart/src/stream/proto.rs"
            && line.contains(&["Bearer ", "abcdefghijklmnop", "1234"].concat()))
}

/// Why `line` looks like it holds a secret, if it does (the shapes of the public export's scan, simplified).
fn secret_shape(line: &str) -> Option<&'static str> {
    let lower = line.to_ascii_lowercase();
    let begin = ["-----", "begin "].concat();
    let key_end = ["private key", "-----"].concat();
    if lower.contains(&begin) && lower.contains(&key_end) {
        return Some("a private key block");
    }
    if is_jwt(line) {
        return Some("a JWT");
    }
    let names_credential = CREDENTIAL_WORDS.iter().any(|w| lower.contains(w));
    let names_token = lower.contains("token") || lower.contains("key");
    for run in runs(line, false) {
        let hex = run.len() >= 32 && run.chars().all(|c| c.is_ascii_hexdigit());
        if hex && !hex_is_text(run) {
            return Some("a long hex value");
        }
        if names_credential && run.len() >= 20 && letters_and_digits(run) && !hex_is_text(run) {
            return Some("a credential-shaped run on a credential line");
        }
        if names_token && !names_credential && run.len() >= 32 && mixed(run) {
            return Some("a token-shaped run");
        }
    }
    for run in runs(line, true) {
        if run.len() >= 40 && mixed(run) && run.chars().any(|c| c.is_ascii_digit()) {
            return Some("a long base64-shaped run");
        }
    }
    None
}

#[test]
fn the_secret_scan_finds_what_it_should_and_nothing_else() {
    // The shapes, built here from pieces so that this file is itself clean.
    let hex = "ab12".repeat(16);
    assert!(secret_shape(&format!("checksum = \"{hex}\"")).is_some());
    let jwt = ["eyJ", "hbGciOiJIUzI1NiJ9.", "eyJzdWIiOiIxIn0"].concat();
    assert!(secret_shape(&jwt).is_some());
    let key = ["-----", "BEGIN ", "RSA PRIVATE ", "KEY", "-----"].concat();
    assert!(secret_shape(&key).is_some());
    let credential = ["Authorization: Bearer ", "Abcdef0123456789", "Abcdef0123"].concat();
    assert!(secret_shape(&credential).is_some());
    // Words, hashes of text, and short ids are not secrets.
    assert!(secret_shape("let token = \"test-access-token\";").is_none());
    assert!(secret_shape("TRADESMART_ACCESS_TOKEN=your-token-here").is_none());
    assert!(secret_shape("uid=jData%7B%22uid%22%3A%22TESTCO%22%7D").is_none());
    // Hex that is UTF-8 text.
    let text_hex: String = "jData={\"uid\":\"X\"}"
        .bytes()
        .map(|b| format!("{b:02x}"))
        .collect();
    assert!(secret_shape(&format!("body = {text_hex}")).is_none());
}

#[test]
fn no_file_holds_a_token_shaped_value() {
    let mut bad = Vec::new();
    for (path, text) in text_files() {
        let name = relative(&path);
        // The lock file's package checksums are public hashes of published crates.
        if name == "Cargo.lock" || name.ends_with("/Cargo.lock") {
            continue;
        }
        for (n, line) in text.lines().enumerate() {
            if known_harmless(&name, line) {
                continue;
            }
            if let Some(why) = secret_shape(line) {
                bad.push(format!("{name}:{}: {why}", n + 1));
            }
        }
    }
    assert!(bad.is_empty(), "secret-shaped values: {bad:#?}");
}

// ---- documentation rules ----

fn markdown_files() -> Vec<PathBuf> {
    let mut all = Vec::new();
    walk(&workspace_root(), &mut all);
    all.into_iter()
        .filter(|p| p.extension().is_some_and(|e| e == "md"))
        .collect()
}

fn source_files() -> Vec<PathBuf> {
    let mut all = Vec::new();
    walk(&workspace_root(), &mut all);
    all.into_iter()
        .filter(|p| p.extension().is_some_and(|e| e == "rs"))
        .collect()
}

#[test]
fn no_example_in_the_docs_or_the_sources_is_ignored() {
    // A doctest marked `ignore` is never compiled, so it can rot. `no_run` compiles it without running it.
    let ignore_fence = ["```", "ignore"].concat();
    let ignore_attr = [",", "ignore"].concat();
    let mut bad = Vec::new();
    for path in markdown_files() {
        let text = fs::read_to_string(&path).unwrap();
        for (n, line) in text.lines().enumerate() {
            let l = line.trim_start();
            if l.starts_with("```") && (l.starts_with(&ignore_fence) || l.contains(&ignore_attr)) {
                bad.push(format!("{}:{}", relative(&path), n + 1));
            }
        }
    }
    for path in source_files() {
        let text = fs::read_to_string(&path).unwrap();
        for (n, line) in text.lines().enumerate() {
            let l = line.trim_start();
            let doc = l.starts_with("///") || l.starts_with("//!");
            if doc && l.contains("```") && (l.contains(&ignore_fence) || l.contains(&ignore_attr)) {
                bad.push(format!("{}:{}", relative(&path), n + 1));
            }
        }
    }
    assert!(bad.is_empty(), "ignored examples: {bad:?}");
}

fn guide_pages() -> Vec<String> {
    let dir = workspace_root().join("docs/guide");
    let mut pages: Vec<String> = fs::read_dir(&dir)
        .unwrap()
        .map(|e| e.unwrap().path())
        .filter(|p| p.extension().is_some_and(|e| e == "md"))
        .map(|p| p.file_name().unwrap().to_string_lossy().into_owned())
        .collect();
    pages.sort();
    pages
}

fn pascal(page: &str) -> String {
    page.trim_end_matches(".md")
        .split('-')
        .map(|w| {
            let mut c = w.chars();
            c.next()
                .map(|f| f.to_ascii_uppercase().to_string() + c.as_str())
                .unwrap_or_default()
        })
        .collect()
}

#[test]
fn every_guide_page_is_compiled_as_a_doctest_by_the_examples_crate() {
    let pages = guide_pages();
    assert!(
        pages.len() >= 14,
        "the guide has only {} pages",
        pages.len()
    );
    // The testing page needs the offline broker (feature `testing`): the crate compiles it itself, so the examples crate
    // never builds hyper's server side.
    const IN_CRATE: &str = "testing.md";
    let crate_lib = fs::read_to_string(workspace_root().join("tradesmart/src/lib.rs")).unwrap();
    assert!(
        crate_lib.contains(&format!("include_str!(\"../../docs/guide/{IN_CRATE}\")"))
            && crate_lib.contains("#[cfg(all(doctest, feature = \"testing\"))]")
            && crate_lib.contains("pub struct GuideTesting;"),
        "the crate does not compile {IN_CRATE} as a doctest under the testing feature"
    );
    let pages: Vec<String> = pages.into_iter().filter(|p| p != IN_CRATE).collect();
    let lib = fs::read_to_string(workspace_root().join("examples/src/lib.rs")).unwrap();
    assert!(
        !lib.contains(IN_CRATE),
        "{IN_CRATE} is compiled by the crate, not here"
    );
    let mut missing = Vec::new();
    for page in &pages {
        let line = format!("include_str!(\"../../docs/guide/{page}\")");
        let item = format!("pub struct Guide{};", pascal(page));
        if !lib.contains(&line) || !lib.contains(&item) {
            missing.push(page.clone());
        }
    }
    assert!(
        missing.is_empty(),
        "guide pages without a doctest: {missing:?}"
    );
    let marker = lib.matches("#[cfg(doctest)]").count();
    assert_eq!(
        marker,
        pages.len(),
        "one #[cfg(doctest)] item per guide page"
    );
}

#[test]
fn the_guide_has_every_page() {
    let pages = guide_pages();
    for want in [
        "README.md",
        "getting-started.md",
        "configuration.md",
        "orders.md",
        "streaming.md",
        "instruments.md",
        "errors.md",
        "logging.md",
        "testing.md",
        "reference.md",
        "architecture.md",
        "deviations.md",
        "async-blocking-and-cancellation.md",
        "latency.md",
        "greeks.md",
        "analytics.md",
        "login.md",
    ] {
        assert!(pages.iter().any(|p| p == want), "missing guide page {want}");
    }
}

#[test]
fn the_crate_page_links_are_absolute() {
    let readme = fs::read_to_string(workspace_root().join("tradesmart/README.md")).unwrap();
    let mut bad = Vec::new();
    let mut rest = readme.as_str();
    while let Some(at) = rest.find("](") {
        rest = &rest[at + 2..];
        let end = rest.find(')').unwrap();
        let target = &rest[..end];
        if !(target.starts_with("https://") || target.starts_with("mailto:")) {
            bad.push(target.to_owned());
        }
    }
    assert!(bad.is_empty(), "relative links on the crate page: {bad:?}");
    assert!(readme.contains("cargo add tradesmart"));
}

#[derive(Debug, PartialEq)]
enum OrderExample {
    /// The code places no order.
    NoOrder,
    /// It places orders and carries the markers.
    Marked,
    /// It places orders, only on the offline broker: no account can be touched.
    BrokerOnly,
    /// It places orders without the markers.
    Unmarked,
}

fn is_ident_char(ch: char) -> bool {
    ch.is_alphanumeric() || ch == '_'
}

/// The code of a Rust source with its comments (`//` to the end of the line, nested `/* */`), string literals
/// (plain, byte and raw: each becomes `""`), char literals and attributes (`#[...]`, `#![...]`) taken out.
fn strip_code(text: &str) -> String {
    let c: Vec<char> = text.chars().collect();
    let at = |k: usize| c.get(k).copied();
    let mut out = String::with_capacity(text.len());
    let mut i = 0;
    while i < c.len() {
        let ch = c[i];
        let prev_ident = i > 0 && is_ident_char(c[i - 1]);
        if ch == '/' && at(i + 1) == Some('/') {
            while i < c.len() && c[i] != '\n' {
                i += 1;
            }
            out.push(' ');
        } else if ch == '/' && at(i + 1) == Some('*') {
            let mut depth = 0;
            while i < c.len() {
                if c[i] == '/' && at(i + 1) == Some('*') {
                    depth += 1;
                    i += 2;
                } else if c[i] == '*' && at(i + 1) == Some('/') {
                    depth -= 1;
                    i += 2;
                    if depth == 0 {
                        break;
                    }
                } else {
                    i += 1;
                }
            }
            out.push(' ');
        } else if ch == '"' {
            i += 1;
            while i < c.len() && c[i] != '"' {
                i += if c[i] == '\\' { 2 } else { 1 };
            }
            i += 1;
            out.push_str("\"\"");
        } else if let Some(end) = raw_string_end(&c, i).filter(|_| !prev_ident) {
            i = end;
            out.push_str("\"\"");
        } else if ch == '\'' && at(i + 1) == Some('\\') {
            i += 3;
            while i < c.len() && c[i] != '\'' {
                i += 1;
            }
            i += 1;
            out.push_str("' '");
        } else if ch == '\'' && at(i + 2) == Some('\'') {
            i += 3;
            out.push_str("' '");
        } else {
            // A lifetime's quote, or any other character.
            out.push(ch);
            i += 1;
        }
    }
    strip_attributes(&out)
}

/// When a raw string (`r"…"`, `r#"…"#`, `br"…"`) starts at `i`, the index just after it.
fn raw_string_end(c: &[char], i: usize) -> Option<usize> {
    let at = |k: usize| c.get(k).copied();
    let mut j = match (at(i), at(i + 1)) {
        (Some('r'), _) => i + 1,
        (Some('b'), Some('r')) => i + 2,
        _ => return None,
    };
    let mut hashes = 0;
    while at(j) == Some('#') {
        hashes += 1;
        j += 1;
    }
    if at(j) != Some('"') {
        return None;
    }
    j += 1;
    while j < c.len() {
        if c[j] == '"' && (1..=hashes).all(|h| at(j + h) == Some('#')) {
            return Some(j + 1 + hashes);
        }
        j += 1;
    }
    Some(c.len())
}

/// `code` without its attributes; strings are already gone, so the brackets balance.
fn strip_attributes(code: &str) -> String {
    let c: Vec<char> = code.chars().collect();
    let mut out = String::with_capacity(code.len());
    let mut i = 0;
    while i < c.len() {
        let open = if c[i] == '#' && c.get(i + 1) == Some(&'[') {
            Some(i + 1)
        } else if c[i] == '#' && c.get(i + 1) == Some(&'!') && c.get(i + 2) == Some(&'[') {
            Some(i + 2)
        } else {
            None
        };
        let Some(open) = open else {
            out.push(c[i]);
            i += 1;
            continue;
        };
        let mut depth = 0;
        i = open;
        while i < c.len() {
            match c[i] {
                '[' => depth += 1,
                ']' => depth -= 1,
                _ => {}
            }
            i += 1;
            if depth == 0 {
                break;
            }
        }
        out.push(' ');
    }
    out
}

/// The code's tokens that matter here: identifiers, `::` and single punctuation characters.
fn tokens(code: &str) -> Vec<String> {
    let c: Vec<char> = code.chars().collect();
    let mut out = Vec::new();
    let mut i = 0;
    while i < c.len() {
        if is_ident_char(c[i]) {
            let s = i;
            while i < c.len() && is_ident_char(c[i]) {
                i += 1;
            }
            out.push(c[s..i].iter().collect());
        } else if c[i] == ':' && c.get(i + 1) == Some(&':') {
            out.push("::".to_owned());
            i += 2;
        } else {
            if !c[i].is_whitespace() {
                out.push(c[i].to_string());
            }
            i += 1;
        }
    }
    out
}

/// Expands one `use` tree (its tokens from after `use` up to `;`) into `(path, alias)` pairs.
fn use_paths(
    toks: &[String],
    pos: &mut usize,
    prefix: &[String],
    out: &mut Vec<(String, Option<String>)>,
) {
    let mut path = prefix.to_vec();
    while let Some(t) = toks.get(*pos) {
        match t.as_str() {
            "::" => *pos += 1,
            "{" => {
                *pos += 1;
                while toks.get(*pos).is_some_and(|t| t != "}") {
                    use_paths(toks, pos, &path, out);
                    if toks.get(*pos).is_some_and(|t| t == ",") {
                        *pos += 1;
                    }
                }
                *pos += 1;
                return;
            }
            "," | "}" => break,
            "as" => {
                let alias = toks.get(*pos + 1).cloned();
                *pos += 2;
                out.push((path.join("::"), alias));
                return;
            }
            seg => {
                path.push(seg.to_owned());
                *pos += 1;
            }
        }
    }
    out.push((path.join("::"), None));
}

/// Calls the exemption knows to be harmless: value constructors that cannot hold a client.
const HARMLESS_CALLS: [&str; 7] = [
    "Ok",
    "Err",
    "Some",
    "String::new",
    "Instrument::new",
    "PlaceOrderParams::new",
    "OrderStatus::Unknown",
];

/// Every call in `toks` that is not a method call, a macro or a definition, as its path (`examples::client`).
fn path_calls(toks: &[String]) -> Vec<String> {
    const NOT_CALLS: [&str; 16] = [
        "if", "while", "match", "return", "in", "for", "let", "mut", "as", "move", "impl", "dyn",
        "where", "loop", "else", "ref",
    ];
    let mut calls = Vec::new();
    for (i, t) in toks.iter().enumerate() {
        if t != "(" || i == 0 {
            continue;
        }
        // Back over a turbofish (`f::<T>(`).
        let mut end = i - 1;
        if toks[end] == ">" && end >= 1 && (toks[end - 1] == "-" || toks[end - 1] == "=") {
            continue; // `-> (` or `=> (`
        }
        if toks[end] == ">" {
            let mut depth = 0;
            loop {
                match toks[end].as_str() {
                    ">" => depth += 1,
                    "<" => depth -= 1,
                    _ => {}
                }
                if depth == 0 || end == 0 {
                    break;
                }
                end -= 1;
            }
            if end < 2 || toks[end - 1] != "::" {
                calls.push("<unknown>".to_owned());
                continue;
            }
            end -= 2;
        }
        if !toks[end].chars().all(is_ident_char) {
            continue; // a macro (`!`), a closure or tuple, a call on an expression
        }
        let mut start = end;
        while start >= 2 && toks[start - 1] == "::" && toks[start - 2].chars().all(is_ident_char) {
            start -= 2;
        }
        if start >= 1 && toks[start - 1] == "::" {
            start -= 1; // a leading `::`
        }
        let before = start.checked_sub(1).map(|b| toks[b].as_str());
        if matches!(before, Some(".") | Some("fn"))
            || (start == end && NOT_CALLS.contains(&toks[end].as_str()))
        {
            continue;
        }
        calls.push(toks[start..=end].concat());
    }
    calls
}

/// Classifies an example's source. Only code counts: comments, strings and attributes are taken out first. An
/// example is `BrokerOnly` when its code imports `OfflineBroker` from `tradesmart::testing` (grouped or not), calls
/// `OfflineBroker::start(`, builds no client of its own (`from_env`, `::new` on `AsyncTradeSmart` or `TradeSmart` or an
/// alias of either) and calls nothing it does not know: only the broker's own functions, the file's own functions and
/// [`HARMLESS_CALLS`]. A helper such as `examples::client()` may return a client, so it is never exempt.
fn order_example_check(text: &str, writes: &[&str]) -> OrderExample {
    let code = strip_code(text);
    if !writes.iter().any(|w| code.contains(w)) {
        return OrderExample::NoOrder;
    }
    if text.contains("TEST ACCOUNT ONLY") && text.contains("--place") {
        return OrderExample::Marked;
    }
    let toks = tokens(&code);
    let mut imports = Vec::new();
    let mut client_types = vec!["AsyncTradeSmart".to_owned(), "TradeSmart".to_owned()];
    let mut local_fns = Vec::new();
    for (i, t) in toks.iter().enumerate() {
        let next = toks.get(i + 1).cloned().unwrap_or_default();
        match t.as_str() {
            "use" => {
                let end = toks[i..]
                    .iter()
                    .position(|t| t == ";")
                    .map_or(toks.len(), |p| i + p);
                let mut pos = 0;
                use_paths(&toks[i + 1..end], &mut pos, &[], &mut imports);
            }
            "type" if toks.get(i + 2).is_some_and(|t| t == "=") => {
                let end = toks[i..]
                    .iter()
                    .position(|t| t == ";")
                    .map_or(toks.len(), |p| i + p);
                if toks[..end]
                    .last()
                    .is_some_and(|l| client_types[..2].contains(l))
                {
                    client_types.push(next);
                }
            }
            "fn" => local_fns.push(next),
            _ => {}
        }
    }
    for (path, alias) in &imports {
        let last = path.rsplit("::").next().unwrap_or_default();
        if last == "AsyncTradeSmart" || last == "TradeSmart" {
            client_types.extend(alias.iter().cloned());
        }
    }
    let imports_broker = imports
        .iter()
        .any(|(path, _)| path.trim_start_matches("::") == "tradesmart::testing::OfflineBroker");
    let calls: Vec<String> = path_calls(&toks)
        .into_iter()
        .map(|c| {
            let mut c = c.as_str().trim_start_matches("::");
            for prefix in [
                "self::",
                "super::",
                "crate::",
                "tradesmart::testing::",
                "tradesmart::",
            ] {
                while let Some(rest) = c.strip_prefix(prefix) {
                    c = rest;
                }
            }
            c.to_owned()
        })
        .collect();
    let starts_broker = calls.iter().any(|c| c == "OfflineBroker::start");
    let own_client = toks.iter().any(|t| t == "from_env")
        || calls
            .iter()
            .any(|c| client_types.iter().any(|t| c == &format!("{t}::new")));
    let unknown_call = calls.iter().any(|c| {
        !(c.starts_with("OfflineBroker::")
            || local_fns.contains(c)
            || HARMLESS_CALLS.contains(&c.as_str()))
    });
    if imports_broker && starts_broker && !own_client && !unknown_call {
        return OrderExample::BrokerOnly;
    }
    OrderExample::Unmarked
}

/// A genuine broker-only example: the broker imported and started, its client used, nothing else called.
const BROKER: &str = "use tradesmart::testing::OfflineBroker;\n\
    let broker = OfflineBroker::start(None).await?;\n\
    let c = broker.client()?;\n\
    c.place_order(p).await?;\n";

fn check(text: &str) -> OrderExample {
    order_example_check(text, &["place_order("])
}

#[test]
fn the_order_example_check_marks_and_exempts() {
    let real = "let c = AsyncTradeSmart::from_env(cfg)?;\nc.place_order(p).await?;\n";
    assert_eq!(check(real), OrderExample::Unmarked);
    let marked = format!("// TEST ACCOUNT ONLY, pass --place\n{real}");
    assert_eq!(check(&marked), OrderExample::Marked);
    assert_eq!(check(BROKER), OrderExample::BrokerOnly);
    assert_eq!(check("fn main() {}"), OrderExample::NoOrder);
    // An order call named only in a comment or a string places nothing.
    assert_eq!(
        check("// c.place_order(p)\n/* c.place_order(p) */ let s = \"place_order(\";\n"),
        OrderExample::NoOrder
    );
}

#[test]
fn the_order_example_check_exempts_a_grouped_broker_import() {
    let grouped = "use tradesmart::testing::{Instrument, OfflineBroker};\n\
        let broker = OfflineBroker::start(None).await?;\n\
        broker.add_instrument(Instrument::new(\"NSE\", \"3045\", \"SBIN-EQ\"))?;\n\
        let c = broker.client()?;\n\
        c.place_order(p).await?;\n";
    assert_eq!(check(grouped), OrderExample::BrokerOnly);
    let nested = BROKER.replace(
        "use tradesmart::testing::OfflineBroker;",
        "use tradesmart::{\n    Exchange,\n    testing::{OfflineBroker, Instrument},\n};",
    );
    assert_eq!(check(&nested), OrderExample::BrokerOnly);
    // Char literals and raw strings do not open a string that would hide the code after them.
    let literals =
        format!("let q = '\"'; let r = r#\"a \" b\"#; let l: &'static str = \"\";\n{BROKER}");
    assert_eq!(check(&literals), OrderExample::BrokerOnly);
}

#[test]
fn the_order_example_check_needs_both_the_import_and_the_start() {
    let no_start = BROKER.replace("OfflineBroker::start(None)", "make()");
    assert_eq!(check(&no_start), OrderExample::Unmarked);
    let no_import = BROKER.replace("use tradesmart::testing::OfflineBroker;", "");
    assert_eq!(check(&no_import), OrderExample::Unmarked);
    let other_import = BROKER.replace("testing::OfflineBroker", "testing::Instrument");
    assert_eq!(check(&other_import), OrderExample::Unmarked);
}

#[test]
fn the_order_example_check_ignores_the_broker_in_comments_and_strings() {
    // The reviewer's three cases.
    let trailing = "use tradesmart::AsyncTradeSmart as Api;\n\
        let c = Api::new(id, opts)?; // tradesmart::testing::OfflineBroker\n\
        c.place_order(p).await?;\n";
    assert_eq!(check(trailing), OrderExample::Unmarked);
    let block = "/* tradesmart::testing::OfflineBroker */\n\
        let c = examples::client()?;\n\
        c.place_order(p).await?;\n";
    assert_eq!(check(block), OrderExample::Unmarked);
    let string = "let s = \"tradesmart::testing::OfflineBroker\";\n\
        c.place_order(p).await?;\n";
    assert_eq!(check(string), OrderExample::Unmarked);
    // Only the stripping keeps these from passing: no own client, no unknown call.
    let trailing_only = "let a = 1; // use tradesmart::testing::OfflineBroker;\n\
        let b = 2; // OfflineBroker::start(None)\n\
        let c = broker.client()?;\n\
        c.place_order(p).await?;\n";
    assert_eq!(check(trailing_only), OrderExample::Unmarked);
    let block_only = "/* use tradesmart::testing::OfflineBroker;\n\
        /* nested */ let broker = OfflineBroker::start(None).await?; */\n\
        let c = broker.client()?;\n\
        c.place_order(p).await?;\n";
    assert_eq!(check(block_only), OrderExample::Unmarked);
    let string_only = "let s = \"use tradesmart::testing::OfflineBroker; OfflineBroker::start(\";\n\
        let r = r#\"use tradesmart::testing::OfflineBroker;\"#;\n\
        let c = broker.client()?;\n\
        c.place_order(p).await?;\n";
    assert_eq!(check(string_only), OrderExample::Unmarked);
}

#[test]
fn the_order_example_check_refuses_a_broker_example_with_a_client_of_its_own() {
    for extra in [
        "let d = AsyncTradeSmart::from_env(cfg)?;\n",
        "let d = TradeSmart::from_env(cfg)?;\n",
        "let d = AsyncTradeSmart::new(id, opts)?;\n",
        "let d = tradesmart::TradeSmart::new(id, opts)?;\n",
        "use tradesmart::AsyncTradeSmart as Api;\nlet d = Api::new(id, opts)?;\n",
        "use tradesmart::{Exchange, TradeSmart as Sync};\nlet d = Sync::new(id, opts)?;\n",
        "type Api = tradesmart::AsyncTradeSmart;\nlet d = Api::new(id, opts)?;\n",
        // A helper that returns a client, or any call the check does not know.
        "let d = examples::client()?;\n",
        "let d = client()?;\n",
        "let d = Builder::default();\n",
    ] {
        let text = format!("{BROKER}{extra}");
        assert_eq!(check(&text), OrderExample::Unmarked, "{extra}");
    }
    // Calls to functions the file defines itself are scanned in place, so they are allowed.
    let local = format!("async fn run() {{\n{BROKER}}}\nfn main() {{ run(); super::run(); }}\n");
    assert_eq!(check(&local), OrderExample::BrokerOnly);
}

#[test]
fn every_example_that_places_an_order_is_marked_for_a_test_account() {
    let dir = workspace_root().join("examples/src/bin");
    let writes = [
        "place_order(",
        "place_sliced_order(",
        "place_gtt(",
        "place_oco(",
    ];
    let mut checked = 0;
    let mut bad = Vec::new();
    let mut broker_only = Vec::new();
    for entry in fs::read_dir(&dir).unwrap() {
        let path = entry.unwrap().path();
        let text = fs::read_to_string(&path).unwrap();
        match order_example_check(&text, &writes) {
            OrderExample::NoOrder => {}
            OrderExample::BrokerOnly => broker_only.push(relative(&path)),
            OrderExample::Marked => checked += 1,
            OrderExample::Unmarked => {
                checked += 1;
                bad.push(relative(&path));
            }
        }
    }
    assert!(checked >= 4, "only {checked} order-placing examples found");
    assert_eq!(
        broker_only.len(),
        1,
        "only the offline broker example is exempt: {broker_only:?}"
    );
    assert!(broker_only[0].ends_with("offline_broker.rs"));
    assert!(
        bad.is_empty(),
        "unmarked order examples (need TEST ACCOUNT ONLY and --place): {bad:?}"
    );
}

/// Each example that sends orders to TradeSmart says how to run it in the sandbox and prints the environment before
/// it places anything.
#[test]
fn the_order_examples_name_the_sandbox_and_print_the_environment() {
    let dir = workspace_root().join("examples/src/bin");
    for (name, place) in [
        ("place_and_cancel.rs", "client.place_order("),
        ("gtt.rs", "client.place_gtt("),
        ("oco.rs", "client.place_oco("),
        ("sliced_order.rs", "client.place_sliced_order("),
    ] {
        let text = fs::read_to_string(dir.join(name)).unwrap();
        assert!(
            text.contains("TRADESMART_ENVIRONMENT=sandbox"),
            "{name}: no word on the sandbox"
        );
        assert!(
            text.contains("docs/guide/sandbox.md"),
            "{name}: does not link the sandbox guide"
        );
        let shown = text.find("\"environment: {} (REST {})\"");
        let placed = text.find(place).unwrap();
        assert!(
            shown.is_some_and(|at| at < placed),
            "{name}: does not print the environment before placing"
        );
    }
}

#[test]
fn every_listed_example_exists() {
    let dir = workspace_root().join("examples/src/bin");
    for name in [
        "login",
        "account",
        "place_and_cancel",
        "stream_handlers",
        "stream_messages",
        "live_option_chain",
        "sliced_order",
        "gtt",
        "oco",
        "graceful_shutdown",
        "several_accounts",
        "blocking",
        "greeks",
        "analytics",
        "offline_broker",
    ] {
        assert!(
            dir.join(format!("{name}.rs")).is_file(),
            "missing example {name}"
        );
    }
}

#[test]
fn the_graceful_shutdown_example_uses_the_runtimes_signal_support() {
    let text =
        fs::read_to_string(workspace_root().join("examples/src/bin/graceful_shutdown.rs")).unwrap();
    assert!(text.contains("tokio::signal::ctrl_c"));
}

/// The latency page reports this SDK's own measurements only: no other SDK's figures (they were measured by a
/// different harness, and a comparison does not belong on a public page).
/// Whether `text` names another SDK's language together with a figure or as an SDK: a language name (`Go`, `Python`,
/// `Java`, `JavaScript`, `.NET`, `Node`) as a word of its own, followed by `SDK` or `client`, or by a digit within a
/// few characters. The bare word (`Go to the page`, `going`, `Google`) is not flagged.
fn names_another_sdk(text: &str) -> bool {
    const LANGUAGES: [&str; 6] = ["go", "python", "java", "javascript", ".net", "node"];
    let lower = text.to_ascii_lowercase();
    let bytes = lower.as_bytes();
    for language in LANGUAGES {
        let mut from = 0;
        while let Some(at) = lower[from..].find(language) {
            let start = from + at;
            let end = start + language.len();
            from = start + 1;
            let before = start == 0 || !is_word_byte(bytes[start - 1]);
            let after = end == bytes.len() || !is_word_byte(bytes[end]);
            if !(before && after) {
                continue;
            }
            let rest = &lower[end..];
            let next_word: String = rest
                .trim_start_matches(' ')
                .chars()
                .take_while(char::is_ascii_alphanumeric)
                .collect();
            let window = rest.chars().take(6);
            if next_word == "sdk"
                || next_word == "client"
                || window.into_iter().any(|c| c.is_ascii_digit())
            {
                return true;
            }
        }
    }
    false
}

#[test]
fn the_other_sdk_guard_flags_what_it_should_and_nothing_else() {
    for flagged in [
        "the Go SDK gave 24 µs",
        "Go: 24.0",
        "Python 539 µs",
        "the Java client: 40 µs",
        "JavaScript 12 µs",
        ".NET 30 µs",
        "Node 15 µs",
    ] {
        assert!(names_another_sdk(flagged), "not flagged: {flagged}");
    }
    for fine in [
        "Go to the Configuration page",
        "a good tokio runtime",
        "going",
        "Google",
    ] {
        assert!(!names_another_sdk(fine), "flagged: {fine}");
    }
}

/// The latency page reports this SDK's own measurements only: no other SDK's figures (they were measured by a
/// different harness, and a comparison does not belong on a public page).
#[test]
fn the_latency_page_quotes_no_other_sdks_figures() {
    let text = fs::read_to_string(workspace_root().join("docs/guide/latency.md")).unwrap();
    assert!(!names_another_sdk(&text), "latency.md names another SDK");
    assert!(!has_word(&text, "python"), "latency.md names Python");
}

/// Whether a file name is scratch output (a saved gate log or a `.log` file): such a file never belongs in the tree.
fn is_scratch_log(name: &str) -> bool {
    let name = name.to_ascii_lowercase();
    (name.contains("gate") && name.ends_with(".txt"))
        || (name.starts_with("g-") && name.ends_with(".txt"))
        || name.ends_with(".log")
}

#[test]
fn the_scratch_log_guard_flags_what_it_should_and_nothing_else() {
    for flagged in [
        "t22gate.txt",
        "g-cover.txt",
        "gate-output.txt",
        "run.log",
        "BUILD.LOG",
    ] {
        assert!(is_scratch_log(flagged), "not flagged: {flagged}");
    }
    for fine in [
        "instructions.txt",
        "README.md",
        "NOTICE",
        "logging.md",
        "log.rs",
        "g.txt",
    ] {
        assert!(!is_scratch_log(fine), "flagged: {fine}");
    }
}

/// A saved gate log is scratch output, never part of the tree: no file named like one, tracked or not, under the
/// workspace (keep logs outside the repository, or in files that are never added). Every file in the tree, which
/// includes every tracked one, must pass the guard.
#[test]
fn no_gate_log_sits_under_the_workspace() {
    let mut files = Vec::new();
    walk(&workspace_root(), &mut files);
    let logs: Vec<String> = files
        .iter()
        .filter(|p| {
            p.file_name()
                .is_some_and(|n| is_scratch_log(&n.to_string_lossy()))
        })
        .map(|p| relative(p))
        .collect();
    assert!(logs.is_empty(), "scratch logs in the tree: {logs:?}");
}

#[test]
fn the_latency_page_states_its_method_and_limits() {
    let text = fs::read_to_string(workspace_root().join("docs/guide/latency.md")).unwrap();
    for must in [
        "rate_limit_mode",
        "keepalive_expiry",
        "messages()",
        "current_thread",
        "RateLimitMode::Raise",
        "instruction",
        "milliseconds",
        // A pooled connection is replaced at this age: the next call, an order included, pays a new handshake.
        "10 minutes",
        "not_sent",
    ] {
        assert!(text.contains(must), "latency.md does not mention {must}");
    }
    let pool = fs::read_to_string(workspace_root().join("tradesmart/src/net/pool.rs")).unwrap();
    assert!(
        pool.contains("const MAX_LIFETIME: Duration = Duration::from_secs(10 * 60);"),
        "the connection lifetime changed: update docs/guide/latency.md and this test"
    );
}

/// The logging page lists the DEBUG lines the code writes: the response line's `stat` word and the script master's
/// download, not-modified and cache-hit lines.
#[test]
fn the_logging_page_lists_the_debug_lines_the_code_writes() {
    let logging = fs::read_to_string(workspace_root().join("docs/guide/logging.md")).unwrap();
    let engine =
        fs::read_to_string(workspace_root().join("tradesmart/src/client/engine.rs")).unwrap();
    let download =
        fs::read_to_string(workspace_root().join("tradesmart/src/instruments/download.rs"))
            .unwrap();
    let instruments =
        fs::read_to_string(workspace_root().join("tradesmart/src/instruments/mod.rs")).unwrap();
    assert!(
        engine.contains(r#"-> HTTP {} stat=\"{stat}\""#),
        "the response line changed"
    );
    assert!(
        logging.contains(r#"`POST /PlaceOrder -> HTTP 200 stat="Ok"`"#),
        "docs/guide/logging.md does not show the response line as the SDK writes it"
    );
    for (source, line, shown) in [
        (
            &download,
            "script master {} downloaded and saved",
            "`script master NFO_symbols.txt downloaded and saved`",
        ),
        (
            &download,
            "script master {} not modified; the saved file is kept",
            "`script master NFO_symbols.txt not modified; the saved file is kept`",
        ),
        (
            &instruments,
            "script master {code}_symbols.txt is current; nothing downloaded",
            "`script master NFO_symbols.txt is current; nothing downloaded`",
        ),
    ] {
        assert!(source.contains(line), "the line {line:?} changed");
        assert!(
            logging.contains(shown),
            "docs/guide/logging.md does not show {shown}"
        );
    }
}

/// The process ids an internal plan uses (design sections, task numbers, amendments, rulings, review labels), in pieces
/// so that this file does not hold them itself.
fn process_phrases() -> Vec<String> {
    vec![
        ["design ", "§"].concat(),
        ["design ", "R"].concat(),
        ["R-", "P2-"].concat(),
        ["amended ", "20"].concat(),
        ["fix ", "round"].concat(),
        ["Fix ", "round"].concat(),
        ["Review ", "Focus"].concat(),
    ]
}

/// The first process id in `line`: a phrase above, `Task <digit>` / `Tasks <digit>`, or an open-item id (`F` and two
/// digits as a word, such as an item number of a review list).
fn process_id(line: &str) -> Option<String> {
    if let Some(p) = process_phrases()
        .into_iter()
        .find(|p| line.contains(p.as_str()))
    {
        return Some(p);
    }
    let bytes = line.as_bytes();
    for prefix in [["Tas", "k "].concat(), ["Tas", "ks "].concat()] {
        let mut from = 0;
        while let Some(at) = line[from..].find(&prefix) {
            let next = from + at + prefix.len();
            if bytes.get(next).is_some_and(u8::is_ascii_digit) {
                return Some(prefix.trim_end().to_owned());
            }
            from = next;
        }
    }
    // The word review, then M or I and a digit: a finding of a review.
    for prefix in [["review ", "M"].concat(), ["review ", "I"].concat()] {
        let mut from = 0;
        while let Some(at) = line[from..].find(&prefix) {
            let next = from + at + prefix.len();
            if bytes.get(next).is_some_and(u8::is_ascii_digit) {
                return Some(prefix);
            }
            from = next;
        }
    }
    // The word for a decision record, followed by a space or punctuation (as an id, at a comma, before a parenthesis).
    // Plain English use would be caught too; the tree has none.
    let decision_word = [" rul", "ing"].concat();
    let mut from = 0;
    while let Some(at) = line[from..].find(&decision_word) {
        let next = from + at + decision_word.len();
        if bytes
            .get(next)
            .is_none_or(|c| matches!(c, b' ' | b',' | b'.' | b';' | b':' | b')'))
        {
            return Some(decision_word.trim_start().to_owned());
        }
        from = next;
    }
    for (i, &b) in bytes.iter().enumerate() {
        let word_start = i == 0 || !is_word_byte(bytes[i - 1]);
        // T, digits (and an optional b), a space, M and a digit: a task's numbered finding.
        if word_start && b == b'T' {
            let digits = bytes[i + 1..]
                .iter()
                .take_while(|c| c.is_ascii_digit())
                .count();
            let mut j = i + 1 + digits;
            if bytes.get(j) == Some(&b'b') {
                j += 1;
            }
            if digits > 0
                && bytes.get(j) == Some(&b' ')
                && bytes.get(j + 1) == Some(&b'M')
                && bytes.get(j + 2).is_some_and(u8::is_ascii_digit)
            {
                return Some(line[i..j + 3].to_owned());
            }
        }
        let id = b == b'F'
            && bytes.get(i + 1).is_some_and(u8::is_ascii_digit)
            && bytes.get(i + 2).is_some_and(u8::is_ascii_digit)
            && bytes.get(i + 3).is_none_or(|&c| !is_word_byte(c));
        if word_start && id {
            return Some(line[i..i + 3].to_owned());
        }
    }
    None
}

#[test]
fn the_process_id_check_finds_what_it_should_and_nothing_else() {
    for bad in [
        ["see design ", "§7.5"].concat(),
        ["(design ", "R7.1)"].concat(),
        ["since Tas", "k 23"].concat(),
        ["Tas", "ks 12 and 13"].concat(),
        ["as amended ", "2026-12-08"].concat(),
        ["owner rul", "ing X1"].concat(),
        ["slots F", "35 a"].concat(),
        ["fix ", "round 1"].concat(),
        ["Review ", "Focus 2"].concat(),
        ["(review ", "M4)"].concat(),
        ["(review ", "I2)"].concat(),
        ["deferred T", "5 M3"].concat(),
        ["T1", "9 M4 says"].concat(),
        ["T1", "6b M2"].concat(),
        ["the rul", "ing, then"].concat(),
        ["per the rul", "ing."].concat(),
        ["(owner rul", "ing)"].concat(),
    ] {
        assert!(process_id(&bad).is_some(), "{bad}");
    }
    for good in [
        "contract §9.9",
        "a Task runs",
        "0xF35A",
        "F1 key",
        "AF35",
        "the design of the API",
        "2026-11-10T09:15:00+05:30",
        "T1 key",
        "PT5 M3",
        "T5 Mx",
        "rulings and overruling",
        "review Mode",
    ] {
        assert_eq!(process_id(good), None, "{good}");
    }
}

/// Public files cite only the public contract (`specifications/`, by section) or say it in plain words: no design
/// section, task number, amendment date, decision record, review label or open-item id of an internal plan.
#[test]
fn no_file_names_an_internal_process_id() {
    let mut bad = Vec::new();
    for (path, text) in text_files() {
        let name = relative(&path);
        if name == "Cargo.lock" {
            continue; // checksums only
        }
        for (n, line) in text.lines().enumerate() {
            if let Some(id) = process_id(line) {
                bad.push(format!("{name}:{}: {id}", n + 1));
            }
        }
    }
    assert!(bad.is_empty(), "internal process ids: {bad:#?}");
}

/// The tokio features of the install line (`cargo add tokio --features a,b,c`) of `page`, sorted.
fn install_line_features(page: &str) -> Vec<String> {
    let text = fs::read_to_string(workspace_root().join(page)).unwrap();
    let line = text
        .lines()
        .find(|l| l.starts_with("cargo add tokio --features "))
        .unwrap_or_else(|| panic!("{page} has no tokio install line"));
    let mut features: Vec<String> = line["cargo add tokio --features ".len()..]
        .split_whitespace()
        .next()
        .unwrap()
        .split(',')
        .map(str::to_owned)
        .collect();
    features.sort();
    features
}

/// The `examples` crate builds the guide's programs with exactly the tokio features the install line tells a user to
/// add, so a program that needs more fails here, not in a user's build.
#[test]
fn the_examples_use_exactly_the_documented_tokio_features() {
    let manifest: toml::Table = fs::read_to_string(workspace_root().join("examples/Cargo.toml"))
        .unwrap()
        .parse()
        .unwrap();
    let mut features: Vec<String> = manifest["dependencies"]["tokio"]["features"]
        .as_array()
        .unwrap()
        .iter()
        .map(|f| f.as_str().unwrap().to_owned())
        .collect();
    features.sort();
    for page in ["tradesmart/README.md", "docs/guide/getting-started.md"] {
        assert_eq!(install_line_features(page), features, "{page}");
    }
}

/// The WebSocket library logs every frame at TRACE through `log`, the connect frame's access token included: the
/// logging page, the crate page and the getting-started page must keep saying so and keep showing the filter that
/// turns it off.
#[test]
fn the_logging_page_and_the_crate_page_keep_the_websocket_trace_warning() {
    for page in [
        "docs/guide/logging.md",
        "tradesmart/README.md",
        "docs/guide/getting-started.md",
    ] {
        let text = fs::read_to_string(workspace_root().join(page)).unwrap();
        for needle in [
            "tungstenite",
            "every frame at TRACE",
            "access token",
            "tungstenite=off,tokio_tungstenite=off",
            "tradesmart*",
        ] {
            assert!(text.contains(needle), "{page} no longer says {needle:?}");
        }
    }
    // The run-time warning the logging page quotes is the one the stream logs.
    let logging = fs::read_to_string(workspace_root().join("docs/guide/logging.md")).unwrap();
    let source =
        fs::read_to_string(workspace_root().join("tradesmart/src/stream/wire_trace.rs")).unwrap();
    let quoted = "the WebSocket library logs every frame at TRACE, including the connect frame with the access \
                  token; turn the targets tungstenite and tokio_tungstenite off";
    assert!(
        logging
            .split_whitespace()
            .collect::<Vec<_>>()
            .join(" ")
            .contains(quoted),
        "docs/guide/logging.md does not quote the warning"
    );
    let constant = source
        .split_once("pub(crate) const WARNING: &str = \"")
        .and_then(|(_, rest)| rest.split_once("\";"))
        .map(|(text, _)| text.replace("\\\n", ""))
        .expect("the WARNING constant");
    assert_eq!(constant, quoted);
}

/// The logging page's example outcome line has the key and shape the SDK writes (`src/client/outcome.rs`, whose own
/// tests pin the logged text `PlaceOrder accepted order_id=<id> in <n> ms`).
#[test]
fn the_logging_pages_outcome_line_matches_the_code() {
    let logging = fs::read_to_string(workspace_root().join("docs/guide/logging.md")).unwrap();
    let outcome =
        fs::read_to_string(workspace_root().join("tradesmart/src/client/outcome.rs")).unwrap();
    assert!(
        outcome.contains(r#""{endpoint} {word} {}={} in {} ms""#),
        "the outcome line's format changed: update docs/guide/logging.md and this test"
    );
    assert!(
        outcome.contains(r#""order_id""#),
        "the outcome line's id key changed"
    );
    assert!(
        logging.contains("`PlaceOrder accepted order_id=<id> in 38 ms`"),
        "docs/guide/logging.md does not show the outcome line as the SDK writes it"
    );
    assert!(
        !logging.contains("norenordno=<id>"),
        "docs/guide/logging.md shows the wire key instead of order_id"
    );
}
