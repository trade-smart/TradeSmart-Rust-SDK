//! The login command's tests: every run goes through `run_with` with an isolated environment (an empty temporary
//! folder), a loopback `GenAcsTok` server, a fake browser that delivers the redirect over loopback, and synthetic keys,
//! codes and tokens only.

use std::cell::RefCell;
use std::ffi::OsString;
use std::io::{BufRead, BufReader, Cursor, Read, Write};
use std::net::{TcpListener as StdListener, TcpStream};
use std::path::{Path, PathBuf};
use std::rc::Rc;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

use super::callback::{CallbackServer, host_allowed, not_a_navigation};
use super::login::{command_arg, env_hints, posix_quote, powershell_quote, quoted_arg};
use super::prompt::{NoEcho, extract_code};
use super::*;
use crate::auth::compute_checksum;
use crate::env::Platform;
use crate::secret::Secret;
use crate::signup::signup_url;
use crate::testsupport::{FakeEnv, cannot_run, capture_logs, loopback_url, test_env};
use crate::time_input::IST;
use crate::token::keys::{KEY_FILE_NAME, SavedKeys, read_saved_keys, save_keys};
use crate::token::store::read_token_file;

const CLIENT: &str = "SYNTH01";
const APP_KEY: &str = "synthetic-app-key-0001";
const SECRET_KEY: &str = "synthetic-secret-key-0001";
const CODE: &str = "synthetic-code-0001";
const TOKEN: &str = "synthetic-token-0001";

/// One run of the command: its exit code and what it wrote.
#[derive(Debug)]
struct Ran {
    code: i32,
    out: String,
    err: String,
    /// stdout and stderr in the order they were written.
    both: String,
}

/// One of the command's two outputs: keeps its own bytes and adds them to the shared, ordered record of both.
struct Tee {
    own: Vec<u8>,
    both: Rc<RefCell<Vec<u8>>>,
}

impl Tee {
    fn new(both: &Rc<RefCell<Vec<u8>>>) -> Self {
        Self {
            own: Vec::new(),
            both: Rc::clone(both),
        }
    }
}

impl Write for Tee {
    fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
        self.own.extend_from_slice(buf);
        self.both.borrow_mut().extend_from_slice(buf);
        Ok(buf.len())
    }

    fn flush(&mut self) -> std::io::Result<()> {
        Ok(())
    }
}

impl Ran {
    fn all(&self) -> String {
        format!("{}{}", self.out, self.err)
    }
}

/// A `GenAcsTok` reply naming `uid` (and `actid`).
fn token_reply(uid: &str) -> String {
    format!(
        r#"{{"stat":"Ok","access_token":"{TOKEN}","uid":"{uid}","actid":"{uid}","uname":"Synthetic User"}}"#
    )
}

/// A loopback HTTP server on a plain thread: answers every request with `status` and `body`, one request per
/// connection, and keeps each request body. Stopped and joined on drop.
struct TokenServer {
    url: String,
    bodies: Arc<Mutex<Vec<String>>>,
    stop: Arc<AtomicBool>,
    thread: Option<JoinHandle<()>>,
}

impl TokenServer {
    fn start(status: u16, body: &str) -> Self {
        let listener = StdListener::bind("127.0.0.1:0").unwrap();
        listener.set_nonblocking(true).unwrap();
        let url = loopback_url(&format!("http://{}/api", listener.local_addr().unwrap()));
        let bodies = Arc::new(Mutex::new(Vec::new()));
        let stop = Arc::new(AtomicBool::new(false));
        let (seen, stopped, body) = (bodies.clone(), stop.clone(), body.to_owned());
        let thread = std::thread::spawn(move || {
            while !stopped.load(Ordering::SeqCst) {
                match listener.accept() {
                    Ok((stream, _)) => answer(stream, status, &body, &seen),
                    Err(_) => std::thread::sleep(Duration::from_millis(5)),
                }
            }
        });
        Self {
            url,
            bodies,
            stop,
            thread: Some(thread),
        }
    }

    fn requests(&self) -> Vec<String> {
        self.bodies.lock().unwrap().clone()
    }
}

impl Drop for TokenServer {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::SeqCst);
        if let Some(thread) = self.thread.take() {
            thread.join().unwrap();
        }
    }
}

/// Reads one request from `stream` and answers it.
fn answer(mut stream: TcpStream, status: u16, body: &str, seen: &Mutex<Vec<String>>) {
    stream.set_nonblocking(false).unwrap();
    stream
        .set_read_timeout(Some(Duration::from_secs(5)))
        .unwrap();
    let mut buf = Vec::new();
    loop {
        let mut chunk = [0u8; 4096];
        let Ok(n) = stream.read(&mut chunk) else {
            return;
        };
        if n == 0 {
            return;
        }
        buf.extend_from_slice(&chunk[..n]);
        let Some(end) = buf.windows(4).position(|w| w == b"\r\n\r\n") else {
            continue;
        };
        let head = String::from_utf8_lossy(&buf[..end]).to_ascii_lowercase();
        let length: usize = head
            .lines()
            .find_map(|l| l.strip_prefix("content-length:"))
            .map_or(0, |v| v.trim().parse().unwrap());
        if buf.len() < end + 4 + length {
            continue;
        }
        seen.lock()
            .unwrap()
            .push(String::from_utf8_lossy(&buf[end + 4..end + 4 + length]).into_owned());
        let reply = format!(
            "HTTP/1.1 {status} X\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
            body.len()
        );
        let _ = stream.write_all(reply.as_bytes());
        return;
    }
}

/// A free loopback port (bound, then released).
fn free_port() -> u16 {
    StdListener::bind("127.0.0.1:0")
        .unwrap()
        .local_addr()
        .unwrap()
        .port()
}

/// `GET <target>` with the `Host` header `host` and the extra header lines `extra` (each ending in CRLF).
fn get(target: &str, host: &str, extra: &str) -> String {
    format!("GET {target} HTTP/1.1\r\nHost: {host}\r\n{extra}\r\n")
}

/// Sends `request` on a new connection to the callback port and returns the status code and body of the reply
/// (`0` when the connection was refused or closed without one).
fn send(port: u16, request: &str) -> (u16, String) {
    let Ok(mut stream) = TcpStream::connect(("127.0.0.1", port)) else {
        return (0, String::new());
    };
    stream
        .set_read_timeout(Some(Duration::from_secs(15)))
        .unwrap();
    if stream.write_all(request.as_bytes()).is_err() {
        return (0, String::new());
    }
    let mut reply = Vec::new();
    let _ = stream.read_to_end(&mut reply);
    let text = String::from_utf8_lossy(&reply).into_owned();
    let status = text
        .split(' ')
        .nth(1)
        .and_then(|s| s.parse().ok())
        .unwrap_or(0);
    let body = text
        .split_once("\r\n\r\n")
        .map(|(_, b)| b.to_owned())
        .unwrap_or_default();
    (status, body)
}

/// A fake browser's thread, ending with the replies it got.
type Delivery = JoinHandle<Vec<(u16, String)>>;

/// What the fake browser does when the command asks it to open the login page.
#[derive(Clone)]
enum Browser {
    /// Nothing opens (`false`).
    Fails,
    /// It opens (`true`) and sends these requests to the callback port, one connection each, in order, after first
    /// opening one connection it leaves idle (a browser's speculative connection).
    Delivers(u16, Vec<String>),
}

/// The test's setup: the environment, the input, the browser, the server addresses, the wait and the interrupt.
struct Setup {
    env: FakeEnv,
    stdin: Vec<u8>,
    browser: Browser,
    config: ClientConfig,
    wait: Duration,
    interrupt: Interrupt,
    /// A fake terminal: a key prompt turns its echo off, and the restore calls are counted.
    terminal: Option<Arc<AtomicUsize>>,
    /// The URLs the command asked the browser to open.
    opened: RefCell<Vec<String>>,
    /// The browser's threads and the replies they got.
    deliveries: RefCell<Vec<Delivery>>,
}

impl Setup {
    fn new() -> Self {
        Self {
            env: test_env(),
            stdin: Vec::new(),
            browser: Browser::Fails,
            config: ClientConfig {
                base_url: loopback_url("http://127.0.0.1:9/api"),
                authorize_url: loopback_url("http://127.0.0.1:9/authorize"),
                ..ClientConfig::default()
            },
            wait: Duration::from_secs(10),
            interrupt: Interrupt::new(),
            terminal: None,
            opened: RefCell::new(Vec::new()),
            deliveries: RefCell::new(Vec::new()),
        }
    }

    /// The setup with `server` as the API.
    fn with_server(mut self, server: &TokenServer) -> Self {
        self.config.base_url.clone_from(&server.url);
        self
    }

    fn input(mut self, text: &str) -> Self {
        self.stdin = text.as_bytes().to_vec();
        self
    }

    fn token_file(&self) -> PathBuf {
        PathBuf::from(self.env.get("TRADESMART_TOKEN_FILE").unwrap())
    }

    fn keys_file(&self) -> PathBuf {
        self.token_file().with_file_name(KEY_FILE_NAME)
    }

    /// Runs the command with `args` and the setup's input.
    fn run(&self, args: &[&str]) -> Ran {
        let mut stdin = Cursor::new(self.stdin.clone());
        self.run_on(args, &mut stdin)
    }

    /// Runs the command with `args` reading `stdin`.
    fn run_on(&self, args: &[&str], stdin: &mut dyn BufRead) -> Ran {
        let both = Rc::new(RefCell::new(Vec::new()));
        let mut out = Tee::new(&both);
        let mut err = Tee::new(&both);
        let opener = |url: &str| self.open(url);
        let terminal = self.terminal.clone();
        let no_echo = move || {
            terminal.clone().map(|count| {
                NoEcho::new(move || {
                    count.fetch_add(1, Ordering::SeqCst);
                })
            })
        };
        let code = run_with(
            args.iter().map(OsString::from).collect(),
            CliIo {
                env: &self.env,
                stdin,
                stdout: &mut out,
                stderr: &mut err,
                no_echo: &no_echo,
                open_browser: &opener,
                base_config: self.config.clone(),
                wait: self.wait,
                interrupt: &self.interrupt,
            },
        );
        let both = String::from_utf8(both.take()).unwrap();
        Ran {
            code,
            out: String::from_utf8(out.own).unwrap(),
            err: String::from_utf8(err.own).unwrap(),
            both,
        }
    }

    fn open(&self, url: &str) -> bool {
        self.opened.borrow_mut().push(url.to_owned());
        match &self.browser {
            Browser::Fails => false,
            Browser::Delivers(port, requests) => {
                let (port, requests) = (*port, requests.clone());
                self.deliveries
                    .borrow_mut()
                    .push(std::thread::spawn(move || {
                        let idle = TcpStream::connect(("127.0.0.1", port));
                        let replies = requests.iter().map(|r| send(port, r)).collect();
                        drop(idle);
                        replies
                    }));
                true
            }
        }
    }

    /// The replies the browser got, after its threads ended.
    fn replies(&self) -> Vec<(u16, String)> {
        self.deliveries
            .borrow_mut()
            .drain(..)
            .flat_map(|t| t.join().unwrap())
            .collect()
    }
}

/// The redirect of a login on `port`, carrying `code`.
fn redirect(port: u16, code: &str) -> String {
    get(
        &format!("/callback?code={code}"),
        &format!("127.0.0.1:{port}"),
        "Sec-Fetch-Mode: navigate\r\nSec-Fetch-Dest: document\r\n",
    )
}

/// A setup that logs in `CLIENT` through the browser on a free port, with both keys typed on the input.
fn browser_login(server: &TokenServer) -> (Setup, u16) {
    let port = free_port();
    let mut setup = Setup::new()
        .with_server(server)
        .input(&format!("{APP_KEY}\n{SECRET_KEY}\n"));
    setup.env.set("TRADESMART_CLIENT_ID", CLIENT);
    setup.browser = Browser::Delivers(port, vec![redirect(port, CODE)]);
    (setup, port)
}

fn port_arg(port: u16) -> String {
    port.to_string()
}

/// No line written holds the token, a key, the checksum or the code.
fn assert_no_secret(ran: &Ran) {
    let checksum = compute_checksum(APP_KEY, SECRET_KEY, CODE).unwrap();
    for (name, value) in [
        ("token", TOKEN),
        ("secret key", SECRET_KEY),
        ("checksum", checksum.as_str()),
        ("code", CODE),
    ] {
        for line in ran.out.lines().chain(ran.err.lines()) {
            assert!(!line.contains(value), "{name} in {line:?}");
        }
    }
}

// ---- arguments, help, token-path ----

#[test]
fn help_prints_the_usage() {
    for args in [
        &["--help"][..],
        &["-h"],
        &["login", "--help"],
        &["logout", "-h"],
    ] {
        let ran = Setup::new().run(args);
        assert_eq!(ran.code, EXIT_OK, "{args:?}");
        assert!(
            ran.out
                .starts_with("Usage: tradesmart [login|token-path|logout] [options]"),
            "{}",
            ran.out
        );
        for option in [
            "--token-file PATH",
            "--client-id ID",
            "--app-key KEY",
            "--port PORT",
            "--listen-host IP",
            "--no-browser",
            "--no-save-keys",
            "--forget-keys",
            "Exit codes: 0 success, 1 login failed or cancelled, 2 usage or configuration error.",
        ] {
            assert!(ran.out.contains(option), "{option}");
        }
    }
}

#[test]
fn token_path_prints_the_token_file() {
    let setup = Setup::new();
    let ran = setup.run(&["token-path"]);
    assert_eq!(ran.code, EXIT_OK, "{ran:?}");
    assert_eq!(ran.out, format!("{}\n", setup.token_file().display()));
    assert_eq!(ran.err, "");
}

#[test]
fn token_file_expands_the_home_folder_and_is_made_absolute() {
    let setup = Setup::new();
    let home = setup.env.home();
    let cwd = setup.env.cwd();
    for (args, want) in [
        (
            vec!["token-path", "--token-file", "~/sub/t.json"],
            home.join("sub").join("t.json"),
        ),
        (
            vec!["token-path", "--token-file=rel/../t.json"],
            cwd.join("t.json"),
        ),
        (
            vec![
                "token-path",
                "--token-file",
                "x.json",
                "--token-file",
                "y.json",
            ],
            cwd.join("y.json"),
        ),
        (vec!["token-path", "--token-file", ""], setup.token_file()),
    ] {
        let ran = setup.run(&args);
        assert_eq!(ran.code, EXIT_OK, "{args:?}: {ran:?}");
        assert_eq!(ran.out, format!("{}\n", want.display()), "{args:?}");
    }
}

