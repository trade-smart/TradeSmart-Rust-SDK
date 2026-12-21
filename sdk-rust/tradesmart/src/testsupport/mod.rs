//! Crate-private test support: shared vectors, an isolated environment, a loopback-only URL check and a task-leak
//! check, the in-memory transport and WebSocket servers, log capture and script-master fixtures.
#![allow(
    dead_code,
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::panic,
    clippy::indexing_slicing
)]

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::time::Duration;

use crate::core::json::parse_json;
use crate::env::{Platform, ProcessEnvironment};
use crate::raw::{RawObject, RawValue};

mod cannot_run;
pub(crate) mod memory_transport;
pub(crate) mod script_master;
pub(crate) mod ws_server;

pub(crate) use cannot_run::{cannot_run, cannot_run_with};

/// The messages logged at `level` (`INFO`, `WARN`, ...) on `target` in a [`LogBuf`]'s text, in order.
pub(crate) fn logged(text: &str, level: &str, target: &str) -> Vec<String> {
    let marker = format!("{level} {target}: ");
    text.lines()
        .filter_map(|line| {
            line.find(&marker)
                .map(|i| line[i + marker.len()..].to_owned())
        })
        .collect()
}

/// The path `rel` below the repository's `specifications/` folder, found by walking up from the crate's manifest
/// folder to the first parent that holds `specifications/conformance/`.
pub(crate) fn spec_path(rel: &str) -> PathBuf {
    let start = Path::new(env!("CARGO_MANIFEST_DIR"));
    for dir in start.ancestors() {
        if dir.join("specifications").join("conformance").is_dir() {
            return dir.join("specifications").join(rel);
        }
    }
    panic!(
        "no specifications/conformance/ folder above {}",
        start.display()
    );
}

/// One vector file of `specifications/conformance/`.
#[derive(Debug)]
pub(crate) struct VectorFile {
    pub description: String,
    pub source: String,
    pub tolerance: Option<RawValue>,
    pub cases: Vec<VectorCase>,
}

/// One case of a vector file.
#[derive(Debug)]
pub(crate) struct VectorCase {
    pub name: String,
    pub input: RawValue,
    pub expected: RawValue,
}

/// Reads and decodes `specifications/conformance/<file>` with the SDK's own JSON reader.
pub(crate) fn load_vectors(file: &str) -> VectorFile {
    let path = spec_path(&format!("conformance/{file}"));
    let bytes =
        std::fs::read(&path).unwrap_or_else(|e| panic!("cannot read {}: {e}", path.display()));
    let root =
        parse_json(&bytes).unwrap_or_else(|e| panic!("cannot decode {}: {e}", path.display()));
    let root = object(&root);
    let field = |key: &str| {
        root.get(key)
            .unwrap_or_else(|| panic!("{}: no {key}", path.display()))
    };
    let cases = match field("cases") {
        RawValue::Array(items) => items
            .iter()
            .map(|item| {
                let case = object(item);
                let get = |key: &str| {
                    case.get(key)
                        .unwrap_or_else(|| panic!("{}: a case has no {key}", path.display()))
                        .clone()
                };
                VectorCase {
                    name: string(&get("name")).to_owned(),
                    input: get("input"),
                    expected: get("expected"),
                }
            })
            .collect(),
        other => panic!("{}: cases is {other:?}", path.display()),
    };
    VectorFile {
        description: string(field("description")).to_owned(),
        source: string(field("source")).to_owned(),
        tolerance: root.get("tolerance").cloned(),
        cases,
    }
}

/// `v` as an object, or a panic naming what it is.
pub(crate) fn object(v: &RawValue) -> &RawObject {
    match v {
        RawValue::Object(o) => o,
        other => panic!("not a JSON object: {other:?}"),
    }
}

/// `v` as a string, or a panic naming what it is.
pub(crate) fn string(v: &RawValue) -> &str {
    match v {
        RawValue::String(s) => s,
        other => panic!("not a JSON string: {other:?}"),
    }
}

