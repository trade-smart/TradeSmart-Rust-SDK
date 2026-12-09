//! The login command through its public entry point, `tradesmart::cli::run` (feature `cli`), over loopback only: the
//! paths that never reach TradeSmart (usage errors, `token-path`, `logout`, a busy port, an interrupt, a call from
//! inside a runtime). Synthetic values only; every file lives in a temporary folder given with `--token-file`.
#![allow(
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::panic,
    clippy::indexing_slicing
)]

use std::ffi::OsString;
use std::io::{BufReader, Cursor, Read};
use std::net::TcpListener;
use std::time::Duration;

use tradesmart::cli::{Interrupt, run};

// The library's own rule for a test that cannot run here (it fails instead under TRADESMART_TESTS_MUST_RUN=1).
#[path = "../src/testsupport/cannot_run.rs"]
mod cannot_run;
use cannot_run::cannot_run;

struct Ran {
    code: i32,
    out: String,
    err: String,
}

fn run_cli(args: &[&str], stdin: &mut dyn std::io::BufRead, interrupt: &Interrupt) -> Ran {
    let mut out = Vec::new();
    let mut err = Vec::new();
    let code = run(
        args.iter().map(OsString::from).collect(),
        stdin,
        &mut out,
        &mut err,
        interrupt,
    );
    Ran {
        code,
        out: String::from_utf8(out).unwrap(),
        err: String::from_utf8(err).unwrap(),
    }
}

fn run_text(args: &[&str], input: &str) -> Ran {
    run_cli(
        args,
        &mut Cursor::new(input.as_bytes().to_vec()),
        &Interrupt::new(),
    )
}

/// Whether this process has login settings of its own in the environment; the login cases then do not run, so a
/// developer's real keys are never read.
fn has_login_settings() -> bool {
    [
        "TRADESMART_CLIENT_ID",
        "TRADESMART_APP_KEY",
        "TRADESMART_SECRET_KEY",
    ]
    .iter()
    .any(|name| std::env::var_os(name).is_some())
}

#[test]
fn token_path_prints_the_given_file_made_absolute() {
    let dir = tempfile::tempdir().unwrap();
    let file = dir.path().join("sub").join("..").join("token.json");
    let ran = run_text(&["token-path", "--token-file", file.to_str().unwrap()], "");
    assert_eq!(ran.code, 0, "{}", ran.err);
    assert_eq!(
        ran.out,
        format!("{}\n", dir.path().join("token.json").display())
    );
}

#[test]
fn an_ipv6_listen_host_is_a_usage_error() {
    let ran = run_text(&["login", "--listen-host", "::1"], "");
    assert_eq!(ran.code, 2);
    assert!(
        ran.err.contains("accepts IPv4 addresses only"),
        "{}",
        ran.err
    );
}

#[test]
fn logout_of_a_missing_login_succeeds() {
    let dir = tempfile::tempdir().unwrap();
    let file = dir.path().join("token.json");
    let ran = run_text(
        &[
            "logout",
            "--token-file",
            file.to_str().unwrap(),
            "--forget-keys",
        ],
        "",
    );
    assert_eq!(ran.code, 0, "{}", ran.err);
    assert!(ran.out.contains("No saved login at "), "{}", ran.out);
    assert!(ran.out.contains("No saved keys at "), "{}", ran.out);
}

#[test]
fn a_busy_port_asks_for_a_paste_without_a_browser() {
    if has_login_settings() {
        return cannot_run("this process has TRADESMART_* login variables of its own");
    }
    let busy = TcpListener::bind("127.0.0.1:0").unwrap();
    let port = busy.local_addr().unwrap().port().to_string();
    let dir = tempfile::tempdir().unwrap();
    let file = dir.path().join("token.json");
    let ran = run_text(
        &[
            "login",
            "--client-id",
            "SYNTH01",
            "--app-key",
            "synthetic-app-key",
            "--port",
            &port,
            "--token-file",
            file.to_str().unwrap(),
        ],
        "synthetic-secret-key\n",
    );
    assert_eq!(ran.code, 1, "{} {}", ran.out, ran.err);
    assert!(
        ran.err.contains(&format!("Cannot use port {port}: ")),
        "{}",
        ran.err
    );
    assert!(ran.out.contains("Open this URL in a browser and log in:"));
    assert!(ran.out.contains("code or URL: "));
    assert!(
        ran.err
            .contains("No authorisation code received; run `tradesmart login` again."),
        "{}",
        ran.err
    );
    assert!(!ran.out.contains("synthetic-secret-key") && !ran.err.contains("synthetic-secret-key"));
    assert!(!file.exists());
    drop(busy);
}

/// Standard input that has nothing until the interrupt fires.
struct Silent(Interrupt);

impl Read for Silent {
    fn read(&mut self, _: &mut [u8]) -> std::io::Result<usize> {
        while !self.0.is_triggered() {
            std::thread::sleep(Duration::from_millis(5));
        }
        Ok(0)
    }
}

#[test]
fn an_interrupt_at_a_prompt_cancels() {
    if has_login_settings() {
        return cannot_run("this process has TRADESMART_* login variables of its own");
    }
    let dir = tempfile::tempdir().unwrap();
    let file = dir.path().join("token.json");
    let interrupt = Interrupt::new();
    let trigger = {
        let interrupt = interrupt.clone();
        std::thread::spawn(move || {
            std::thread::sleep(Duration::from_millis(100));
            interrupt.trigger();
        })
    };
    let mut stdin = BufReader::new(Silent(interrupt.clone()));
    let ran = run_cli(
        &[
            "login",
            "--client-id",
            "SYNTH01",
            "--app-key",
            "synthetic-app-key",
            "--no-browser",
            "--token-file",
            file.to_str().unwrap(),
        ],
        &mut stdin,
        &interrupt,
    );
    trigger.join().unwrap();
    assert_eq!(ran.code, 1);
    assert!(ran.err.ends_with("Cancelled.\n"), "{}", ran.err);
}

#[test]
fn run_from_inside_a_tokio_runtime_is_refused() {
    let rt = tokio::runtime::Builder::new_current_thread()
        .build()
        .unwrap();
    let ran = rt.block_on(async { run_text(&["token-path"], "") });
    assert_eq!(ran.code, 2);
    assert_eq!(
        ran.err,
        "tradesmart::cli::run must not be called from inside a tokio runtime\n"
    );
}