#[test]
fn usage_errors_exit_2_and_say_why() {
    let setup = Setup::new();
    for (args, want) in [
        (
            vec!["login", "--port", "0"],
            "--port: port must be 1-65535, not 0",
        ),
        (
            vec!["--port", "65536"],
            "--port: port must be 1-65535, not 65536",
        ),
        (vec!["--port=abc"], "--port: not a port number: 'abc'"),
        (vec!["--port"], "--port needs a value"),
        (
            vec!["--listen-host", "::1"],
            "--listen-host: '::1' is an IPv6 address; --listen-host accepts IPv4 addresses only",
        ),
        (
            vec!["--listen-host", "localhost"],
            "--listen-host: 'localhost' is not an IPv4 address; --listen-host accepts IPv4 addresses only",
        ),
        (
            vec!["--listen-host", "127.000.0.1"],
            "--listen-host accepts IPv4 addresses only",
        ),
        (vec!["--bogus"], "unrecognised option for login: --bogus"),
        (vec!["bogus"], "unexpected argument: bogus"),
        (vec!["--no-browser=1"], "--no-browser takes no value"),
        (
            vec!["token-path", "--client-id", "X"],
            "unrecognised option for token-path: --client-id",
        ),
        (
            vec!["logout", "--client-id", "X"],
            "--client-id is used only with --forget-keys (logout always removes the token file)",
        ),
        (
            vec!["logout", "--forget-keys", "--client-id", "  "],
            "--client-id must not be blank; leave it out to forget the keys of every client id",
        ),
    ] {
        let ran = setup.run(&args);
        assert_eq!(ran.code, EXIT_USAGE, "{args:?}: {ran:?}");
        assert!(ran.err.contains(want), "{args:?}: {}", ran.err);
        assert!(
            ran.err.contains("Run `tradesmart --help` for the options."),
            "{args:?}"
        );
        assert_eq!(ran.out, "", "{args:?}");
    }
    // Nothing was removed by a refused logout.
    std::fs::create_dir_all(setup.token_file().parent().unwrap()).unwrap();
    std::fs::write(setup.token_file(), "x").unwrap();
    assert_eq!(setup.run(&["logout", "--client-id", "X"]).code, EXIT_USAGE);
    assert!(setup.token_file().exists());
}

#[test]
fn ports_at_the_edges_are_accepted() {
    // A valid port reaches the login (here: no client id on an empty input).
    for port in ["1", "65535", " +8080 ", "08080"] {
        let ran = Setup::new().run(&["login", "--port", port]);
        assert_eq!(ran.code, EXIT_USAGE, "{port}");
        assert!(
            ran.err
                .contains("No client id given: pass --client-id or set TRADESMART_CLIENT_ID."),
            "{port}: {}",
            ran.err
        );
    }
}

#[test]
fn no_or_an_unknown_first_argument_means_login() {
    let ran = Setup::new().run(&[]);
    assert_eq!(ran.code, EXIT_USAGE);
    assert!(ran.err.contains("No client id given"), "{}", ran.err);
    let ran = Setup::new().run(&["--client-id", CLIENT]);
    assert_eq!(ran.code, EXIT_USAGE);
    assert!(
        ran.err
            .contains("No app key given: pass --app-key or set TRADESMART_APP_KEY."),
        "{}",
        ran.err
    );
}

#[test]
fn an_argument_that_is_not_unicode_is_a_usage_error() {
    #[cfg(unix)]
    let bad = std::os::unix::ffi::OsStringExt::from_vec(vec![b'x', 0xff]);
    #[cfg(windows)]
    let bad = std::os::windows::ffi::OsStringExt::from_wide(&[u16::from(b'x'), 0xD800]);
    let setup = Setup::new();
    let mut out = Vec::new();
    let mut err = Vec::new();
    let mut stdin = Cursor::new(Vec::new());
    let code = run_with(
        vec![
            OsString::from("token-path"),
            OsString::from("--token-file"),
            bad,
        ],
        CliIo {
            env: &setup.env,
            stdin: &mut stdin,
            stdout: &mut out,
            stderr: &mut err,
            no_echo: &|| None,
            open_browser: &|_| false,
            base_config: setup.config.clone(),
            wait: setup.wait,
            interrupt: &setup.interrupt,
        },
    );
    assert_eq!(code, EXIT_USAGE);
    assert!(
        String::from_utf8(err)
            .unwrap()
            .contains("not valid Unicode")
    );
}

// ---- logout ----

#[test]
fn logout_removes_the_token_file_only() {
    let setup = Setup::new();
    let token = setup.token_file();
    let ran = setup.run(&["logout"]);
    assert_eq!(ran.code, EXIT_OK);
    assert_eq!(ran.out, format!("No saved login at {}.\n", token.display()));
    std::fs::create_dir_all(token.parent().unwrap()).unwrap();
    std::fs::write(&token, "{}").unwrap();
    save_keys(&setup.keys_file(), CLIENT, &both(), setup.env.platform()).unwrap();
    let ran = setup.run(&["logout"]);
    assert_eq!(ran.code, EXIT_OK);
    assert_eq!(
        ran.out,
        format!("Removed the saved login at {}.\n", token.display())
    );
    assert!(!token.exists());
    assert!(
        setup.keys_file().exists(),
        "keys are kept without --forget-keys"
    );
}

fn both() -> SavedKeys {
    SavedKeys {
        app_key: Some(APP_KEY.to_owned()),
        secret_key: Some(Secret::new(SECRET_KEY)),
    }
}

#[test]
fn logout_forget_keys_removes_every_client_id_or_one() {
    let setup = Setup::new();
    let keys = setup.keys_file();
    let platform = setup.env.platform();
    save_keys(&keys, "B02", &both(), platform).unwrap();
    save_keys(&keys, "A01", &both(), platform).unwrap();
    let ran = setup.run(&["logout", "--forget-keys", "--client-id", " a01 "]);
    assert_eq!(ran.code, EXIT_OK, "{ran:?}");
    assert!(
        ran.out.contains(&format!(
            "Forgot the saved keys for a01 in {}.",
            keys.display()
        )),
        "{}",
        ran.out
    );
    assert!(read_saved_keys(&keys, "A01", platform).unwrap().is_none());
    let ran = setup.run(&["logout", "--forget-keys", "--client-id", "zz"]);
    assert!(
        ran.out
            .contains(&format!("No saved keys for zz in {}.", keys.display()))
    );
    save_keys(&keys, "A01", &both(), platform).unwrap();
    let ran = setup.run(&["logout", "--forget-keys"]);
    assert_eq!(ran.code, EXIT_OK);
    assert!(
        ran.out.contains(&format!(
            "Forgot the saved keys of every client id (A01, B02): removed {}.",
            keys.display()
        )),
        "{}",
        ran.out
    );
    assert!(!keys.exists());
    let ran = setup.run(&["logout", "--forget-keys"]);
    assert!(
        ran.out
            .contains(&format!("No saved keys at {}.", keys.display()))
    );
    assert_no_secret(&ran);
}

#[test]
fn logout_forget_keys_with_an_unusable_file() {
    let setup = Setup::new();
    let keys = setup.keys_file();
    std::fs::create_dir_all(keys.parent().unwrap()).unwrap();
    write_private(&keys, "not json");
    let ran = setup.run(&["logout", "--forget-keys", "--client-id", CLIENT]);
    assert_eq!(ran.code, EXIT_FAILED, "{ran:?}");
    assert!(
        ran.err
            .contains(&format!("Cannot forget the keys of {CLIENT}: ")),
        "{}",
        ran.err
    );
    assert!(
        ran.err.contains(
            "Run `tradesmart logout --forget-keys` (without --client-id) to remove the whole file."
        ),
        "{}",
        ran.err
    );
    assert!(keys.exists());
    let ran = setup.run(&["logout", "--forget-keys"]);
    assert_eq!(ran.code, EXIT_OK);
    assert!(
        ran.out.contains(&format!(
            "Removed the unreadable saved keys file {}.",
            keys.display()
        )),
        "{}",
        ran.out
    );
    assert!(!keys.exists());
}

/// Writes `text` owner-only (0600 on Unix), as a private file must be.
fn write_private(path: &Path, text: &str) {
    std::fs::write(path, text).unwrap();
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o600)).unwrap();
    }
}

/// Creates a symbolic link; `false` where the host cannot.
fn try_symlink(target: &Path, link: &Path) -> bool {
    #[cfg(unix)]
    {
        std::os::unix::fs::symlink(target, link).is_ok()
    }
    #[cfg(windows)]
    {
        std::os::windows::fs::symlink_file(target, link).is_ok()
    }
}

#[test]
fn logout_forget_one_client_refuses_a_link_to_another_environment() {
    let setup = Setup::new();
    let keys = setup.keys_file();
    let other = keys.with_file_name("uat-credentials.json");
    save_keys(&other, CLIENT, &both(), setup.env.platform()).unwrap();
    let before = std::fs::read(&other).unwrap();
    if !try_symlink(&other, &keys) {
        return cannot_run("the host cannot create symbolic links (Windows without the privilege)");
    }
    let ran = setup.run(&["logout", "--forget-keys", "--client-id", CLIENT]);
    assert_eq!(ran.code, EXIT_FAILED, "{ran:?}");
    assert!(
        ran.err
            .contains(&format!("Cannot forget the keys of {CLIENT}: "))
            && ran
                .err
                .contains("another environment's saved keys (uat-credentials.json)"),
        "{}",
        ran.err
    );
    assert_eq!(std::fs::read(&other).unwrap(), before);
    assert!(std::fs::symlink_metadata(&keys).is_ok());
}

// ---- login: the other environment's keys ----

#[test]
fn login_refuses_a_link_to_another_environment_before_anything_else() {
    let server = TokenServer::start(200, &token_reply(CLIENT));
    let mut setup = Setup::new().with_server(&server);
    // Both keys and the client id from the environment: the saved keys would never be read, yet the link is refused.
    setup.env.set("TRADESMART_CLIENT_ID", CLIENT);
    setup.env.set("TRADESMART_APP_KEY", APP_KEY);
    setup.env.set("TRADESMART_SECRET_KEY", SECRET_KEY);
    let keys = setup.keys_file();
    let other = keys.with_file_name("uat-credentials.json");
    save_keys(&other, CLIENT, &both(), setup.env.platform()).unwrap();
    if !try_symlink(&other, &keys) {
        return cannot_run("the host cannot create symbolic links (Windows without the privilege)");
    }
    let port = free_port();
    setup.browser = Browser::Delivers(port, vec![redirect(port, CODE)]);
    let ran = setup.run(&["login", "--port", &port_arg(port)]);
    assert_eq!(ran.code, EXIT_USAGE, "{ran:?}");
    assert!(
        ran.err.starts_with("Cannot use the saved keys: ")
            && ran
                .err
                .contains("another environment's saved keys (uat-credentials.json)"),
        "{}",
        ran.err
    );
    assert_eq!(ran.out, "", "no prompt and no URL");
    assert!(setup.opened.borrow().is_empty());
    assert!(server.requests().is_empty());
    assert!(!setup.token_file().exists());
}

#[test]
fn login_follows_a_link_to_any_other_name() {
    let server = TokenServer::start(200, &token_reply(CLIENT));
    let (mut setup, port) = browser_login(&server);
    setup.stdin.clear();
    let keys = setup.keys_file();
    let shared = keys.with_file_name("shared.json");
    save_keys(&shared, CLIENT, &both(), setup.env.platform()).unwrap();
    if !try_symlink(&shared, &keys) {
        return cannot_run("the host cannot create symbolic links (Windows without the privilege)");
    }
    let ran = setup.run(&["login", "--port", &port_arg(port)]);
    assert_eq!(ran.code, EXIT_OK, "{ran:?}");
    assert!(
        ran.out.contains(&format!(
            "Using the App Key and Secret key saved for {CLIENT} in {}.",
            keys.display()
        )),
        "{}",
        ran.out
    );
}

// ---- login: success ----

#[test]
fn a_browser_login_saves_the_token_and_the_typed_keys() {
    let server = TokenServer::start(200, &token_reply(CLIENT));
    let (setup, port) = browser_login(&server);
    let ran = setup.run(&["login", "--port", &port_arg(port)]);
    assert_eq!(ran.code, EXIT_OK, "{ran:?}");
    assert_eq!(
        setup.replies(),
        [(
            200,
            "Login complete. You can close this window and return to the terminal.".to_owned()
        )]
    );
    // Exchanged once, with the checksum of the keys and the code.
    let requests = server.requests();
    assert_eq!(requests.len(), 1, "{requests:?}");
    let checksum = compute_checksum(APP_KEY, SECRET_KEY, CODE).unwrap();
    assert!(requests[0].contains(&checksum), "{}", requests[0]);
    // The browser was asked to open the login page, which is also printed.
    let opened = setup.opened.borrow().clone();
    assert_eq!(opened.len(), 1);
    assert!(opened[0].starts_with("http://127.0.0.1:9/authorize?client_id="));
    let token_file = setup.token_file();
    let keys_file = setup.keys_file();
    let lines: Vec<&str> = ran.out.lines().collect();
    for want in [
        "Your browser shows the TradeSmart login page; log in there. If no browser opened, open this URL:",
        opened[0].as_str(),
        &format!("Waiting up to 10 s for the redirect to http://127.0.0.1:{port}/callback ..."),
        "Logged in as Synthetic User (SYNTH01).",
        &format!(
            "Saved to {}; TradeSmart::from_env() uses it.",
            token_file.display()
        ),
        "Remove the saved login with `tradesmart logout`.",
        &format!(
            "Saved the App Key and Secret key for SYNTH01 to {} (readable only by you, not encrypted); the next \
             login uses them.",
            keys_file.display()
        ),
        "Forget them with `tradesmart logout --forget-keys --client-id SYNTH01`.",
    ] {
        // A key prompt's answer is not echoed into the output, so the next text follows the prompt on its line.
        assert!(
            ran.out.contains(&format!("{want}\n")),
            "{want:?} not in {lines:#?}"
        );
    }
    let expiry = crate::auth::next_expiry(&crate::client::utc_now()).unwrap();
    let valid = format!(
        "The token is valid until {} IST (TradeSmart tokens expire daily at 06:00 IST).",
        expiry.with_timezone(&IST).format("%Y-%m-%d %H:%M")
    );
    assert!(lines.contains(&valid.as_str()), "{valid}");
    // The key prompts read a line that echoes: one warning.
    assert_eq!(
        ran.err.matches("Warning: the input is not a terminal whose echo can be turned off; what you type may be shown.").count(),
        1,
        "{}",
        ran.err
    );
    assert!(ran.out.contains("App key: ") && ran.out.contains("Secret key: "));
    // The files.
    let saved = read_token_file(
        &token_file,
        crate::client::utc_now(),
        setup.env.platform(),
        Environment::Production,
    )
    .unwrap()
    .unwrap();
    assert_eq!(saved.client_id, CLIENT);
    assert_eq!(saved.access_token.expose(), TOKEN);
    assert_eq!(saved.expires_at, expiry);
    let keys = read_saved_keys(&keys_file, CLIENT, setup.env.platform())
        .unwrap()
        .unwrap();
    assert_eq!(keys.app_key.as_deref(), Some(APP_KEY));
    assert_eq!(
        keys.secret_key.as_ref().map(Secret::expose),
        Some(SECRET_KEY)
    );
    assert_no_secret(&ran);
    // The command's tasks are gone and its port is free again.
    assert_eq!(last_alive_tasks(), Some(0));
    StdListener::bind(("127.0.0.1", port)).unwrap();
}