/// An isolated environment: a temporary folder holding the token file, home, cache and app-data locations (paths
/// only, nothing created), with every other `TRADESMART_*` variable absent. As a [`ProcessEnvironment`] its home folder is
/// the `HOME` variable (`USERPROFILE` under Windows rules), its platform the host's unless set, and its current
/// folder `<root>/cwd` unless set.
pub(crate) struct FakeEnv {
    dir: tempfile::TempDir,
    vars: HashMap<String, String>,
    not_unicode: HashMap<String, std::ffi::OsString>,
    platform: Platform,
    cwd: PathBuf,
}

impl FakeEnv {
    /// The temporary root folder.
    pub fn root(&self) -> &Path {
        self.dir.path()
    }

    /// The value of a variable, `None` when absent.
    pub fn get(&self, key: &str) -> Option<String> {
        self.vars.get(key).cloned()
    }

    /// Sets a variable.
    pub fn set(&mut self, key: &str, value: &str) {
        self.vars.insert(key.to_owned(), value.to_owned());
    }

    /// Removes a variable.
    pub fn remove(&mut self, key: &str) {
        self.vars.remove(key);
        self.not_unicode.remove(key);
    }

    /// Sets a variable to a value that is not valid Unicode (as an operating system can hold one).
    pub fn set_not_unicode(&mut self, key: &str) {
        #[cfg(unix)]
        let value = std::os::unix::ffi::OsStringExt::from_vec(vec![b's', 0xff, b'x']);
        #[cfg(windows)]
        let value = std::os::windows::ffi::OsStringExt::from_wide(&[u16::from(b's'), 0xD800]);
        self.vars.remove(key);
        self.not_unicode.insert(key.to_owned(), value);
    }

    /// Sets whose file rules apply.
    pub fn set_platform(&mut self, platform: Platform) {
        self.platform = platform;
    }

    /// Sets the current folder (empty: unknown).
    pub fn set_cwd(&mut self, cwd: PathBuf) {
        self.cwd = cwd;
    }

    /// The default home folder, `<root>/home`.
    pub fn home(&self) -> PathBuf {
        self.root().join("home")
    }
}

impl ProcessEnvironment for FakeEnv {
    fn var_os(&self, name: &str) -> Option<std::ffi::OsString> {
        if let Some(value) = self.not_unicode.get(name) {
            return Some(value.clone());
        }
        self.get(name).map(std::ffi::OsString::from)
    }

    fn home_dir(&self) -> Option<PathBuf> {
        let name = match self.platform {
            Platform::Posix => "HOME",
            Platform::Windows => "USERPROFILE",
        };
        self.get(name).filter(|v| !v.is_empty()).map(PathBuf::from)
    }

    fn platform(&self) -> Platform {
        self.platform
    }

    fn cwd(&self) -> PathBuf {
        self.cwd.clone()
    }
}

/// A fresh [`FakeEnv`] in an empty temporary folder.
pub(crate) fn test_env() -> FakeEnv {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    // One `join` per part, so a Windows host gets `\` throughout: the SDK prints paths with the platform's separator,
    // and a mixed `C:\...\token/token.json` here failed the first public CI run's path checks.
    let path = |rel: &str| {
        rel.split('/')
            .fold(root.to_path_buf(), |path, part| path.join(part))
            .to_string_lossy()
            .into_owned()
    };
    let vars = HashMap::from([
        ("TRADESMART_TOKEN_FILE".to_owned(), path("token/token.json")),
        ("HOME".to_owned(), path("home")),
        ("USERPROFILE".to_owned(), path("home")),
        ("APPDATA".to_owned(), path("appdata")),
        ("LOCALAPPDATA".to_owned(), path("localappdata")),
        ("XDG_CONFIG_HOME".to_owned(), path("config")),
        ("XDG_CACHE_HOME".to_owned(), path("cache")),
    ]);
    let cwd = root.join("cwd");
    FakeEnv {
        dir,
        vars,
        not_unicode: HashMap::new(),
        platform: Platform::host(),
        cwd,
    }
}