/// A token folder that group or others can write to is named in one warning (the token and the keys are saved in it);
/// the login is saved and the folder is left as it was. A private folder gives no warning.
#[cfg(unix)]
#[test]
fn a_folder_others_can_write_to_is_warned_about_once() {
    use std::os::unix::fs::PermissionsExt;
    let warning = "Warning: group or others can write to the folder";
    for (mode, warned) in [(0o777, 1), (0o700, 0)] {
        let server = TokenServer::start(200, &token_reply(CLIENT));
        let (setup, port) = browser_login(&server);
        let folder = setup.token_file().parent().unwrap().to_path_buf();
        std::fs::create_dir_all(&folder).unwrap();
        std::fs::set_permissions(&folder, std::fs::Permissions::from_mode(mode)).unwrap();
        let ran = setup.run(&["login", "--port", &port_arg(port)]);
        assert_eq!(ran.code, EXIT_OK, "{ran:?}");
        assert_eq!(
            ran.err.matches(warning).count(),
            warned,
            "{mode:o}: {}",
            ran.err
        );
        if warned == 1 {
            let line = format!(
                "{warning} {}: other users of this computer could replace the saved files; restrict it with \
                 chmod 700.\n",
                folder.display()
            );
            assert!(ran.err.contains(&line), "{}", ran.err);
        }
        let now = std::fs::metadata(&folder).unwrap().permissions().mode() & 0o7777;
        assert_eq!(now, mode);
        assert!(setup.token_file().is_file() && setup.keys_file().is_file());
        let _ = setup.replies();
    }
}