/// The script-master cache folder [`test_env`] gives under `env`'s platform rules: `LOCALAPPDATA` on Windows,
/// `XDG_CACHE_HOME` elsewhere (a test on the host's own rules expects the host's folder).
pub(crate) fn cache_folder(env: &FakeEnv) -> PathBuf {
    match env.platform {
        Platform::Windows => env
            .root()
            .join("localappdata")
            .join("tradesmart")
            .join("Cache"),
        Platform::Posix => env.root().join("cache").join("tradesmart"),
    }
}

/// Returns `raw` when its host is loopback (`127.0.0.1`, `localhost`, `::1`), else panics with
/// `network is blocked in tests: <host>`.
pub(crate) fn loopback_url(raw: &str) -> String {
    let rest = raw.split_once("://").map_or(raw, |(_, r)| r);
    let authority = rest.split(['/', '?', '#']).next().unwrap_or("");
    let authority = authority.rsplit_once('@').map_or(authority, |(_, h)| h);
    let host = if let Some(inner) = authority.strip_prefix('[') {
        inner.split(']').next().unwrap_or("")
    } else {
        authority.split(':').next().unwrap_or("")
    };
    if !matches!(host, "127.0.0.1" | "localhost" | "::1") {
        panic!("network is blocked in tests: {host}");
    }
    raw.to_owned()
}

/// The text the SDK logged while a [`capture_logs`] guard was held.
#[derive(Clone, Default)]
pub(crate) struct LogBuf(std::sync::Arc<std::sync::Mutex<Vec<u8>>>);

impl std::io::Write for LogBuf {
    fn write(&mut self, data: &[u8]) -> std::io::Result<usize> {
        self.0.lock().unwrap().extend_from_slice(data);
        Ok(data.len())
    }
    fn flush(&mut self) -> std::io::Result<()> {
        Ok(())
    }
}

impl LogBuf {
    /// Every line logged so far (`<time> <LEVEL> <target>: <message>`).
    pub(crate) fn text(&self) -> String {
        String::from_utf8(self.0.lock().unwrap().clone()).unwrap()
    }
}

/// A process-wide subscriber that is interested in every callsite "sometimes" and enables nothing. Installed once as
/// the global default by [`capture_logs`], so no callsite's interest can be cached as `never`: tests run in parallel,
/// and tracing-core caches a callsite's interest when it is first registered, so a callsite first reached on a thread
/// without a subscriber while another test installs its scoped one could otherwise stay disabled for that test (the
/// lost-event flake seen in the stream tests). Every event is then asked of the current dispatcher: the scoped
/// capture where one is set, this one (nothing recorded) elsewhere.
struct Sometimes;