#[test]
fn no_line_holds_a_token_key_checksum_or_code_on_any_path() {
    for (status, reply) in [
        (200, token_reply(CLIENT)),
        (200, token_reply("OTHER01")),
        (200, r#"{"stat":"Not_Ok","emsg":"Invalid code"}"#.to_owned()),
        (500, "oops".to_owned()),
    ] {
        let server = TokenServer::start(status, &reply);
        let (setup, port) = browser_login(&server);
        let ran = setup.run(&["login", "--port", &port_arg(port)]);
        assert_no_secret(&ran);
        let _ = setup.replies();
    }
}

#[test]
fn keys_from_the_environment_are_never_saved() {
    let server = TokenServer::start(200, &token_reply(CLIENT));
    let (mut setup, port) = browser_login(&server);
    setup.stdin.clear();
    setup.env.set("TRADESMART_APP_KEY", APP_KEY);
    setup.env.set("TRADESMART_SECRET_KEY", SECRET_KEY);
    let ran = setup.run(&["login", "--port", &port_arg(port)]);
    assert_eq!(ran.code, EXIT_OK, "{ran:?}");
    assert!(!setup.keys_file().exists());
    assert!(!ran.out.contains("Saved the "));
    assert!(!ran.err.contains("Warning"), "no prompt, no echo warning");
}

#[test]
fn the_app_key_option_is_typed_and_saved_and_no_save_keys_skips_it() {
    let server = TokenServer::start(200, &token_reply(CLIENT));
    let (mut setup, port) = browser_login(&server);
    setup.stdin.clear();
    setup.env.set("TRADESMART_SECRET_KEY", SECRET_KEY);
    let ran = setup.run(&["login", "--port", &port_arg(port), "--app-key", APP_KEY]);
    assert_eq!(ran.code, EXIT_OK, "{ran:?}");
    assert!(ran.out.contains(&format!(
        "Saved the App Key for SYNTH01 to {}",
        setup.keys_file().display()
    )));
    let keys = read_saved_keys(&setup.keys_file(), CLIENT, setup.env.platform())
        .unwrap()
        .unwrap();
    assert_eq!(keys.app_key.as_deref(), Some(APP_KEY));
    assert!(keys.secret_key.is_none());

    let server = TokenServer::start(200, &token_reply(CLIENT));
    let (setup, port) = browser_login(&server);
    let ran = setup.run(&["login", "--port", &port_arg(port), "--no-save-keys"]);
    assert_eq!(ran.code, EXIT_OK, "{ran:?}");
    assert!(!setup.keys_file().exists());
}

#[test]
fn saved_keys_are_used_and_named_and_a_failure_says_how_to_forget_them() {
    let server = TokenServer::start(200, r#"{"stat":"Not_Ok","emsg":"Invalid code"}"#);
    let (mut setup, port) = browser_login(&server);
    setup.stdin.clear();
    save_keys(&setup.keys_file(), CLIENT, &both(), setup.env.platform()).unwrap();
    let ran = setup.run(&["login", "--port", &port_arg(port)]);
    assert_eq!(ran.code, EXIT_FAILED, "{ran:?}");
    assert!(ran.out.contains(&format!(
        "Using the App Key and Secret key saved for SYNTH01 in {}.",
        setup.keys_file().display()
    )));
    assert!(
        ran.err
            .contains("Login failed: GenAcsTok failed: Invalid code"),
        "{}",
        ran.err
    );
    assert!(
        ran.err.contains(&format!(
            "The keys saved for SYNTH01 in {} were used. If they are wrong or were changed on the API Dashboard, \
             forget them with `tradesmart logout --forget-keys --client-id SYNTH01` and log in again.",
            setup.keys_file().display()
        )),
        "{}",
        ran.err
    );
    assert!(setup.keys_file().exists(), "the entry is kept");
    assert_eq!(server.requests().len(), 1, "never retried");
    assert!(!setup.token_file().exists());
}

#[test]
fn the_exchange_is_sent_once_and_never_retried() {
    let server = TokenServer::start(503, "unavailable");
    let (setup, port) = browser_login(&server);
    let ran = setup.run(&["login", "--port", &port_arg(port)]);
    assert_eq!(ran.code, EXIT_FAILED, "{ran:?}");
    assert!(ran.err.contains("Login failed: "), "{}", ran.err);
    assert_eq!(server.requests().len(), 1);
}

#[test]
fn a_token_of_another_account_is_never_saved() {
    let server = TokenServer::start(200, &token_reply("OTHER01"));
    let (setup, port) = browser_login(&server);
    let ran = setup.run(&["login", "--port", &port_arg(port)]);
    assert_eq!(ran.code, EXIT_FAILED, "{ran:?}");
    assert!(
        ran.err
            .contains("This login belongs to account OTHER01, not SYNTH01 - nothing was saved."),
        "{}",
        ran.err
    );
    assert!(!setup.token_file().exists());
    assert!(!setup.keys_file().exists());
}

#[test]
fn the_account_check_ignores_letter_case_and_keeps_the_servers_spelling() {
    let server = TokenServer::start(200, &token_reply("synth01"));
    let (setup, port) = browser_login(&server);
    let ran = setup.run(&["login", "--port", &port_arg(port)]);
    assert_eq!(ran.code, EXIT_OK, "{ran:?}");
    let saved = read_token_file(
        &setup.token_file(),
        crate::client::utc_now(),
        setup.env.platform(),
        Environment::Production,
    )
    .unwrap()
    .unwrap();
    assert_eq!(saved.client_id, "synth01");
    assert!(ran.out.contains("Logged in as Synthetic User (synth01)."));
}

#[test]
fn server_text_is_shown_without_control_characters() {
    let reply = format!(
        r#"{{"stat":"Ok","access_token":"{TOKEN}","uid":"SYNTH01","uname":"Evil\u001b[2JName"}}"#
    );
    let server = TokenServer::start(200, &reply);
    let (setup, port) = browser_login(&server);
    let ran = setup.run(&["login", "--port", &port_arg(port)]);
    assert_eq!(ran.code, EXIT_OK, "{ran:?}");
    assert!(
        ran.out.contains("Logged in as Evil [2JName (SYNTH01)."),
        "{}",
        ran.out
    );
    assert!(!ran.out.contains('\u{1b}'));
}

#[test]
fn a_token_file_that_is_not_the_default_prints_the_shell_hints() {
    for platform in [Platform::Posix, Platform::Windows] {
        let server = TokenServer::start(200, &token_reply(CLIENT));
        let (mut setup, port) = browser_login(&server);
        setup.env.set_platform(platform);
        let other = setup.env.root().join("other").join("tok.json");
        let ran = setup.run(&[
            "login",
            "--port",
            &port_arg(port),
            "--token-file",
            other.to_str().unwrap(),
        ]);
        assert_eq!(ran.code, EXIT_OK, "{ran:?}");
        let text = other.display().to_string();
        assert!(
            ran.out.contains(&format!(
                "Saved to {text}. For TradeSmart::from_env() to use this file, set TRADESMART_TOKEN_FILE in the \
                 environment of your scripts:"
            )),
            "{}",
            ran.out
        );
        for hint in env_hints(&text, platform, "TRADESMART_TOKEN_FILE") {
            assert!(ran.out.contains(&format!("  {hint}\n")), "{hint}");
        }
        let (arg, _) = command_arg(&text, platform);
        assert!(ran.out.contains(&format!(
            "Remove the saved login with `tradesmart logout --token-file {arg}`"
        )));
        assert!(ran.out.contains(&format!(
            "Forget them with `tradesmart logout --token-file {arg} --forget-keys --client-id SYNTH01`."
        )));
        assert!(other.exists());
        assert!(other.with_file_name(KEY_FILE_NAME).exists());
    }
}

// ---- login: the sign-up link ----

#[test]
fn the_signup_link_shows_once_only_on_a_first_login_at_the_client_id_prompt() {
    let link = format!(
        "No TradeSmart account yet? Open one at {}",
        signup_url("cli")
    );
    assert!(link.contains("RustSDK") && link.contains(&["utm_", "content=cli&"].concat()));
    // A first login asking for the client id.
    let setup = Setup::new();
    let ran = setup.run(&["login"]);
    assert_eq!(ran.out.matches(&link).count(), 1, "{}", ran.out);
    assert!(ran.out.contains("Client id: "));
    // A returning user (a saved login) is not told again.
    std::fs::create_dir_all(setup.token_file().parent().unwrap()).unwrap();
    std::fs::write(setup.token_file(), "x").unwrap();
    assert!(!setup.run(&["login"]).out.contains(&link));
    // Nor is one whose client id comes from the environment.
    let mut setup = Setup::new();
    setup.env.set("TRADESMART_CLIENT_ID", CLIENT);
    assert!(!setup.run(&["login"]).out.contains(&link));
}

// ---- login: the code by paste ----

#[test]
fn no_browser_prints_the_url_and_takes_a_pasted_code() {
    let server = TokenServer::start(200, &token_reply(CLIENT));
    let mut setup = Setup::new()
        .with_server(&server)
        .input(&format!("{APP_KEY}\n{SECRET_KEY}\n  {CODE}  \n"));
    setup.env.set("TRADESMART_CLIENT_ID", CLIENT);
    let ran = setup.run(&["login", "--no-browser"]);
    assert_eq!(ran.code, EXIT_OK, "{ran:?}");
    assert!(setup.opened.borrow().is_empty());
    assert!(ran.out.contains(
        "Open this URL in a browser and log in:\nhttp://127.0.0.1:9/authorize?client_id="
    ));
    assert!(ran.out.contains(
        "Paste the `code` from the address bar after logging in (or the whole URL) and press Enter.\ncode or URL: "
    ));
    let checksum = compute_checksum(APP_KEY, SECRET_KEY, CODE).unwrap();
    assert!(server.requests()[0].contains(&checksum));
    assert_no_secret(&ran);
}

/// The redirect port is held alone: a second listener on it fails, with or without `SO_REUSEADDR`, so no other
/// program can share the redirect. On Linux and macOS this passes without the S4 fix too (a listening port refuses a
/// second bind there anyway); it pins the shared bind and busy-port path on every OS. The S4 fix itself, the
/// exclusive-use option on Windows, is guarded by `os::windows::tests::a_second_bind_of_an_exclusive_port_fails`.
#[test]
fn the_redirect_port_cannot_be_bound_twice() {
    use std::net::Ipv4Addr;
    let rt = tokio::runtime::Builder::new_current_thread()
        .enable_io()
        .build()
        .unwrap();
    rt.block_on(async {
        let first = super::login::bind_callback(Ipv4Addr::LOCALHOST, 0)
            .await
            .unwrap();
        let addr = first.local_addr().unwrap();
        let err = super::login::bind_callback(Ipv4Addr::LOCALHOST, addr.port())
            .await
            .unwrap_err();
        assert!(super::login::port_is_busy(&err), "{err:?}");
        let reuse = tokio::net::TcpSocket::new_v4().unwrap();
        reuse.set_reuseaddr(true).unwrap();
        assert!(reuse.bind(addr).is_err(), "a second socket bound {addr}");
    });
}

/// On Windows a refused bind of the redirect port can also mean a port recently used (a closed connection still in
/// TIME_WAIT blocks an exclusive bind) or one in a range Windows reserves (Hyper-V, WSL): the message says all three.
/// Elsewhere it names the program listening.
#[test]
fn the_busy_port_message_on_windows_covers_recent_use_and_reserved_ports() {
    use std::net::Ipv4Addr;
    let windows =
        super::login::busy_port_message(Ipv4Addr::LOCALHOST, 8080, true, "tradesmart login");
    for part in [
        "Cannot use port 8080",
        "in use, recently used or reserved by Windows",
        "netsh interface ipv4 show excludedportrange protocol=tcp",
        "The browser is not opened.",
        "paste the code",
    ] {
        assert!(windows.contains(part), "{part:?} in {windows}");
    }
    let elsewhere =
        super::login::busy_port_message(Ipv4Addr::LOCALHOST, 8080, false, "tradesmart login");
    assert!(
        elsewhere.contains("another program is listening on 127.0.0.1:8080"),
        "{elsewhere}"
    );
    assert!(!elsewhere.contains("Windows"), "{elsewhere}");
}

#[test]
fn a_busy_port_opens_no_browser_and_asks_for_the_whole_redirect_url() {
    let server = TokenServer::start(200, &token_reply(CLIENT));
    let busy = StdListener::bind("127.0.0.1:0").unwrap();
    let port = busy.local_addr().unwrap().port();
    let mut setup = Setup::new().with_server(&server).input(&format!(
        "{APP_KEY}\n{SECRET_KEY}\nhttp://127.0.0.1:{port}/callback?state=x&code={CODE}#frag\n"
    ));
    setup.env.set("TRADESMART_CLIENT_ID", CLIENT);
    setup.browser = Browser::Delivers(port, Vec::new());
    let ran = setup.run(&["login", "--port", &port_arg(port)]);
    assert_eq!(ran.code, EXIT_OK, "{ran:?}");
    assert!(
        setup.opened.borrow().is_empty(),
        "no browser on a busy port"
    );
    // The message for this platform: Windows also names recently used and reserved ports (both wordings are
    // pinned by the test above; the first public CI run on Windows failed on a Linux-only text here).
    let expected = if cfg!(windows) {
        super::login::busy_port_message(
            std::net::Ipv4Addr::LOCALHOST,
            port,
            true,
            "tradesmart login",
        )
    } else {
        format!(
            "Cannot use port {port}: another program is listening on 127.0.0.1:{port}, so the redirect after the \
             login would reach it. The browser is not opened. Stop that program and run `tradesmart login` again, \
             or open the URL below, log in and paste the code from the address bar."
        )
    };
    assert!(ran.err.contains(&expected), "{}", ran.err);
    assert!(ran.out.contains("Open this URL in a browser and log in:\n"));
    let checksum = compute_checksum(APP_KEY, SECRET_KEY, CODE).unwrap();
    assert!(server.requests()[0].contains(&checksum));
    drop(busy);
}

#[test]
fn a_wait_that_runs_out_falls_back_to_the_paste() {
    let server = TokenServer::start(200, &token_reply(CLIENT));
    let port = free_port();
    let mut setup = Setup::new()
        .with_server(&server)
        .input(&format!("{APP_KEY}\n{SECRET_KEY}\n?code={CODE}\n"));
    setup.env.set("TRADESMART_CLIENT_ID", CLIENT);
    setup.wait = Duration::from_millis(300);
    let ran = setup.run(&["login", "--port", &port_arg(port)]);
    assert_eq!(ran.code, EXIT_OK, "{ran:?}");
    assert!(ran.out.contains(
        "Open this URL in your browser and log in; this window continues by itself after the redirect.\n"
    ));
    assert!(
        ran.err.contains(
            "No redirect received in time. If no browser opened, run `tradesmart login --no-browser`."
        ),
        "{}",
        ran.err
    );
    assert_eq!(server.requests().len(), 1);
    assert_eq!(last_alive_tasks(), Some(0));
}

#[test]
fn no_code_at_all_fails_with_exit_1() {
    let server = TokenServer::start(200, &token_reply(CLIENT));
    let mut setup = Setup::new().with_server(&server).input(&format!(
        "{APP_KEY}\n{SECRET_KEY}\nhttp://127.0.0.1/callback?code=\n"
    ));
    setup.env.set("TRADESMART_CLIENT_ID", CLIENT);
    let ran = setup.run(&["login", "--no-browser"]);
    assert_eq!(ran.code, EXIT_FAILED, "{ran:?}");
    assert!(
        ran.err
            .contains("No authorisation code received; run `tradesmart login` again.")
    );
    assert!(server.requests().is_empty());
}

// ---- login: the listening address ----

#[test]
fn a_non_loopback_listen_host_warns_once_and_keeps_the_loopback_redirect() {
    let server = TokenServer::start(200, &token_reply(CLIENT));
    let (setup, port) = browser_login(&server);
    let ran = setup.run(&[
        "login",
        "--port",
        &port_arg(port),
        "--listen-host",
        "0.0.0.0",
    ]);
    assert_eq!(ran.code, EXIT_OK, "{ran:?}");
    let warnings: Vec<&str> = ran
        .err
        .lines()
        .filter(|l| l.contains("Warning: listening"))
        .collect();
    assert_eq!(
        warnings,
        [format!(
            "Warning: listening on 0.0.0.0:{port}. Anyone who can reach that address can deliver a login code; use \
             --listen-host only inside a container whose port is published to 127.0.0.1 (for example -p \
             127.0.0.1:{port}:{port}). The account check still refuses a token issued to another account."
        )
        .as_str()]
    );
    assert!(ran.out.contains(&format!(
        "for the redirect to http://127.0.0.1:{port}/callback ..."
    )));
    // A loopback address other than 127.0.0.1 is not warned about.
    let server = TokenServer::start(200, &token_reply(CLIENT));
    let (setup, port) = browser_login(&server);
    let ran = setup.run(&[
        "login",
        "--port",
        &port_arg(port),
        "--listen-host",
        "127.0.0.1",
    ]);
    assert!(!ran.err.contains("Warning: listening"));
}

// ---- login: the callback through the command ----

#[test]
fn refused_callbacks_do_not_use_up_the_code_and_the_first_code_wins() {
    let server = TokenServer::start(200, &token_reply(CLIENT));
    let (mut setup, port) = browser_login(&server);
    let host = format!("127.0.0.1:{port}");
    setup.browser = Browser::Delivers(
        port,
        vec![
            get("/favicon.ico", &host, ""),
            get("/callback", &host, ""),
            get("/callback?code=EVIL1", "attacker.example", ""),
            get(
                "/callback?code=EVIL2",
                &host,
                "Sec-Fetch-Mode: no-cors\r\nSec-Fetch-Dest: image\r\n",
            ),
            get("/callback?code=EVIL3", &host, "Sec-Fetch-Dest: script\r\n"),
            redirect(port, CODE),
        ],
    );
    let ran = setup.run(&["login", "--port", &port_arg(port)]);
    assert_eq!(ran.code, EXIT_OK, "{ran:?}");
    let replies = setup.replies();
    let statuses: Vec<u16> = replies.iter().map(|r| r.0).collect();
    assert_eq!(statuses, [404, 400, 400, 400, 400, 200], "{replies:?}");
    assert_eq!(replies[1].1, "No authorisation code in the redirect.");
    assert_eq!(replies[2].1, "Bad request.");
    // One line per kind of refusal, never the Host or the code.
    assert_eq!(
        ran.err
            .matches(
                "Refused a callback request with an unexpected Host header; the redirect URL must use 127.0.0.1 or \
                 localhost."
            )
            .count(),
        1
    );
    assert_eq!(
        ran.err
            .matches(
                "Refused a callback request that the browser did not make as a page load (an image, script or \
                 fetch of a web page); the code must arrive through the browser's address bar."
            )
            .count(),
        1,
        "{}",
        ran.err
    );
    assert!(!ran.all().contains("attacker") && !ran.all().contains("EVIL"));
    let checksum = compute_checksum(APP_KEY, SECRET_KEY, CODE).unwrap();
    assert_eq!(server.requests().len(), 1);
    assert!(server.requests()[0].contains(&checksum));
}

// ---- interrupt ----

/// Standard input that has nothing until the interrupt fires, then ends.
struct Silent(Interrupt);

impl Read for Silent {
    fn read(&mut self, _: &mut [u8]) -> std::io::Result<usize> {
        while !self.0.is_triggered() {
            std::thread::sleep(Duration::from_millis(5));
        }
        Ok(0)
    }
}

/// Triggers `interrupt` after `delay`, on a thread the caller joins.
fn trigger_after(interrupt: &Interrupt, delay: Duration) -> JoinHandle<()> {
    let interrupt = interrupt.clone();
    std::thread::spawn(move || {
        std::thread::sleep(delay);
        interrupt.trigger();
    })
}

#[test]
fn an_interrupt_at_a_prompt_cancels_with_exit_1() {
    let setup = Setup::new();
    let mut stdin = BufReader::new(Silent(setup.interrupt.clone()));
    let trigger = trigger_after(&setup.interrupt, Duration::from_millis(100));
    let ran = setup.run_on(&["login"], &mut stdin);
    trigger.join().unwrap();
    assert_eq!(ran.code, EXIT_FAILED, "{ran:?}");
    assert!(ran.err.ends_with("Cancelled.\n"), "{}", ran.err);
}

#[test]
fn an_interrupt_at_a_key_prompt_restores_the_echo_once() {
    let mut setup = Setup::new();
    setup.env.set("TRADESMART_CLIENT_ID", CLIENT);
    let restores = Arc::new(AtomicUsize::new(0));
    setup.terminal = Some(restores.clone());
    let mut stdin = BufReader::new(Silent(setup.interrupt.clone()));
    let trigger = trigger_after(&setup.interrupt, Duration::from_millis(100));
    let ran = setup.run_on(&["login"], &mut stdin);
    trigger.join().unwrap();
    assert_eq!(ran.code, EXIT_FAILED, "{ran:?}");
    assert!(ran.err.ends_with("Cancelled.\n"), "{}", ran.err);
    assert_eq!(restores.load(Ordering::SeqCst), 1);
}

#[test]
fn an_interrupt_while_waiting_for_the_redirect_cancels_at_once() {
    let server = TokenServer::start(200, &token_reply(CLIENT));
    let port = free_port();
    let mut setup = Setup::new()
        .with_server(&server)
        .input(&format!("{APP_KEY}\n{SECRET_KEY}\n"));
    setup.env.set("TRADESMART_CLIENT_ID", CLIENT);
    setup.wait = Duration::from_secs(120);
    let start = Instant::now();
    let trigger = trigger_after(&setup.interrupt, Duration::from_millis(200));
    let ran = setup.run(&["login", "--port", &port_arg(port)]);
    trigger.join().unwrap();
    assert!(
        start.elapsed() < Duration::from_secs(5),
        "{:?}",
        start.elapsed()
    );
    assert_eq!(ran.code, EXIT_FAILED, "{ran:?}");
    assert!(ran.err.ends_with("Cancelled.\n"), "{}", ran.err);
    assert!(server.requests().is_empty());
    assert_eq!(last_alive_tasks(), Some(0));
    StdListener::bind(("127.0.0.1", port)).unwrap();
}

#[test]
fn an_interrupt_given_before_the_run_cancels_the_first_prompt() {
    let setup = Setup::new().input("SYNTH01\n");
    setup.interrupt.trigger();
    let ran = setup.run(&["login"]);
    assert_eq!(ran.code, EXIT_FAILED);
    assert!(ran.err.ends_with("Cancelled.\n"));
}

#[test]
fn the_interrupt_is_shared_by_its_clones() {
    let interrupt = Interrupt::new();
    let clone = interrupt.clone();
    assert!(!interrupt.is_triggered() && !clone.is_triggered());
    clone.trigger();
    assert!(interrupt.is_triggered());
    assert!(!Interrupt::default().is_triggered());
    assert_eq!(
        format!("{interrupt:?}"),
        "Interrupt { triggered: true, committing: false }"
    );
    assert!(!clone.is_committing());
    assert!(interrupt.begin_commit());
    assert!(clone.is_committing());
}

/// The command's commit and the program's forced exit exclude each other, whichever comes first: once the command
/// began committing the program cannot claim the exit (it waits for `run`), and once the program claimed the exit the
/// command cannot begin committing (it takes the cancelled path and saves nothing).
#[test]
fn the_commit_and_the_forced_exit_exclude_each_other() {
    // The command first.
    let interrupt = Interrupt::new();
    let program = interrupt.clone();
    assert!(interrupt.begin_commit());
    assert!(!program.claim_exit());
    assert!(program.is_committing());
    // The program first.
    let interrupt = Interrupt::new();
    let program = interrupt.clone();
    assert!(program.claim_exit());
    assert!(program.claim_exit(), "a second claim still holds");
    assert!(!interrupt.begin_commit());
    assert!(!interrupt.is_committing());
    assert_eq!(
        format!("{interrupt:?}"),
        "Interrupt { triggered: false, committing: false }"
    );
}

/// The code was exchanged, but before the command began committing either Ctrl+C came (the interrupt is checked right
/// before the commit) or the program around the command claimed the forced exit: the command stops with "Cancelled."
/// and saves nothing, so a process ended from outside never leaves a half-saved login.
#[test]
fn an_interrupt_or_a_claimed_exit_before_the_commit_saves_nothing() {
    for claim_exit in [false, true] {
        let server = TokenServer::start(200, &token_reply(CLIENT));
        let (setup, port) = browser_login(&server);
        let interrupt = setup.interrupt.clone();
        let _hook = on_exchanged(move || {
            if claim_exit {
                assert!(interrupt.claim_exit());
            } else {
                interrupt.trigger();
            }
        });
        let ran = setup.run(&["login", "--port", &port_arg(port)]);
        assert_eq!(ran.code, EXIT_FAILED, "claim_exit {claim_exit}: {ran:?}");
        assert!(ran.err.ends_with("Cancelled.\n"), "{}", ran.err);
        assert!(!setup.interrupt.is_committing());
        assert!(!setup.token_file().exists());
        assert!(!setup.keys_file().exists());
        let folder = setup.token_file().parent().unwrap().to_path_buf();
        let leftovers: Vec<_> = std::fs::read_dir(&folder)
            .map(|dir| {
                dir.map(|e| e.unwrap().file_name().to_string_lossy().into_owned())
                    .filter(|name| name.ends_with(".tmp"))
                    .collect()
            })
            .unwrap_or_default();
        assert!(leftovers.is_empty(), "{leftovers:?}");
        assert_no_secret(&ran);
    }
}

/// The single "Cancelled." line is claimed once, by whoever comes first (the command or the program around it).
#[test]
fn the_cancellation_line_is_claimed_once() {
    let interrupt = Interrupt::new();
    let clone = interrupt.clone();
    assert!(interrupt.claim_cancelled_line());
    assert!(!clone.claim_cancelled_line());
    assert!(!interrupt.claim_cancelled_line());
}

/// A Ctrl+C that lands once the code was exchanged no longer stops the command: the token and keys are saved, no
/// temporary file is left, and the command succeeds; nothing says "Cancelled.".
#[test]
fn an_interrupt_right_after_the_exchange_still_saves_and_succeeds() {
    let server = TokenServer::start(200, &token_reply(CLIENT));
    let (setup, port) = browser_login(&server);
    let interrupt = setup.interrupt.clone();
    let _hook = on_commit(move || interrupt.trigger());
    let ran = setup.run(&["login", "--port", &port_arg(port)]);
    assert_eq!(ran.code, EXIT_OK, "{ran:?}");
    assert!(setup.interrupt.is_triggered() && setup.interrupt.is_committing());
    assert!(!ran.err.contains("Cancelled."), "{}", ran.err);
    assert!(ran.out.contains("Logged in as Synthetic User (SYNTH01)."));
    let saved = read_token_file(
        &setup.token_file(),
        crate::client::utc_now(),
        setup.env.platform(),
        Environment::Production,
    )
    .unwrap()
    .unwrap();
    assert_eq!(saved.access_token.expose(), TOKEN);
    assert!(setup.keys_file().exists());
    let leftovers: Vec<_> = std::fs::read_dir(setup.token_file().parent().unwrap())
        .unwrap()
        .map(|e| e.unwrap().file_name().to_string_lossy().into_owned())
        .filter(|name| name.ends_with(".tmp"))
        .collect();
    assert!(leftovers.is_empty(), "{leftovers:?}");
    // A failed exchange never commits.
    let server = TokenServer::start(200, r#"{"stat":"Not_Ok","emsg":"Invalid code"}"#);
    let (setup, port) = browser_login(&server);
    assert_eq!(
        setup.run(&["login", "--port", &port_arg(port)]).code,
        EXIT_FAILED
    );
    assert!(!setup.interrupt.is_committing());
}

/// "Cancelled." is written once even when the command's runtime takes long to shut down (a blocking task still in its
/// pool) and the program around it gives up waiting and claims the line itself.
#[test]
fn cancelled_is_written_once_when_the_shutdown_stalls() {
    for watcher_after in [None, Some(Duration::from_millis(300))] {
        let server = TokenServer::start(200, &token_reply(CLIENT));
        let port = free_port();
        let mut setup = Setup::new()
            .with_server(&server)
            .input(&format!("{APP_KEY}\n{SECRET_KEY}\n"));
        setup.env.set("TRADESMART_CLIENT_ID", CLIENT);
        let _stall = stall_shutdown(Duration::from_millis(800));
        let trigger = trigger_after(&setup.interrupt, Duration::from_millis(100));
        // What the tradesmart binary does after its grace period, here after 300 ms.
        let watcher = watcher_after.map(|after| {
            let interrupt = setup.interrupt.clone();
            std::thread::spawn(move || {
                std::thread::sleep(after);
                interrupt.claim_exit() && interrupt.claim_cancelled_line()
            })
        });
        let start = Instant::now();
        let ran = setup.run(&["login", "--port", &port_arg(port)]);
        assert!(
            start.elapsed() >= Duration::from_millis(800),
            "the stall ran"
        );
        trigger.join().unwrap();
        let watcher_wrote = watcher.is_some_and(|w| w.join().unwrap());
        let total = ran.err.matches("Cancelled.").count() + usize::from(watcher_wrote);
        assert_eq!(total, 1, "{watcher_after:?}: {}", ran.err);
        assert_eq!(watcher_wrote, watcher_after.is_some(), "{}", ran.err);
        assert_eq!(ran.code, EXIT_FAILED);
    }
}

// ---- the key prompts on a terminal ----

#[test]
fn a_key_prompt_on_a_terminal_turns_the_echo_off_and_restores_it() {
    let server = TokenServer::start(200, &token_reply(CLIENT));
    let (mut setup, port) = browser_login(&server);
    let restores = Arc::new(AtomicUsize::new(0));
    setup.terminal = Some(restores.clone());
    let ran = setup.run(&["login", "--port", &port_arg(port)]);
    assert_eq!(ran.code, EXIT_OK, "{ran:?}");
    assert_eq!(restores.load(Ordering::SeqCst), 2, "one per key prompt");
    assert!(!ran.err.contains("Warning"), "{}", ran.err);
    // The Enter typed was not echoed: the command ends the prompt's line itself.
    assert!(ran.out.contains("App key: \nSecret key: \n"), "{}", ran.out);
}

#[test]
fn blank_and_missing_keys_are_usage_errors() {
    // Both keys are asked for before either is checked, as the other SDKs do.
    let mut setup = Setup::new().input("  \nsynthetic-secret\n");
    setup.env.set("TRADESMART_CLIENT_ID", CLIENT);
    let ran = setup.run(&["login"]);
    assert_eq!(ran.code, EXIT_USAGE);
    assert!(
        ran.err.contains("The app key must not be empty."),
        "{}",
        ran.err
    );
    let setup2 = {
        let mut s = Setup::new().input(&format!("{APP_KEY}\n"));
        s.env.set("TRADESMART_CLIENT_ID", CLIENT);
        s
    };
    let ran = setup2.run(&["login"]);
    assert_eq!(ran.code, EXIT_USAGE);
    assert!(
        ran.err
            .contains("No secret key given: set TRADESMART_SECRET_KEY."),
        "{}",
        ran.err
    );
    let mut setup3 = Setup::new();
    setup3.env.set("TRADESMART_CLIENT_ID", "   ");
    let ran = setup3.run(&["login"]);
    assert_eq!(ran.code, EXIT_USAGE);
    assert!(ran.err.contains("The client id must not be empty."));
}

#[test]
fn an_unusable_saved_keys_file_stops_the_login_before_any_request() {
    let server = TokenServer::start(200, &token_reply(CLIENT));
    let (setup, port) = browser_login(&server);
    std::fs::create_dir_all(setup.keys_file().parent().unwrap()).unwrap();
    write_private(&setup.keys_file(), r#"{"version": 2}"#);
    let ran = setup.run(&["login", "--port", &port_arg(port)]);
    assert_eq!(ran.code, EXIT_USAGE, "{ran:?}");
    assert!(
        ran.err.contains("Cannot log in with saved keys: ")
            && ran.err.contains(
                "Remove that file with `tradesmart logout --forget-keys` (it removes every saved key there and the \
                 saved login), or set TRADESMART_APP_KEY and TRADESMART_SECRET_KEY."
            ),
        "{}",
        ran.err
    );
    assert!(server.requests().is_empty());
    assert_eq!(
        std::fs::read_to_string(setup.keys_file()).unwrap(),
        r#"{"version": 2}"#
    );
}

/// The saved keys are read with the rules of the environment's platform: a file open to others is refused under
/// Posix rules and read under Windows rules (where the per-user profile folder protects it).
#[cfg(unix)]
#[test]
fn the_saved_keys_are_read_with_the_environments_platform_rules() {
    use std::os::unix::fs::PermissionsExt;
    for (platform, want) in [(Platform::Posix, EXIT_USAGE), (Platform::Windows, EXIT_OK)] {
        let server = TokenServer::start(200, &token_reply(CLIENT));
        let (mut setup, port) = browser_login(&server);
        setup.stdin.clear();
        setup.env.set_platform(platform);
        save_keys(&setup.keys_file(), CLIENT, &both(), Platform::Windows).unwrap();
        std::fs::set_permissions(setup.keys_file(), std::fs::Permissions::from_mode(0o644))
            .unwrap();
        let ran = setup.run(&["login", "--port", &port_arg(port)]);
        assert_eq!(ran.code, want, "{platform:?}: {ran:?}");
        let _ = setup.replies();
    }
}

#[test]
fn a_token_that_cannot_be_saved_fails_with_the_advice() {
    let server = TokenServer::start(200, &token_reply(CLIENT));
    let (setup, port) = browser_login(&server);
    // A folder where the token file should be.
    std::fs::create_dir_all(setup.token_file()).unwrap();
    let ran = setup.run(&["login", "--port", &port_arg(port)]);
    assert_eq!(ran.code, EXIT_FAILED, "{ran:?}");
    assert!(
        ran.err.contains(&format!(
            "Logged in, but the token could not be saved to {} (",
            setup.token_file().display()
        )) && ran.err.contains(
            "). Choose another file with --token-file PATH and run `tradesmart login` again (the login code is \
             single-use)."
        ),
        "{}",
        ran.err
    );
    assert!(!setup.keys_file().exists());
}

// ---- the runtime ----

#[test]
fn run_inside_a_tokio_runtime_is_refused_with_exit_2() {
    let rt = tokio::runtime::Builder::new_current_thread()
        .build()
        .unwrap();
    let ran = rt.block_on(async { Setup::new().run(&["token-path"]) });
    assert_eq!(ran.code, EXIT_USAGE);
    assert_eq!(
        ran.err,
        "tradesmart::cli::run must not be called from inside a tokio runtime\n"
    );
    assert_eq!(ran.out, "");
}

// ---- the callback server on its own ----

/// A close (the deadline, or the code taken) that lands while the winning connection is still writing its 200 reply
/// neither loses the code nor cuts the reply: the browser was told the login succeeded, so the code is delivered.
#[test]
fn a_close_while_the_winning_reply_is_written_keeps_the_code() {
    let rt = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .unwrap();
    rt.block_on(async {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        // Each reply takes 150 ms to be written.
        let server = CallbackServer::start_with(listener, "127.0.0.1", Duration::from_millis(150));
        let browser = tokio::task::spawn_blocking(move || send(port, &redirect(port, CODE)));
        // The request was answered (the code claimed) but the reply is not written yet.
        let deadline = Instant::now() + Duration::from_secs(5);
        while !server.has_claimed() {
            assert!(Instant::now() < deadline, "the request never arrived");
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
        server.close().await;
        assert_eq!(
            server.take_code().as_deref().map(String::as_str),
            Some(CODE)
        );
        assert_eq!(
            browser.await.unwrap(),
            (
                200,
                "Login complete. You can close this window and return to the terminal.".to_owned()
            )
        );
        assert_eq!(rt_alive(), 0);
    });
}

/// An idle connection does not hold up `close()`: only the winning reply gets the grace.
#[test]
fn close_waits_only_for_the_winning_reply() {
    let rt = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .unwrap();
    rt.block_on(async {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        let server = CallbackServer::start(listener, "127.0.0.1");
        let _idle = tokio::net::TcpStream::connect(("127.0.0.1", port))
            .await
            .unwrap();
        tokio::time::sleep(Duration::from_millis(20)).await;
        let start = Instant::now();
        server.close().await;
        assert!(
            start.elapsed() < Duration::from_millis(200),
            "{:?}",
            start.elapsed()
        );
    });
}

/// Runs `f` with a callback server on a fresh port of a current-thread runtime, then closes it.
fn with_server<F, Fut>(listen_host: &str, f: F)
where
    F: FnOnce(u16, Arc<CallbackServer>) -> Fut,
    Fut: std::future::Future<Output = ()>,
{
    let rt = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .unwrap();
    rt.block_on(async {
        let listener = tokio::net::TcpListener::bind((listen_host, 0))
            .await
            .unwrap();
        let port = listener.local_addr().unwrap().port();
        let server = Arc::new(CallbackServer::start(listener, listen_host));
        f(port, server.clone()).await;
        server.close().await;
        assert_eq!(rt_alive(), 0);
    });
}

fn rt_alive() -> usize {
    tokio::runtime::Handle::current()
        .metrics()
        .num_alive_tasks()
}

/// `send` on a blocking thread, so the server keeps running on the test's runtime.
async fn send_async(port: u16, request: String) -> (u16, String) {
    tokio::task::spawn_blocking(move || send(port, &request))
        .await
        .unwrap()
}

#[test]
fn the_server_answers_each_kind_of_request() {
    with_server("127.0.0.1", |port, server| async move {
        let host = format!("127.0.0.1:{port}");
        assert_eq!(send_async(port, get("/x", &host, "")).await.0, 404);
        assert_eq!(
            send_async(port, get("/callback?code=", &host, "")).await,
            (400, "No authorisation code in the redirect.".to_owned())
        );
        assert_eq!(
            send_async(port, get("/callback/?code=%20A%2BB+C%20", &host, ""))
                .await
                .0,
            200
        );
        assert_eq!(
            server.take_code().as_deref().map(String::as_str),
            Some("A+B C")
        );
        assert_eq!(
            send_async(port, get("/callback?code=second", &host, "")).await,
            (
                409,
                "Login already received. You can close this window.".to_owned()
            )
        );
        assert!(
            server.take_code().is_none(),
            "the first code wins; the second is never used"
        );
    });
}

#[test]
fn an_idle_connection_opened_first_does_not_delay_the_redirect() {
    with_server("127.0.0.1", |port, server| async move {
        let idle = tokio::net::TcpStream::connect(("127.0.0.1", port))
            .await
            .unwrap();
        let half = tokio::net::TcpStream::connect(("127.0.0.1", port))
            .await
            .unwrap();
        let mut half = half;
        tokio::io::AsyncWriteExt::write_all(&mut half, b"GET /callback?code=x HTTP/1.1\r\n")
            .await
            .unwrap();
        let start = Instant::now();
        let (status, _) = send_async(port, redirect(port, CODE)).await;
        assert_eq!(status, 200);
        assert!(
            start.elapsed() < Duration::from_secs(1),
            "{:?}",
            start.elapsed()
        );
        assert_eq!(
            server.take_code().as_deref().map(String::as_str),
            Some(CODE)
        );
        drop((idle, half));
    });
}

#[test]
fn the_server_logs_nothing() {
    let (logs, _guard) = capture_logs();
    with_server("127.0.0.1", |port, server| async move {
        let _ = send_async(port, redirect(port, CODE)).await;
        let _ = send_async(port, get("/callback?code=other", "evil.example", "")).await;
        assert!(server.take_code().is_some());
    });
    assert_eq!(logs.text(), "");
}

#[test]
fn the_server_reports_each_refusal_once() {
    with_server("127.0.0.1", |port, server| async move {
        let host = format!("127.0.0.1:{port}");
        for _ in 0..2 {
            assert_eq!(
                send_async(port, get("/callback?code=a", "evil.example", ""))
                    .await
                    .0,
                400
            );
            assert_eq!(
                send_async(
                    port,
                    get("/callback?code=a", &host, "Sec-Fetch-Mode: cors\r\n")
                )
                .await
                .0,
                400
            );
        }
        assert_eq!(server.take_notes().len(), 2);
        assert!(server.take_notes().is_empty());
        assert!(server.take_code().is_none());
    });
}

#[test]
fn closing_ends_every_connection_and_frees_the_port() {
    let rt = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .unwrap();
    let port = rt.block_on(async {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        let server = CallbackServer::start(listener, "127.0.0.1");
        let idle = tokio::net::TcpStream::connect(("127.0.0.1", port))
            .await
            .unwrap();
        tokio::time::sleep(Duration::from_millis(50)).await;
        let start = Instant::now();
        server.close().await;
        assert!(start.elapsed() < Duration::from_secs(2));
        assert_eq!(rt_alive(), 0);
        drop(idle);
        port
    });
    drop(rt);
    StdListener::bind(("127.0.0.1", port)).unwrap();
}

// ---- helpers: host and fetch checks, pasted codes, shell texts, the browser ----

#[test]
fn the_host_check() {
    for (header, listen, ok) in [
        ("127.0.0.1:8080", "127.0.0.1", true),
        ("127.0.0.1", "127.0.0.1", true),
        ("LOCALHOST:1", "127.0.0.1", true),
        ("[::1]:8080", "127.0.0.1", true),
        ("192.168.1.5:8080", "192.168.1.5", true),
        ("192.168.1.5:8080", "0.0.0.0", false),
        ("evil.example", "127.0.0.1", false),
        ("127.0.0.1.evil.example", "127.0.0.1", false),
        ("127.0.0.1:123456", "127.0.0.1", false),
        ("127.0.0.1:", "127.0.0.1", false),
        ("", "127.0.0.1", false),
        ("user@127.0.0.1", "127.0.0.1", false),
    ] {
        assert_eq!(host_allowed(Some(header), listen), ok, "{header} {listen}");
    }
    assert!(!host_allowed(None, "127.0.0.1"));
}

#[test]
fn the_page_load_check() {
    for (mode, dest, refused) in [
        (None, None, false),
        (Some("navigate"), Some("document"), false),
        (Some(" Navigate "), Some("DOCUMENT"), false),
        (Some("no-cors"), None, true),
        (None, Some("image"), true),
        (Some("navigate"), Some("iframe"), true),
    ] {
        assert_eq!(not_a_navigation(mode, dest), refused, "{mode:?} {dest:?}");
    }
}

#[test]
fn a_pasted_code_or_url() {
    for (text, want) in [
        ("  abc  ", Some("abc")),
        ("", None),
        ("   ", None),
        ("http://127.0.0.1:8080/callback?code=abc", Some("abc")),
        (
            "http://127.0.0.1:8080/callback?x=1&code=a%2Bb#frag",
            Some("a+b"),
        ),
        ("http://127.0.0.1:8080/callback?code=", None),
        ("http://127.0.0.1:8080/callback", None),
        ("?code=abc", Some("abc")),
        ("/callback?code=abc", Some("abc")),
        ("code=abc&x=1", Some("abc")),
        ("code=%20abc%20", Some("abc")),
    ] {
        assert_eq!(extract_code(text).as_deref(), want, "{text}");
    }
}

#[test]
fn the_shell_texts() {
    assert_eq!(posix_quote("/a b/it's"), r"'/a b/it'\''s'");
    assert_eq!(powershell_quote("C:\\it's"), "'C:\\it''s'");
    assert_eq!(powershell_quote("a\u{2019}b"), "'a\u{2019}\u{2019}b'");
    assert_eq!(
        env_hints("/x/t.json", Platform::Posix, "TRADESMART_TOKEN_FILE"),
        ["export TRADESMART_TOKEN_FILE='/x/t.json'"]
    );
    assert_eq!(
        env_hints("C:\\x\\t.json", Platform::Windows, "TRADESMART_TOKEN_FILE"),
        [
            "PowerShell: $env:TRADESMART_TOKEN_FILE = 'C:\\x\\t.json'",
            "cmd:        set \"TRADESMART_TOKEN_FILE=C:\\x\\t.json\""
        ]
    );
    assert_eq!(
        env_hints(
            "C:\\100%\\t.json",
            Platform::Windows,
            "TRADESMART_TOKEN_FILE"
        )[1],
        "cmd:        (this path cannot be quoted safely for cmd; use PowerShell)"
    );
    assert_eq!(
        command_arg("/a b", Platform::Posix),
        ("'/a b'".to_owned(), false)
    );
    assert_eq!(
        command_arg("C:\\a b", Platform::Windows),
        ("\"C:\\a b\"".to_owned(), false)
    );
    assert_eq!(
        command_arg("C:\\$x", Platform::Windows),
        ("'C:\\$x'".to_owned(), true)
    );
    assert_eq!(
        quoted_arg("SYNTH-01_a.b", Platform::Posix).0,
        "SYNTH-01_a.b"
    );
    assert_eq!(quoted_arg("a b", Platform::Posix).0, "'a b'");
    assert_eq!(quoted_arg("", Platform::Windows).0, "\"\"");
}

#[test]
fn the_browser_opener_of_each_system() {
    let url = "http://127.0.0.1:9/authorize?client_id=x&y=1";
    let mut env = test_env();
    let rundll = |program: &str| {
        Some((
            program.to_owned(),
            vec!["url.dll,FileProtocolHandler".to_owned(), url.to_owned()],
        ))
    };
    // Windows: the system's own rundll32, never one found first on the search path; plain `rundll32` only without
    // SystemRoot.
    env.set("SystemRoot", r"C:\Windows");
    assert_eq!(
        browser::browser_command("windows", &env, url),
        rundll(r"C:\Windows\System32\rundll32.exe")
    );
    env.set("SystemRoot", r"D:\WINNT\ ");
    assert_eq!(
        browser::browser_command("windows", &env, url),
        rundll(r"D:\WINNT\System32\rundll32.exe")
    );
    env.set("SystemRoot", "  ");
    assert_eq!(
        browser::browser_command("windows", &env, url),
        rundll("rundll32")
    );
    env.remove("SystemRoot");
    assert_eq!(
        browser::browser_command("windows", &env, url),
        rundll("rundll32")
    );
    assert_eq!(
        browser::browser_command("macos", &env, url),
        Some(("open".to_owned(), vec![url.to_owned()]))
    );
    assert_eq!(
        browser::browser_command("linux", &env, url),
        None,
        "no display"
    );
    env.set("WAYLAND_DISPLAY", "wayland-0");
    assert_eq!(
        browser::browser_command("linux", &env, url),
        Some(("xdg-open".to_owned(), vec![url.to_owned()]))
    );
    env.remove("WAYLAND_DISPLAY");
    env.set("DISPLAY", "");
    assert_eq!(browser::browser_command("freebsd", &env, url), None);
    env.set("DISPLAY", ":0");
    assert!(browser::browser_command("freebsd", &env, url).is_some());
}

// ---- source rules ----

fn cli_sources() -> Vec<(PathBuf, String)> {
    let dir = Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("src")
        .join("cli");
    std::fs::read_dir(&dir)
        .unwrap()
        .map(|e| e.unwrap().path())
        .filter(|p| p.file_name().is_some_and(|n| n != "cli_tests.rs"))
        .map(|p| {
            let text = std::fs::read_to_string(&p).unwrap();
            (p, text)
        })
        .collect()
}

/// Every token or key write and every check uses the environment's platform, never one named in the command.
#[test]
fn the_command_never_names_a_platform_of_its_own() {
    let posix = ["Platform::", "Posix"].concat();
    let windows = ["Platform::", "Windows"].concat();
    let sources = cli_sources();
    assert!(sources.len() >= 6, "{sources:?}");
    for (path, text) in &sources {
        assert!(
            !text.contains(&posix) && !text.contains(&windows),
            "{}",
            path.display()
        );
    }
    let login = sources
        .iter()
        .find(|(p, _)| p.ends_with("login.rs"))
        .unwrap();
    for call in ["write_token_file(", "save_keys(", "read_saved_keys("] {
        for (i, _) in login.1.match_indices(call) {
            let rest = &login.1[i..];
            let end = rest.find(';').unwrap();
            assert!(
                rest[..end].contains("platform()"),
                "{call} without the environment's platform"
            );
        }
    }
}

/// No signal handler and no print macro in the library's command: Ctrl+C reaches it only as an `Interrupt`.
#[test]
fn the_command_installs_no_signal_handler_and_never_prints_directly() {
    for (path, text) in cli_sources() {
        for banned in [
            "ctrl_c",
            "signal::",
            "println!",
            "eprintln!",
            "print!(",
            "eprint!(",
            "process::exit",
        ] {
            assert!(!text.contains(banned), "{banned} in {}", path.display());
        }
    }
}

// ---- the sandbox (contract §6.6 and §6.8): --sandbox, TRADESMART_ENVIRONMENT, the sandbox variables, token file and
// saved keys, and the refusals to save over or remove the other environment's login ----

const SANDBOX_FIRST_LINE: &str =
    "SANDBOX: logging in to the TradeSmart sandbox (UAT), not your live account.";
const SANDBOX_ACCESS_HINT: &str =
    "No sandbox access yet? Email support@tradesmartonline.in or call 022 6120 8000.";
const SAVED_TOKEN: &str = "synthetic-saved-token";

impl Setup {
    /// A setup whose REST address is `server` and whose login page is left at its default (the environment replaces
    /// it), so a sandbox login prints the sandbox address.
    fn sandbox_with(server: &TokenServer, input: &str) -> Self {
        let mut setup = Setup::new().with_server(server).input(input);
        setup.config.authorize_url = ClientConfig::default().authorize_url;
        setup
    }

    /// The sandbox token file the command uses by default.
    fn sandbox_token_file(&self) -> PathBuf {
        crate::token::resolve_token_path(&self.env, Environment::Sandbox).unwrap()
    }

    /// Saves a login of `environment` for `client_id` at `path`.
    fn save_login(&self, path: &Path, client_id: &str, environment: Environment) {
        let issued = crate::client::utc_now().with_timezone(&IST);
        let login = crate::token::StoredLogin {
            client_id: client_id.to_owned(),
            access_token: Secret::new(SAVED_TOKEN),
            issued_at: issued,
            expires_at: crate::auth::next_expiry(&issued).unwrap(),
        };
        crate::token::store::write_token_file(path, &login, self.env.platform(), environment)
            .unwrap();
    }
}

/// The input of a sandbox login by paste: both keys, then the code.
fn paste_input() -> String {
    format!("{APP_KEY}\n{SECRET_KEY}\n{CODE}\n")
}

/// `path` as one argument of a command the CLI prints (quoted for the setup's shell).
fn arg_of(setup: &Setup, path: &Path) -> String {
    crate::shell::command_arg(&path.display().to_string(), setup.env.platform()).0
}

fn text_of(path: &Path) -> String {
    std::fs::read_to_string(path).unwrap()
}

fn sandbox_authorize_url() -> &'static str {
    crate::config::SANDBOX_AUTHORIZE_URL
}

#[test]
fn the_sandbox_flag_is_accepted_on_every_command() {
    for command in ["login", "token-path", "logout"] {
        let args = super::args::parse(vec![command.into(), "--sandbox".into()])
            .unwrap_or_else(|e| panic!("{command}: {e}"));
        assert!(args.sandbox, "{command}");
    }
    let args = super::args::parse(vec!["--sandbox".into()]).unwrap();
    assert!(args.sandbox && args.command == super::args::Command::Login);
    let err = super::args::parse(vec!["login".into(), "--sandbox=yes".into()])
        .err()
        .unwrap();
    assert!(err.contains("--sandbox takes no value"), "{err}");
    let ran = Setup::new().run(&["--help"]);
    assert_eq!(ran.code, EXIT_OK);
    for text in [
        "--sandbox",
        "TRADESMART_SANDBOX_TOKEN_FILE",
        "TRADESMART_SANDBOX_CLIENT_ID",
        "TRADESMART_SANDBOX_SECRET_KEY",
        "TRADESMART_ENVIRONMENT=sandbox",
    ] {
        assert!(ran.out.contains(text), "{text} not in {}", ran.out);
    }
}

#[test]
fn token_path_sandbox_prints_the_sandbox_path_beside_the_production_default() {
    let mut setup = Setup::new();
    setup.env.remove("TRADESMART_TOKEN_FILE");
    let production = crate::token::resolve_token_path(&setup.env, Environment::Production).unwrap();
    let ran = setup.run(&["token-path", "--sandbox"]);
    assert_eq!(ran.code, EXIT_OK, "{ran:?}");
    assert_eq!(
        ran.out.trim(),
        production
            .with_file_name("sandbox-token.json")
            .display()
            .to_string()
    );
    assert!(!ran.out.contains("SANDBOX:"), "the login's first line");
}

#[test]
fn token_path_sandbox_ignores_the_production_variable_and_honours_its_own() {
    // Only the production file variable set: the sandbox default, never the production variable's file.
    let setup = Setup::new();
    let ran = setup.run(&["token-path", "--sandbox"]);
    assert_eq!(ran.code, EXIT_OK, "{ran:?}");
    assert_eq!(
        ran.out.trim(),
        setup.sandbox_token_file().display().to_string()
    );
    assert_ne!(ran.out.trim(), setup.token_file().display().to_string());

    let mut setup = Setup::new();
    let mine = setup.env.root().join("mine-sandbox.json");
    setup
        .env
        .set("TRADESMART_SANDBOX_TOKEN_FILE", mine.to_str().unwrap());
    let ran = setup.run(&["token-path", "--sandbox"]);
    assert_eq!(ran.out.trim(), mine.display().to_string());

    let setup = Setup::new();
    let ran = setup.run(&["token-path", "--sandbox", "--token-file", "named.json"]);
    assert_eq!(
        ran.out.trim(),
        setup.env.cwd().join("named.json").display().to_string()
    );
}

#[test]
fn a_sandbox_login_by_paste_prints_the_sandbox_texts() {
    let server = TokenServer::start(200, &token_reply(CLIENT));
    let mut setup = Setup::sandbox_with(&server, &paste_input());
    setup.env.set("TRADESMART_SANDBOX_CLIENT_ID", CLIENT);
    let ran = setup.run(&["login", "--sandbox", "--no-browser"]);
    assert_eq!(ran.code, EXIT_OK, "{ran:?}");
    assert_eq!(server.requests().len(), 1);
    assert_eq!(
        ran.out.lines().next(),
        Some(SANDBOX_FIRST_LINE),
        "{}",
        ran.out
    );
    let token_file = setup.sandbox_token_file();
    for want in [
        "Sandbox app key: ".to_owned(),
        "Sandbox secret key: ".to_owned(),
        format!(
            "Open this URL in a browser and log in:\n{}?client_id={APP_KEY}\n",
            sandbox_authorize_url()
        ),
        "Logged in to the SANDBOX as Synthetic User (SYNTH01).\n".to_owned(),
        format!(
            "Saved to {}; TradeSmart::from_env() uses it when the config sets environment sandbox or \
             TRADESMART_ENVIRONMENT=sandbox.\n",
            token_file.display()
        ),
        "Remove the saved login with `tradesmart logout --sandbox`.\n".to_owned(),
    ] {
        assert!(ran.out.contains(&want), "{want:?} not in {}", ran.out);
    }
    assert!(
        !ran.out.contains(SANDBOX_ACCESS_HINT),
        "a login that gave its client id is not told how to get access:\n{}",
        ran.out
    );
    assert!(
        !ran.out.contains("No TradeSmart account yet?"),
        "{}",
        ran.out
    );
    assert!(!ran.out.contains("Logged in as"), "{}", ran.out);
    let saved = read_token_file(
        &token_file,
        crate::client::utc_now(),
        setup.env.platform(),
        Environment::Sandbox,
    )
    .unwrap()
    .unwrap();
    assert_eq!(saved.client_id, CLIENT);
    assert_eq!(saved.access_token.expose(), TOKEN);
    assert!(
        text_of(&token_file).contains("\"environment\": \"sandbox\""),
        "the sandbox token file lacks its environment field"
    );
    assert!(
        !setup.token_file().exists(),
        "the production file was written"
    );
    // The keys went to the sandbox's file, beside the token file in use.
    let keys_file = crate::token::keys::key_file_path(&token_file, Environment::Sandbox);
    assert_eq!(
        keys_file.file_name().unwrap().to_str().unwrap(),
        "sandbox-credentials.json"
    );
    let keys = read_saved_keys(&keys_file, CLIENT, setup.env.platform())
        .unwrap()
        .unwrap();
    assert_eq!(keys.app_key.as_deref(), Some(APP_KEY));
    assert!(!token_file.with_file_name(KEY_FILE_NAME).exists());
    assert_no_secret(&ran);
}

#[test]
fn the_first_login_hint_is_shown_only_on_a_first_sandbox_login() {
    // The input ends at the client id prompt.
    let setup = Setup::new();
    let ran = setup.run(&["login", "--sandbox"]);
    assert_eq!(ran.code, EXIT_USAGE, "{ran:?}");
    assert_eq!(ran.out.lines().next(), Some(SANDBOX_FIRST_LINE));
    assert!(ran.out.contains(SANDBOX_ACCESS_HINT), "{}", ran.out);
    assert!(
        ran.err
            .contains("No client id given: pass --client-id or set TRADESMART_SANDBOX_CLIENT_ID."),
        "{}",
        ran.err
    );
    assert!(!ran.err.contains("TRADESMART_CLIENT_ID"), "{}", ran.err);

    let again = Setup::new();
    again.save_login(&again.sandbox_token_file(), CLIENT, Environment::Sandbox);
    let ran = again.run(&["login", "--sandbox"]);
    assert_eq!(ran.code, EXIT_USAGE, "{ran:?}");
    assert!(
        !ran.out.contains("No sandbox access yet?"),
        "a returning user is told again:\n{}",
        ran.out
    );
    assert_eq!(ran.out.lines().next(), Some(SANDBOX_FIRST_LINE));
}

#[test]
fn the_sandbox_login_reads_only_the_sandbox_variables() {
    let server = TokenServer::start(200, &token_reply(CLIENT));
    let mut setup = Setup::sandbox_with(&server, &format!("{CODE}\n"));
    for (name, value) in [
        ("TRADESMART_CLIENT_ID", "PRODID1"),
        ("TRADESMART_APP_KEY", "production-app-key-1"),
        ("TRADESMART_SECRET_KEY", "production-secret-1"),
        ("TRADESMART_SANDBOX_CLIENT_ID", CLIENT),
        ("TRADESMART_SANDBOX_APP_KEY", APP_KEY),
        ("TRADESMART_SANDBOX_SECRET_KEY", SECRET_KEY),
    ] {
        setup.env.set(name, value);
    }
    let ran = setup.run(&["login", "--sandbox", "--no-browser"]);
    assert_eq!(ran.code, EXIT_OK, "{ran:?}");
    // The one exchange carries the checksum of the sandbox keys.
    assert_eq!(server.requests().len(), 1);
    let sandbox_sum = compute_checksum(APP_KEY, SECRET_KEY, CODE).unwrap();
    let production_sum =
        compute_checksum("production-app-key-1", "production-secret-1", CODE).unwrap();
    assert!(server.requests()[0].contains(&sandbox_sum));
    assert!(!server.requests()[0].contains(&production_sum));
    assert!(ran.out.contains(&format!(
        "Open this URL in a browser and log in:\n{}?client_id={APP_KEY}\n",
        sandbox_authorize_url()
    )));
    let all = ran.all();
    assert!(!all.contains("production-app-key-1") && !all.contains("production-secret-1"));
    assert!(
        !crate::token::keys::key_file_path(&setup.sandbox_token_file(), Environment::Sandbox)
            .exists(),
        "keys from the environment were saved"
    );
}

#[test]
fn the_variable_selects_the_sandbox_and_a_bad_one_is_a_usage_error() {
    let server = TokenServer::start(200, &token_reply(CLIENT));
    let mut setup = Setup::sandbox_with(&server, &paste_input());
    setup.env.set("TRADESMART_ENVIRONMENT", " Sandbox ");
    setup.env.set("TRADESMART_SANDBOX_CLIENT_ID", CLIENT);
    let ran = setup.run(&["login", "--no-browser"]);
    assert_eq!(ran.code, EXIT_OK, "{ran:?}");
    for want in [
        SANDBOX_FIRST_LINE,
        "Logged in to the SANDBOX as ",
        sandbox_authorize_url(),
    ] {
        assert!(ran.out.contains(want), "{want}: {}", ran.out);
    }

    for command in ["login", "token-path", "logout"] {
        let mut bad = Setup::new();
        bad.env.set("TRADESMART_ENVIRONMENT", "uat");
        let ran = bad.run(&[command]);
        assert_eq!(ran.code, EXIT_USAGE, "{command}: {ran:?}");
        assert!(
            ran.err
                .contains("TRADESMART_ENVIRONMENT must be 'production' or 'sandbox'"),
            "{command}: {}",
            ran.err
        );
        assert_eq!(ran.out, "", "{command}");
    }
    let mut other = Setup::new();
    other.env.set("TRADESMART_ENVIRONMENT", "production");
    let ran = other.run(&["token-path"]);
    assert_eq!(ran.code, EXIT_OK);
    assert_eq!(ran.out.trim(), other.token_file().display().to_string());
}

#[test]
fn the_sandbox_flag_conflicts_with_the_production_variable() {
    for command in ["login", "token-path", "logout"] {
        let server = TokenServer::start(200, &token_reply(CLIENT));
        let mut setup = Setup::sandbox_with(&server, &paste_input());
        setup.env.set("TRADESMART_ENVIRONMENT", "production");
        let ran = setup.run(&[command, "--sandbox"]);
        assert_eq!(ran.code, EXIT_USAGE, "{command}: {ran:?}");
        assert_eq!(
            ran.err.trim(),
            "--sandbox conflicts with TRADESMART_ENVIRONMENT=production; remove one",
            "{command}"
        );
        assert_eq!(ran.out, "", "{command}");
        assert!(server.requests().is_empty(), "{command}");
    }
}

#[test]
fn login_sandbox_refuses_production_file() {
    for case in ["the default sandbox file", "--token-file copied.json"] {
        let server = TokenServer::start(200, &token_reply(CLIENT));
        let mut setup = Setup::sandbox_with(&server, &paste_input());
        setup.env.set("TRADESMART_SANDBOX_CLIENT_ID", CLIENT);
        let (args, path): (Vec<&str>, PathBuf) = if case.starts_with("--") {
            (
                vec![
                    "login",
                    "--sandbox",
                    "--no-browser",
                    "--token-file",
                    "copied.json",
                ],
                setup.env.cwd().join("copied.json"),
            )
        } else {
            (
                vec!["login", "--sandbox", "--no-browser"],
                setup.sandbox_token_file(),
            )
        };
        // A copy of the production login: no environment field.
        setup.save_login(&path, "PRODID1", Environment::Production);
        let before = text_of(&path);

        let ran = setup.run(&args);
        assert_eq!(ran.code, EXIT_USAGE, "{case}: {ran:?}");
        assert_eq!(
            ran.out,
            format!("{SANDBOX_FIRST_LINE}\n"),
            "{case}: stdout is exactly the first line"
        );
        assert_eq!(
            ran.err.trim(),
            format!(
                "{} holds a production login; use another --token-file, or remove it with: tradesmart logout \
                 --token-file {}",
                path.display(),
                arg_of(&setup, &path)
            ),
            "{case}"
        );
        assert!(server.requests().is_empty(), "{case}: a request was sent");
        assert_eq!(
            text_of(&path),
            before,
            "{case}: the production login was overwritten"
        );
        assert!(!ran.all().contains(SAVED_TOKEN), "{case}");
    }
}

#[test]
fn login_production_refuses_a_sandbox_file() {
    let server = TokenServer::start(200, &token_reply(CLIENT));
    let mut setup = Setup::new().with_server(&server).input(&paste_input());
    setup.env.set("TRADESMART_CLIENT_ID", CLIENT);
    setup.save_login(&setup.token_file(), "SANDID1", Environment::Sandbox);
    let before = text_of(&setup.token_file());
    let ran = setup.run(&["login", "--no-browser"]);
    assert_eq!(ran.code, EXIT_USAGE, "{ran:?}");
    assert_eq!(
        ran.err.trim(),
        format!(
            "{} holds a sandbox login; use another --token-file, or remove it with: tradesmart logout --sandbox \
             --token-file {}",
            setup.token_file().display(),
            arg_of(&setup, &setup.token_file())
        )
    );
    assert!(server.requests().is_empty());
    assert_eq!(text_of(&setup.token_file()), before);
}

#[test]
fn login_sandbox_saves_over_a_file_whose_environment_cannot_be_read() {
    for (name, content) in [
        ("not JSON", "{nope"),
        (
            "unknown environment",
            r#"{"client_id": "X", "environment": "uat"}"#,
        ),
    ] {
        let server = TokenServer::start(200, &token_reply(CLIENT));
        let mut setup = Setup::sandbox_with(&server, &paste_input());
        setup.env.set("TRADESMART_SANDBOX_CLIENT_ID", CLIENT);
        let path = setup.sandbox_token_file();
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        write_private(&path, content);
        let ran = setup.run(&["login", "--sandbox", "--no-browser"]);
        assert_eq!(ran.code, EXIT_OK, "{name}: {ran:?}");
        let saved = read_token_file(
            &path,
            crate::client::utc_now(),
            setup.env.platform(),
            Environment::Sandbox,
        );
        assert!(saved.unwrap().is_some(), "{name}: the login was not saved");
    }
}

#[test]
fn logout_sandbox_removes_only_the_sandbox_file() {
    let setup = Setup::new();
    setup.save_login(&setup.token_file(), CLIENT, Environment::Production);
    setup.save_login(&setup.sandbox_token_file(), CLIENT, Environment::Sandbox);
    let ran = setup.run(&["logout", "--sandbox"]);
    assert_eq!(ran.code, EXIT_OK, "{ran:?}");
    assert!(
        ran.out.contains(&format!(
            "Removed the saved login at {}",
            setup.sandbox_token_file().display()
        )),
        "{}",
        ran.out
    );
    assert!(!setup.sandbox_token_file().exists());
    assert!(
        setup.token_file().exists(),
        "the production login was removed"
    );
}

#[test]
fn production_logout_removes_a_copied_production_login_at_the_sandbox_path() {
    // The way out the sandbox guide gives for a copied token.json.
    let setup = Setup::new();
    setup.save_login(&setup.token_file(), CLIENT, Environment::Production);
    setup.save_login(&setup.sandbox_token_file(), CLIENT, Environment::Production);
    let copy = setup.sandbox_token_file();
    let ran = setup.run(&["logout", "--token-file", copy.to_str().unwrap()]);
    assert_eq!(ran.code, EXIT_OK, "{ran:?}");
    assert!(!copy.exists(), "the copy was not removed");
    assert!(
        setup.token_file().exists(),
        "the production login was removed"
    );
}

#[test]
fn logout_refuses_the_other_environments_file_and_removes_nothing() {
    for (args, held, sandbox_command) in [
        (
            vec!["logout", "--sandbox", "--forget-keys"],
            Environment::Production,
            true,
        ),
        (vec!["logout", "--forget-keys"], Environment::Sandbox, false),
    ] {
        let setup = Setup::new();
        let path = if sandbox_command {
            setup.sandbox_token_file()
        } else {
            setup.token_file()
        };
        setup.save_login(&path, CLIENT, held);
        let keys = crate::token::keys::key_file_path(&path, held);
        save_keys(&keys, CLIENT, &both(), setup.env.platform()).unwrap();
        let ran = setup.run(&args);
        assert_eq!(ran.code, EXIT_FAILED, "{args:?}: {ran:?}");
        assert_eq!(
            ran.err.trim(),
            format!(
                "{} holds a {held} login; not removed; remove it with: {} --token-file {}",
                path.display(),
                crate::environments::logout_command(held),
                arg_of(&setup, &path)
            ),
            "{args:?}"
        );
        assert!(path.exists() && keys.exists(), "{args:?} removed a file");
    }
}

#[test]
fn the_sandbox_token_file_hints_name_the_sandbox_variable_and_command() {
    let server = TokenServer::start(200, &token_reply(CLIENT));
    let mut setup = Setup::sandbox_with(&server, &paste_input());
    setup.env.set("TRADESMART_SANDBOX_CLIENT_ID", CLIENT);
    let path = setup.env.root().join("elsewhere").join("box.json");
    let ran = setup.run(&[
        "login",
        "--sandbox",
        "--no-browser",
        "--token-file",
        path.to_str().unwrap(),
    ]);
    assert_eq!(ran.code, EXIT_OK, "{ran:?}");
    for want in [
        "set TRADESMART_SANDBOX_TOKEN_FILE in the environment of your scripts:",
        "Remove the saved login with `tradesmart logout --sandbox --token-file ",
        "TRADESMART_SANDBOX_TOKEN_FILE=",
        "Forget them with `tradesmart logout --sandbox --token-file ",
    ] {
        assert!(ran.out.contains(want), "{want:?} not in {}", ran.out);
    }
    assert!(
        !ran.out.contains("set TRADESMART_TOKEN_FILE"),
        "{}",
        ran.out
    );
    assert!(
        !ran.out.contains("export TRADESMART_TOKEN_FILE"),
        "{}",
        ran.out
    );
    assert!(
        path.with_file_name("sandbox-credentials.json").exists(),
        "the keys are not beside the token file in sandbox-credentials.json"
    );
}

#[test]
fn the_sandbox_failure_hints_name_the_sandbox_command() {
    // No code received: the paste prompt gets an empty line.
    let server = TokenServer::start(200, &token_reply(CLIENT));
    let mut setup = Setup::sandbox_with(&server, &format!("{APP_KEY}\n{SECRET_KEY}\n\n"));
    setup.env.set("TRADESMART_SANDBOX_CLIENT_ID", CLIENT);
    let ran = setup.run(&["login", "--sandbox", "--no-browser"]);
    assert_eq!(ran.code, EXIT_FAILED, "{ran:?}");
    assert!(
        ran.err.contains("run `tradesmart login --sandbox` again."),
        "{}",
        ran.err
    );

    // An unwritable token file: the code is single-use.
    let server = TokenServer::start(200, &token_reply(CLIENT));
    let mut blocked = Setup::sandbox_with(&server, &format!("{CODE}\n"));
    for (name, value) in [
        ("TRADESMART_SANDBOX_CLIENT_ID", CLIENT),
        ("TRADESMART_SANDBOX_APP_KEY", APP_KEY),
        ("TRADESMART_SANDBOX_SECRET_KEY", SECRET_KEY),
    ] {
        blocked.env.set(name, value);
    }
    let file = blocked.env.root().join("blocker");
    std::fs::write(&file, "x").unwrap();
    let target = file.join("t.json");
    let ran = blocked.run(&[
        "login",
        "--sandbox",
        "--no-browser",
        "--token-file",
        target.to_str().unwrap(),
    ]);
    assert_eq!(ran.code, EXIT_FAILED, "{ran:?}");
    assert!(
        ran.err
            .contains("run `tradesmart login --sandbox` again (the login code is single-use)."),
        "{}",
        ran.err
    );
}

#[test]
fn a_sandbox_credentials_link_to_the_production_keys_is_refused() {
    let setup = Setup::new().input(&paste_input());
    let dir = setup.sandbox_token_file().parent().unwrap().to_path_buf();
    std::fs::create_dir_all(&dir).unwrap();
    let target = dir.join(KEY_FILE_NAME);
    save_keys(&target, CLIENT, &both(), setup.env.platform()).unwrap();
    if !try_symlink(&target, &dir.join("sandbox-credentials.json")) {
        return cannot_run("the host cannot create symbolic links (Windows without the privilege)");
    }
    let before = text_of(&target);
    let mut setup = setup;
    setup.env.set("TRADESMART_SANDBOX_CLIENT_ID", CLIENT);
    let ran = setup.run(&["login", "--sandbox", "--no-browser"]);
    assert_eq!(ran.code, EXIT_USAGE, "{ran:?}");
    assert!(
        ran.err.contains("Cannot use the saved keys: "),
        "{}",
        ran.err
    );
    assert_eq!(
        text_of(&target),
        before,
        "the production keys were changed through the link"
    );
}

#[cfg(unix)]
#[test]
fn the_other_environments_file_with_open_permissions_is_still_refused() {
    use std::os::unix::fs::PermissionsExt;
    let open = |setup: &Setup, path: &Path, client_id: &str, environment: Environment| {
        setup.save_login(path, client_id, environment);
        std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o644)).unwrap();
    };
    // login --sandbox over a world-readable production file: refused, exit 2, nothing sent, file unchanged.
    let server = TokenServer::start(200, &token_reply(CLIENT));
    let mut setup = Setup::sandbox_with(&server, &paste_input());
    setup.env.set("TRADESMART_SANDBOX_CLIENT_ID", CLIENT);
    let path = setup.env.cwd().join("copied.json");
    open(&setup, &path, "PRODID1", Environment::Production);
    let before = text_of(&path);
    let ran = setup.run(&[
        "login",
        "--sandbox",
        "--no-browser",
        "--token-file",
        "copied.json",
    ]);
    assert_eq!(ran.code, EXIT_USAGE, "{ran:?}");
    assert_eq!(
        ran.err.trim(),
        format!(
            "{} holds a production login; use another --token-file, or remove it with: tradesmart logout \
             --token-file {}",
            path.display(),
            arg_of(&setup, &path)
        )
    );
    assert!(server.requests().is_empty());
    assert_eq!(text_of(&path), before);
    // logout --sandbox of it: refused, exit 1, the file stays.
    let out = Setup::new();
    open(&out, &path, "PRODID1", Environment::Production);
    let ran = out.run(&[
        "logout",
        "--sandbox",
        "--token-file",
        path.to_str().unwrap(),
    ]);
    assert_eq!(ran.code, EXIT_FAILED, "{ran:?}");
    assert_eq!(
        ran.err.trim(),
        format!(
            "{} holds a production login; not removed; remove it with: tradesmart logout --token-file {}",
            path.display(),
            arg_of(&out, &path)
        )
    );
    assert!(path.exists(), "the production file was removed");
    // And the other way: a world-readable sandbox file in production.
    let prod = Setup::new();
    open(&prod, &prod.token_file(), "SANDID1", Environment::Sandbox);
    let ran = prod.run(&["logout"]);
    assert_eq!(ran.code, EXIT_FAILED, "{ran:?}");
    assert_eq!(
        ran.err.trim(),
        format!(
            "{} holds a sandbox login; not removed; remove it with: tradesmart logout --sandbox --token-file {}",
            prod.token_file().display(),
            arg_of(&prod, &prod.token_file())
        )
    );
    assert!(prod.token_file().exists(), "the sandbox file was removed");
}

// ---- the environment variable's notes, the sandbox prompts and the refusals' removal commands ----

const VARIABLE_NOTE_LINE: &str = "(selected by TRADESMART_ENVIRONMENT=sandbox; unset it, or set it to production, for your live account)";

#[test]
fn the_refusals_say_to_unset_the_variable_whenever_it_is_set() {
    // `--sandbox` together with TRADESMART_ENVIRONMENT=sandbox: the removal command is production's, which cannot
    // run while the variable is set.
    let server = TokenServer::start(200, &token_reply(CLIENT));
    let mut setup = Setup::sandbox_with(&server, &paste_input());
    setup.env.set("TRADESMART_SANDBOX_CLIENT_ID", CLIENT);
    setup.env.set("TRADESMART_ENVIRONMENT", "sandbox");
    let path = setup.sandbox_token_file();
    setup.save_login(&path, "PRODID1", Environment::Production);
    let ran = setup.run(&["login", "--sandbox", "--no-browser"]);
    assert_eq!(ran.code, EXIT_USAGE, "{ran:?}");
    assert_eq!(
        ran.err.trim(),
        format!(
            "{} holds a production login; use another --token-file, or remove it with: tradesmart logout \
             --token-file {} (unset TRADESMART_ENVIRONMENT first)",
            path.display(),
            arg_of(&setup, &path)
        )
    );
    assert!(server.requests().is_empty());

    // TRADESMART_ENVIRONMENT=production and a sandbox file: logout refuses with the suffix.
    let mut setup = Setup::new();
    setup.env.set("TRADESMART_ENVIRONMENT", "production");
    setup.save_login(&setup.token_file(), CLIENT, Environment::Sandbox);
    let ran = setup.run(&["logout"]);
    assert_eq!(ran.code, EXIT_FAILED, "{ran:?}");
    assert_eq!(
        ran.err.trim(),
        format!(
            "{} holds a sandbox login; not removed; remove it with: tradesmart logout --sandbox --token-file {} \
             (unset TRADESMART_ENVIRONMENT first)",
            setup.token_file().display(),
            arg_of(&setup, &setup.token_file())
        )
    );
    assert!(setup.token_file().exists());
}

#[test]
fn the_powershell_mark_follows_a_removal_command_quoted_for_powershell_only() {
    let mut setup = Setup::new();
    setup.env.set_platform(Platform::Windows);
    let path = setup.env.root().join("$box.json");
    setup.save_login(&path, CLIENT, Environment::Sandbox);
    let ran = setup.run(&["logout", "--token-file", path.to_str().unwrap()]);
    assert_eq!(ran.code, EXIT_FAILED, "{ran:?}");
    let (arg, powershell_only) = command_arg(&path.display().to_string(), Platform::Windows);
    assert!(powershell_only);
    assert_eq!(
        ran.err.trim(),
        format!(
            "{} holds a sandbox login; not removed; remove it with: tradesmart logout --sandbox --token-file {arg} \
             (PowerShell)",
            path.display()
        )
    );
}

#[test]
fn the_forget_hints_carry_the_powershell_mark() {
    let server = TokenServer::start(200, &token_reply(CLIENT));
    let mut setup = Setup::sandbox_with(&server, &paste_input());
    setup.env.set("TRADESMART_SANDBOX_CLIENT_ID", CLIENT);
    setup.env.set_platform(Platform::Windows);
    let path = setup.env.root().join("$box.json");
    let ran = setup.run(&[
        "login",
        "--sandbox",
        "--no-browser",
        "--token-file",
        path.to_str().unwrap(),
    ]);
    assert_eq!(ran.code, EXIT_OK, "{ran:?}");
    let (arg, _) = command_arg(&path.display().to_string(), Platform::Windows);
    for want in [
        format!(
            "Remove the saved login with `tradesmart logout --sandbox --token-file {arg}` (PowerShell)."
        ),
        format!(
            "Forget them with `tradesmart logout --sandbox --token-file {arg} --forget-keys --client-id SYNTH01` \
             (PowerShell)."
        ),
        "Saved to ".to_owned()
            + &path.display().to_string()
            + ". For TradeSmart::from_env() to use this file when the config sets environment sandbox or \
               TRADESMART_ENVIRONMENT=sandbox, set TRADESMART_SANDBOX_TOKEN_FILE",
    ] {
        assert!(ran.out.contains(&want), "{want:?} not in {}", ran.out);
    }
}

#[test]
fn the_variable_note_follows_the_sandbox_first_line_of_login() {
    let server = TokenServer::start(200, &token_reply(CLIENT));
    let mut setup = Setup::sandbox_with(&server, &paste_input());
    setup.env.set("TRADESMART_SANDBOX_CLIENT_ID", CLIENT);
    setup.env.set("TRADESMART_ENVIRONMENT", "sandbox");
    let ran = setup.run(&["login", "--no-browser"]);
    assert_eq!(ran.code, EXIT_OK, "{ran:?}");
    let mut lines = ran.out.lines();
    assert_eq!(lines.next(), Some(SANDBOX_FIRST_LINE), "{}", ran.out);
    assert_eq!(lines.next(), Some(VARIABLE_NOTE_LINE), "{}", ran.out);

    // `--sandbox` chose the sandbox (the variable too): no note.
    let server = TokenServer::start(200, &token_reply(CLIENT));
    let mut setup = Setup::sandbox_with(&server, &paste_input());
    setup.env.set("TRADESMART_SANDBOX_CLIENT_ID", CLIENT);
    setup.env.set("TRADESMART_ENVIRONMENT", "sandbox");
    let ran = setup.run(&["login", "--sandbox", "--no-browser"]);
    assert_eq!(ran.code, EXIT_OK, "{ran:?}");
    assert!(!ran.all().contains(VARIABLE_NOTE_LINE), "{ran:?}");
}

#[test]
fn logout_and_token_path_print_the_variable_note_first_on_stderr() {
    for command in ["logout", "token-path"] {
        let mut setup = Setup::new();
        setup.env.set("TRADESMART_ENVIRONMENT", "sandbox");
        let ran = setup.run(&[command]);
        assert_eq!(ran.code, EXIT_OK, "{command}: {ran:?}");
        assert_eq!(
            ran.err.lines().next(),
            Some(VARIABLE_NOTE_LINE),
            "{command}: {ran:?}"
        );
        assert!(!ran.out.contains(VARIABLE_NOTE_LINE), "{command}");
        if command == "token-path" {
            assert_eq!(
                ran.out.trim(),
                setup.sandbox_token_file().display().to_string()
            );
        }
        // Production, or the sandbox by `--sandbox`: no note.
        let setup = Setup::new();
        let ran = setup.run(&[command, "--sandbox"]);
        assert!(
            !ran.all().contains(VARIABLE_NOTE_LINE),
            "{command}: {ran:?}"
        );
    }
}

#[test]
fn a_sandbox_login_names_each_ignored_production_variable_before_its_prompt() {
    let server = TokenServer::start(200, &token_reply(CLIENT));
    let input = format!("{CLIENT}\n{APP_KEY}\n{SECRET_KEY}\n{CODE}\n");
    let mut setup = Setup::sandbox_with(&server, &input);
    // A terminal whose echo turns off: no echo warning between a line and its key prompt.
    setup.terminal = Some(Arc::new(AtomicUsize::new(0)));
    setup.env.set("TRADESMART_CLIENT_ID", "PRODONLY1");
    setup
        .env
        .set("TRADESMART_APP_KEY", "synthetic-production-app-key");
    setup
        .env
        .set("TRADESMART_SECRET_KEY", "synthetic-production-secret");
    let ran = setup.run(&["login", "--sandbox", "--no-browser"]);
    assert_eq!(ran.code, EXIT_OK, "{ran:?}");
    for want in [
        "Sandbox client id: ",
        "Sandbox app key: ",
        "Sandbox secret key: ",
    ] {
        assert!(ran.out.contains(want), "{want:?} not in {}", ran.out);
    }
    for want in [
        "TRADESMART_CLIENT_ID is ignored in the sandbox; set TRADESMART_SANDBOX_CLIENT_ID",
        "TRADESMART_APP_KEY is ignored in the sandbox; set TRADESMART_SANDBOX_APP_KEY",
        "TRADESMART_SECRET_KEY is ignored in the sandbox; set TRADESMART_SANDBOX_SECRET_KEY",
    ] {
        assert!(ran.err.contains(want), "{want:?} not in {}", ran.err);
    }
    // In the order written: each line right before its own prompt (the client id's after the first-login hint's
    // line, as that hint belongs to the client id prompt).
    for want in [
        format!(
            "TRADESMART_CLIENT_ID is ignored in the sandbox; set TRADESMART_SANDBOX_CLIENT_ID\n\
             {SANDBOX_ACCESS_HINT}\nSandbox client id: "
        ),
        "TRADESMART_APP_KEY is ignored in the sandbox; set TRADESMART_SANDBOX_APP_KEY\nSandbox app key: ".to_owned(),
        "TRADESMART_SECRET_KEY is ignored in the sandbox; set TRADESMART_SANDBOX_SECRET_KEY\nSandbox secret key: "
            .to_owned(),
    ] {
        assert!(ran.both.contains(&want), "{want:?} not in {}", ran.both);
    }
    assert_eq!(
        ran.both.matches("is ignored in the sandbox").count(),
        3,
        "{}",
        ran.both
    );
    // Never a production value, and the login used the typed ones.
    assert!(!ran.all().contains("PRODONLY1"));
    assert!(!ran.all().contains("synthetic-production"));

    // The keys saved for the sandbox client: not asked, so no line for the keys (the client id is still asked).
    let server = TokenServer::start(200, &token_reply(CLIENT));
    let mut setup = Setup::sandbox_with(&server, &format!("{CLIENT}\n{CODE}\n"));
    setup.env.set("TRADESMART_CLIENT_ID", "PRODONLY1");
    setup
        .env
        .set("TRADESMART_APP_KEY", "synthetic-production-app-key");
    let keys = crate::token::keys::key_file_path(&setup.sandbox_token_file(), Environment::Sandbox);
    std::fs::create_dir_all(keys.parent().unwrap()).unwrap();
    save_keys(&keys, CLIENT, &both(), setup.env.platform()).unwrap();
    let ran = setup.run(&["login", "--sandbox", "--no-browser"]);
    assert_eq!(ran.code, EXIT_OK, "{ran:?}");
    assert!(
        ran.err
            .contains("TRADESMART_CLIENT_ID is ignored in the sandbox"),
        "{}",
        ran.err
    );
    assert!(
        !ran.err.contains("TRADESMART_APP_KEY is ignored"),
        "{}",
        ran.err
    );
    assert!(!ran.out.contains("Sandbox app key: "), "{}", ran.out);

    // Production prompts stay as they were, and the sandbox twins set: no line at all.
    let server = TokenServer::start(200, &token_reply(CLIENT));
    let mut setup = Setup::sandbox_with(&server, &paste_input());
    setup.env.set("TRADESMART_CLIENT_ID", "PRODONLY1");
    setup.env.set("TRADESMART_SANDBOX_CLIENT_ID", CLIENT);
    let ran = setup.run(&["login", "--sandbox", "--no-browser"]);
    assert_eq!(ran.code, EXIT_OK, "{ran:?}");
    assert!(
        !ran.err.contains("is ignored in the sandbox"),
        "{}",
        ran.err
    );
}

#[test]
fn a_sandbox_login_names_no_production_variable_for_a_value_it_does_not_ask_for() {
    let client_line = "TRADESMART_CLIENT_ID is ignored in the sandbox";
    let app_line = "TRADESMART_APP_KEY is ignored in the sandbox";
    let secret_line = "TRADESMART_SECRET_KEY is ignored in the sandbox; set TRADESMART_SANDBOX_SECRET_KEY\n\
                       Sandbox secret key: ";
    // Each case: the extra variables, the arguments after `login --sandbox --no-browser`, the input, the line that
    // must not appear, and the prompt that must not appear either (the value came from elsewhere).
    type Case<'a> = (
        &'a [(&'a str, &'a str)],
        &'a [&'a str],
        String,
        &'a str,
        &'a str,
    );
    let cases: [Case<'_>; 3] = [
        // `--client-id` gives the client id: no client id line (the keys are still asked).
        (
            &[("TRADESMART_CLIENT_ID", "PRODONLY1")],
            &["--client-id", CLIENT],
            paste_input(),
            client_line,
            "Sandbox client id: ",
        ),
        // The sandbox App Key variable gives the App Key: no App Key line.
        (
            &[
                ("TRADESMART_SANDBOX_CLIENT_ID", CLIENT),
                ("TRADESMART_APP_KEY", "synthetic-production-app-key"),
                ("TRADESMART_SANDBOX_APP_KEY", APP_KEY),
                ("TRADESMART_SECRET_KEY", "synthetic-production-secret"),
            ],
            &[],
            format!("{SECRET_KEY}\n{CODE}\n"),
            app_line,
            "Sandbox app key: ",
        ),
        // `--app-key` gives the App Key: no App Key line.
        (
            &[
                ("TRADESMART_SANDBOX_CLIENT_ID", CLIENT),
                ("TRADESMART_APP_KEY", "synthetic-production-app-key"),
                ("TRADESMART_SECRET_KEY", "synthetic-production-secret"),
            ],
            &["--app-key", APP_KEY],
            format!("{SECRET_KEY}\n{CODE}\n"),
            app_line,
            "Sandbox app key: ",
        ),
    ];
    for (vars, args, input, line, prompt) in cases {
        let server = TokenServer::start(200, &token_reply(CLIENT));
        let mut setup = Setup::sandbox_with(&server, &input);
        setup.terminal = Some(Arc::new(AtomicUsize::new(0)));
        for (name, value) in vars {
            setup.env.set(name, value);
        }
        let mut all_args = vec!["login", "--sandbox", "--no-browser"];
        all_args.extend_from_slice(args);
        let ran = setup.run(&all_args);
        assert_eq!(ran.code, EXIT_OK, "{args:?}: {ran:?}");
        assert!(!ran.both.contains(line), "{args:?}: {}", ran.both);
        assert!(!ran.both.contains(prompt), "{args:?}: {}", ran.both);
        // The Secret key is still asked in each case; its line only where its production variable is set.
        let secret_set = vars
            .iter()
            .any(|(name, _)| *name == "TRADESMART_SECRET_KEY");
        assert_eq!(
            ran.both.contains(secret_line),
            secret_set,
            "{args:?}: {}",
            ran.both
        );
        assert!(!ran.all().contains("PRODONLY1"));
        assert!(!ran.all().contains("synthetic-production"));
    }

    // Blank production variables count as not set: every value is asked, and no line at all.
    let server = TokenServer::start(200, &token_reply(CLIENT));
    let input = format!("{CLIENT}\n{APP_KEY}\n{SECRET_KEY}\n{CODE}\n");
    let mut setup = Setup::sandbox_with(&server, &input);
    for name in [
        "TRADESMART_CLIENT_ID",
        "TRADESMART_APP_KEY",
        "TRADESMART_SECRET_KEY",
    ] {
        setup.env.set(name, "  ");
    }
    let ran = setup.run(&["login", "--sandbox", "--no-browser"]);
    assert_eq!(ran.code, EXIT_OK, "{ran:?}");
    for prompt in [
        "Sandbox client id: ",
        "Sandbox app key: ",
        "Sandbox secret key: ",
    ] {
        assert!(ran.out.contains(prompt), "{prompt:?} not in {}", ran.out);
    }
    assert!(
        !ran.both.contains("is ignored in the sandbox"),
        "{}",
        ran.both
    );
}

#[test]
fn the_sandbox_token_path_messages_name_the_sandbox_variable() {
    for (value, unset_home) in [("~/box.json", true), ("a\0b.json", false)] {
        let mut setup = Setup::new();
        if unset_home {
            // Both: the home folder is HOME, or USERPROFILE under Windows rules.
            setup.env.remove("HOME");
            setup.env.remove("USERPROFILE");
        }
        setup.env.set("TRADESMART_SANDBOX_TOKEN_FILE", value);
        let ran = setup.run(&["token-path", "--sandbox"]);
        assert_ne!(ran.code, EXIT_OK, "{ran:?}");
        assert!(
            ran.err.contains("TRADESMART_SANDBOX_TOKEN_FILE"),
            "{value:?}: {}",
            ran.err
        );
        assert!(!ran.err.contains("TRADESMART_TOKEN_FILE"), "{}", ran.err);
    }
}