impl tracing::Subscriber for Sometimes {
    fn register_callsite(
        &self,
        _: &'static tracing::Metadata<'static>,
    ) -> tracing::subscriber::Interest {
        tracing::subscriber::Interest::sometimes()
    }
    fn enabled(&self, _: &tracing::Metadata<'_>) -> bool {
        false
    }
    fn new_span(&self, _: &tracing::span::Attributes<'_>) -> tracing::span::Id {
        tracing::span::Id::from_u64(1)
    }
    fn record(&self, _: &tracing::span::Id, _: &tracing::span::Record<'_>) {}
    fn record_follows_from(&self, _: &tracing::span::Id, _: &tracing::span::Id) {}
    fn event(&self, _: &tracing::Event<'_>) {}
    fn enter(&self, _: &tracing::span::Id) {}
    fn exit(&self, _: &tracing::span::Id) {}
}

/// Installs the process-wide [`Sometimes`] dispatcher once (every later call does nothing). [`capture_logs`] calls
/// it; so do the allocation budgets, so every callsite's interest is the same whichever test ran first.
pub(crate) fn install_global_dispatcher() {
    static GLOBAL: std::sync::Once = std::sync::Once::new();
    GLOBAL.call_once(|| {
        let _ = tracing::subscriber::set_global_default(Sometimes);
        tracing::callsite::rebuild_interest_cache();
    });
}

/// Captures every event the current thread logs (all levels, targets shown) until the guard drops. On a
/// current-thread runtime the SDK's tasks run on the test's thread, so their events are captured too.
pub(crate) fn capture_logs() -> (LogBuf, tracing::subscriber::DefaultGuard) {
    install_global_dispatcher();
    let buf = LogBuf::default();
    let writer = buf.clone();
    let subscriber = tracing_subscriber::fmt()
        .with_writer(move || writer.clone())
        .with_ansi(false)
        .with_target(true)
        .with_max_level(tracing::Level::TRACE)
        .finish();
    (buf, tracing::subscriber::set_default(subscriber))
}

/// Polls the runtime's alive-task count for up to 2 s; `Err` names the count when it does not return to `baseline`.
async fn task_leak(handle: &tokio::runtime::Handle, baseline: usize) -> Result<(), String> {
    let deadline = tokio::time::Instant::now() + Duration::from_secs(2);
    loop {
        let alive = handle.metrics().num_alive_tasks();
        if alive <= baseline {
            return Ok(());
        }
        if tokio::time::Instant::now() >= deadline {
            return Err(format!(
                "task leak: {alive} tasks alive, baseline {baseline}"
            ));
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
}

/// Polls the runtime's alive-task count for up to 2 s and panics if it does not return to `baseline`.
///
/// Call it from the test's main future (the one given to `block_on` or `#[tokio::test]`), never from a spawned task:
/// a spawned task counts itself as alive, so the check would always fail there.
pub(crate) async fn assert_no_task_leak(handle: &tokio::runtime::Handle, baseline: usize) {
    if let Err(message) = task_leak(handle, baseline).await {
        panic!("{message}");
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::net::{SocketAddr, TcpListener, TcpStream};

    #[test]
    #[should_panic(expected = "network is blocked in tests: example.com")]
    fn loopback_url_refuses_a_public_host() {
        loopback_url("https://example.com/");
    }

    #[test]
    fn loopback_url_accepts_loopback_hosts() {
        assert_eq!(
            loopback_url("http://127.0.0.1:8080/x"),
            "http://127.0.0.1:8080/x"
        );
        assert_eq!(loopback_url("http://localhost:1/"), "http://localhost:1/");
        assert_eq!(loopback_url("http://[::1]:9/"), "http://[::1]:9/");
    }

    /// A test that cannot run on this host returns (it is reported, not hidden) unless the run demands every test.
    #[test]
    fn cannot_run_returns_unless_every_test_must_run() {
        use std::ffi::OsStr;
        for flag in [None, Some(OsStr::new("")), Some(OsStr::new("0"))] {
            cannot_run_with(flag, "the host cannot create symbolic links");
        }
    }

    #[test]
    #[should_panic(
        expected = "this test cannot run here (the host cannot create symbolic links), and TRADESMART_TESTS_MUST_RUN=1"
    )]
    fn cannot_run_fails_when_every_test_must_run() {
        cannot_run_with(
            Some(std::ffi::OsStr::new("1")),
            "the host cannot create symbolic links",
        );
    }

    /// The sandbox check tries a real outbound connection, so it runs only where it is asked for:
    /// `TRADESMART_SANDBOX_CHECK=1`, which the Docker test services (`network_mode: none`) set. A native run (a CI
    /// runner with a network) skips it and never connects out.
    #[test]
    fn a_public_address_is_unreachable_inside_dev() {
        if std::env::var_os("TRADESMART_SANDBOX_CHECK").is_none_or(|v| v != "1") {
            return;
        }
        let addr: SocketAddr = "93.184.216.34:443".parse().unwrap();
        assert!(TcpStream::connect_timeout(&addr, Duration::from_secs(3)).is_err());
    }

    #[test]
    fn a_loopback_round_trip_works() {
        use std::io::{Read, Write};
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        let server = std::thread::spawn(move || {
            let (mut s, _) = listener.accept().unwrap();
            let mut buf = [0u8; 4];
            s.read_exact(&mut buf).unwrap();
            s.write_all(&buf).unwrap();
        });
        let mut c = TcpStream::connect(addr).unwrap();
        c.write_all(b"ping").unwrap();
        let mut back = [0u8; 4];
        c.read_exact(&mut back).unwrap();
        assert_eq!(&back, b"ping");
        server.join().unwrap();
    }

    #[test]
    fn test_env_points_the_token_file_into_an_empty_temp_folder() {
        let env = test_env();
        let token = env.get("TRADESMART_TOKEN_FILE").unwrap();
        let root = env.root().to_path_buf();
        assert!(Path::new(&token).starts_with(&root));
        assert_eq!(std::fs::read_dir(&root).unwrap().count(), 0);
        for key in [
            "HOME",
            "USERPROFILE",
            "APPDATA",
            "LOCALAPPDATA",
            "XDG_CONFIG_HOME",
            "XDG_CACHE_HOME",
        ] {
            assert!(
                Path::new(&env.get(key).unwrap()).starts_with(&root),
                "{key}"
            );
        }
        assert_eq!(env.get("TRADESMART_CLIENT_ID"), None);
    }

    #[test]
    fn spec_path_finds_the_conformance_folder() {
        assert!(spec_path("conformance").is_dir());
        assert!(spec_path("conformance/README.md").is_file());
    }

    #[test]
    fn load_vectors_reads_a_vector_file() {
        let v = load_vectors("round_to_tick.json");
        assert!(!v.description.is_empty());
        assert!(!v.source.is_empty());
        assert!(!v.cases.is_empty());
        assert!(!v.cases[0].name.is_empty());
        assert!(matches!(v.cases[0].input, RawValue::Object(_)));
        assert!(!matches!(v.cases[0].expected, RawValue::Null));
    }

    #[test]
    fn load_vectors_keeps_number_text_and_key_order() {
        let v = load_vectors("time_conversion.json");
        assert_eq!(v.tolerance, Some(RawValue::Object(RawObject::new())));
        let case = v
            .cases
            .iter()
            .find(|c| c.name == "to_epoch_epoch_int_passes_through")
            .unwrap();
        let value = object(object(&case.input).get("value").unwrap());
        assert!(
            matches!(value.get("epoch"), Some(RawValue::Number(n)) if n.as_str() == "1794282300")
        );
        assert_eq!(
            object(&case.input).keys().collect::<Vec<_>>(),
            ["function", "value"]
        );
    }

    // Time is paused, so the 2 s window costs no real time. The checks run from the test's own future (not a spawned
    // task), so the only task the runtime counts is the one under test.
    #[tokio::test(start_paused = true)]
    async fn task_leak_check_passes_once_spawned_tasks_have_finished() {
        let handle = tokio::runtime::Handle::current();
        let baseline = handle.metrics().num_alive_tasks();
        tokio::spawn(async {}).await.unwrap();
        assert_eq!(task_leak(&handle, baseline).await, Ok(()));
        assert_no_task_leak(&handle, baseline).await;
    }

    #[tokio::test(start_paused = true)]
    async fn task_leak_check_reports_a_leaked_task() {
        let handle = tokio::runtime::Handle::current();
        let baseline = handle.metrics().num_alive_tasks();
        let leaked = tokio::spawn(std::future::pending::<()>());
        let err = task_leak(&handle, baseline).await.unwrap_err();
        assert_eq!(
            err,
            format!(
                "task leak: {} tasks alive, baseline {baseline}",
                baseline + 1
            )
        );
        leaked.abort();
        let _ = leaked.await;
        assert_eq!(task_leak(&handle, baseline).await, Ok(()));
    }

    #[tokio::test(start_paused = true)]
    #[should_panic(expected = "task leak: ")]
    async fn assert_no_task_leak_panics_on_a_leaked_task() {
        let handle = tokio::runtime::Handle::current();
        let baseline = handle.metrics().num_alive_tasks();
        let _leaked = tokio::spawn(std::future::pending::<()>());
        assert_no_task_leak(&handle, baseline).await;
    }
}
