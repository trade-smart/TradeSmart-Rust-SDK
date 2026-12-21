//! The environment switch (contract §6.8): `ClientConfig::environment`, `TRADESMART_ENVIRONMENT`, the sandbox
//! addresses and variables, and the INFO line. A port of the Python SDK's `test_environments.py`.
//!
//! All values are synthetic. The sandbox host is never written on its own: it is derived from the published
//! constants.
#![allow(
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::panic,
    clippy::indexing_slicing
)]

use std::ffi::OsString;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use chrono::TimeDelta;

use crate::blocking;
use crate::client::{AsyncTradeSmart, ClientOptions, FromEnvOptions, utc_now};
use crate::config::{
    ClientConfig, SANDBOX_AUTHORIZE_URL, SANDBOX_BASE_URL, SANDBOX_SCRIPT_MASTER_BASE_URL,
    SANDBOX_WS_URL,
};
use crate::env::{Platform, ProcessEnvironment};
use crate::environments::{
    ENVIRONMENT_VAR, Environment, environment_from_variable, login_command, logout_refusal,
    resolve_config, save_refusal, variables_for,
};
use crate::error::Error;
use crate::secret::Secret;
use crate::stream::{AsyncTradeSmartStream, StreamOptions};
use crate::testsupport::memory_transport::{MemReply, MemoryTransport};
use crate::testsupport::{FakeEnv, capture_logs, logged, test_env};
use crate::time_input::IST;
use crate::token::StoredLogin;
use crate::token::store::write_token_file;

const PRODUCTION_VARIABLES: [(&str, &str); 4] = [
    ("TRADESMART_CLIENT_ID", "PRODID1"),
    ("TRADESMART_ACCESS_TOKEN", "production-token-1"),
    ("TRADESMART_APP_KEY", "production-app-key-1"),
    ("TRADESMART_SECRET_KEY", "production-secret-1"),
];
const SANDBOX_VARIABLES: [(&str, &str); 4] = [
    ("TRADESMART_SANDBOX_CLIENT_ID", "SANDID1"),
    ("TRADESMART_SANDBOX_ACCESS_TOKEN", "sandbox-token-1"),
    ("TRADESMART_SANDBOX_APP_KEY", "sandbox-app-key-1"),
    ("TRADESMART_SANDBOX_SECRET_KEY", "sandbox-secret-1"),
];
const SANDBOX_COMMAND: &str = "tradesmart login --sandbox";

fn sandbox_host() -> String {
    host_of(SANDBOX_BASE_URL)
}

fn host_of(url: &str) -> String {
    let rest = url.split_once("://").unwrap().1;
    rest.split(['/', ':']).next().unwrap().to_owned()
}

fn config_in(environment: Option<Environment>) -> ClientConfig {
    ClientConfig {
        environment,
        ..ClientConfig::default()
    }
}

fn sandbox() -> ClientConfig {
    config_in(Some(Environment::Sandbox))
}

fn addresses(config: &ClientConfig) -> [String; 4] {
    [
        config.base_url.clone(),
        config.ws_url.clone(),
        config.authorize_url.clone(),
        config.script_master_base_url.clone(),
    ]
}

/// A client over an in-memory transport in a fresh environment (the plain constructor).
fn client(config: ClientConfig) -> Result<AsyncTradeSmart, Error> {
    AsyncTradeSmart::with_deps(
        "X",
        ClientOptions::default().config(config),
        MemoryTransport::new(),
        Arc::new(test_env()),
    )
}

/// The error of `result`, which must be a configuration error.
fn refused<T>(result: Result<T, Error>) -> String {
    match result {
        Ok(_) => panic!("expected a configuration error"),
        Err(err) => {
            assert!(err.is_configuration(), "{err:?}");
            err.to_string()
        }
    }
}

/// `base` with the named variables answered as given (`None`: absent), the rest as `base` does.
struct Overlay {
    base: Arc<FakeEnv>,
    set: Vec<(&'static str, Option<&'static str>)>,
}

impl Overlay {
    fn new(base: &Arc<FakeEnv>, set: &[(&'static str, Option<&'static str>)]) -> Arc<Self> {
        Arc::new(Self {
            base: Arc::clone(base),
            set: set.to_vec(),
        })
    }
}

impl ProcessEnvironment for Overlay {
    fn var_os(&self, name: &str) -> Option<OsString> {
        match self.set.iter().find(|(n, _)| *n == name) {
            Some((_, value)) => value.map(OsString::from),
            None => self.base.var_os(name),
        }
    }
    fn home_dir(&self) -> Option<PathBuf> {
        self.base.home_dir()
    }
    fn platform(&self) -> Platform {
        self.base.platform()
    }
    fn cwd(&self) -> PathBuf {
        self.base.cwd()
    }
}

/// An environment with both token files in empty folders of its own and the given variables.
fn env_with(vars: &[(&str, &str)]) -> FakeEnv {
    let mut env = test_env();
    let sand = env.root().join("sand").join("sandbox-token.json");
    env.set("TRADESMART_SANDBOX_TOKEN_FILE", sand.to_str().unwrap());
    for (name, value) in vars {
        env.set(name, value);
    }
    env
}

fn production_file(env: &FakeEnv) -> PathBuf {
    env.root().join("token").join("token.json")
}

fn sandbox_file(env: &FakeEnv) -> PathBuf {
    env.root().join("sand").join("sandbox-token.json")
}

fn save_login(path: &Path, client_id: &str, token: &str, environment: Environment) {
    let issued = utc_now().with_timezone(&IST) - TimeDelta::minutes(1);
    let login = StoredLogin {
        client_id: client_id.to_owned(),
        access_token: Secret::new(token),
        issued_at: issued,
        expires_at: crate::auth::next_expiry(&issued).unwrap(),
    };
    write_token_file(path, &login, Platform::host(), environment).unwrap();
}

fn from_env_in(
    env: Arc<dyn ProcessEnvironment>,
    config: Option<ClientConfig>,
) -> Result<AsyncTradeSmart, Error> {
    let options = match config {
        Some(config) => FromEnvOptions::default().config(config),
        None => FromEnvOptions::default(),
    };
    AsyncTradeSmart::from_env_deps(options, env, Some(MemoryTransport::new()))
}

// ----------------------------------------------------------------------------- the setting

#[test]
fn default_not_set_resolves_production() {
    assert_eq!(ClientConfig::default().environment, None);
    let c = client(ClientConfig::default()).unwrap();
    assert_eq!(c.environment(), Environment::Production);
    assert_eq!(c.config().environment, Some(Environment::Production));
    assert_eq!(addresses(c.config()), addresses(&ClientConfig::default()));
    assert_eq!(
        format!("{c:?}"),
        "AsyncTradeSmart { client_id: \"X\", environment: production }"
    );
}

#[test]
fn sandbox_replaces_defaults() {
    let c = client(sandbox()).unwrap();
    assert_eq!(c.environment(), Environment::Sandbox);
    assert_eq!(c.config().base_url, SANDBOX_BASE_URL);
    assert_eq!(c.config().ws_url, SANDBOX_WS_URL);
    assert_eq!(c.config().authorize_url, SANDBOX_AUTHORIZE_URL);
    assert_eq!(
        c.config().script_master_base_url,
        "https://v2api.tradesmartonline.in"
    );
    assert_eq!(
        ClientConfig::default().script_master_base_url,
        SANDBOX_SCRIPT_MASTER_BASE_URL
    );
    assert_eq!(
        format!("{c:?}"),
        "AsyncTradeSmart { client_id: \"X\", environment: sandbox }"
    );
}

#[test]
fn sandbox_constants_are_the_published_addresses() {
    assert!(SANDBOX_BASE_URL.ends_with("/NorenWClientAPIV2"));
    assert!(SANDBOX_WS_URL.ends_with("/NorenWSAPIExtra/"));
    assert!(SANDBOX_AUTHORIZE_URL.ends_with("/OAuthlogin/authorize/oauth"));
    for url in [SANDBOX_BASE_URL, SANDBOX_WS_URL, SANDBOX_AUTHORIZE_URL] {
        assert_eq!(host_of(url), sandbox_host());
    }
    assert_ne!(sandbox_host(), "v2api.tradesmartonline.in");
}

#[test]
fn plain_config_keeps_production_defaults() {
    // The replacement happens when a client is built, never in the configuration itself.
    assert_eq!(addresses(&sandbox()), addresses(&ClientConfig::default()));
}

#[test]
fn sandbox_keeps_a_hand_set_proxy() {
    let c = client(ClientConfig {
        base_url: "https://proxy.example/api".to_owned(),
        ..sandbox()
    })
    .unwrap();
    assert_eq!(c.config().base_url, "https://proxy.example/api");
    assert_eq!(c.config().ws_url, SANDBOX_WS_URL);
}

#[test]
fn trailing_slash_of_the_production_base_url_counts_as_left_at_default() {
    let c = client(ClientConfig {
        base_url: format!("{}/", ClientConfig::default().base_url),
        ..sandbox()
    })
    .unwrap();
    assert_eq!(c.config().base_url, SANDBOX_BASE_URL);
}

#[test]
fn sandbox_refuses_the_production_host() {
    for (field, value) in [
        ("ws_url", "wss://V2API.tradesmartonline.in/x/"),
        (
            "base_url",
            "https://v2api.tradesmartonline.in/NorenWClientAPIv2/x",
        ),
        (
            "base_url",
            "https://v2api.tradesmartonline.in./NorenWClientAPIv2",
        ),
        (
            "authorize_url",
            "https://v2api.tradesmartonline.in:443/OAuthlogin/authorize/oauth/",
        ),
        ("ws_url", "wss://user@v2api.tradesmartonline.in/NorenWSAPI"),
    ] {
        let config = set_field(sandbox(), field, value);
        assert_eq!(
            refused(client(config)),
            format!("environment 'sandbox' cannot use the production host in {field}"),
            "{field} {value}"
        );
    }
}

fn set_field(mut config: ClientConfig, field: &str, value: &str) -> ClientConfig {
    match field {
        "base_url" => config.base_url = value.to_owned(),
        "ws_url" => config.ws_url = value.to_owned(),
        "authorize_url" => config.authorize_url = value.to_owned(),
        other => panic!("{other}"),
    }
    config
}

/// U+3002, U+FF0E and U+FF61: full stops that IDNA (the HTTP client, the socket codec) turns into ".".
const UNICODE_FULL_STOPS: [&str; 3] = ["\u{3002}", "\u{ff0e}", "\u{ff61}"];

fn production_path(field: &str, dot: &str) -> String {
    match field {
        "base_url" => format!("https://v2api{dot}tradesmartonline.in/NorenWClientAPIv2"),
        "ws_url" => format!("wss://v2api{dot}tradesmartonline.in/NorenWSAPI/"),
        "authorize_url" => {
            format!("https://v2api{dot}tradesmartonline.in/OAuthlogin/authorize/oauth")
        }
        other => panic!("{other}"),
    }
}

#[test]
fn sandbox_refuses_a_unicode_full_stop_host() {
    for field in ["base_url", "ws_url", "authorize_url"] {
        for dot in UNICODE_FULL_STOPS {
            let config = set_field(sandbox(), field, &production_path(field, dot));
            assert_eq!(
                refused(client(config)),
                format!("environment 'sandbox' cannot use a non-ASCII host in {field}"),
                "{field} {dot:?}"
            );
        }
    }
}

#[tokio::test]
async fn a_stream_refuses_a_unicode_full_stop_host() {
    for dot in UNICODE_FULL_STOPS {
        let config = set_field(sandbox(), "ws_url", &production_path("ws_url", dot));
        let options = StreamOptions::default().access_token("tok").config(config);
        assert_eq!(
            refused(AsyncTradeSmartStream::new("X", options)),
            "environment 'sandbox' cannot use a non-ASCII host in ws_url"
        );
    }
}

#[test]
fn sandbox_refuses_a_non_ascii_proxy_host() {
    for field in ["base_url", "ws_url", "authorize_url"] {
        let scheme = if field == "ws_url" { "wss" } else { "https" };
        let config = set_field(
            sandbox(),
            field,
            &format!("{scheme}://pr\u{f8}xy.example/api"),
        );
        assert_eq!(
            refused(client(config)),
            format!("environment 'sandbox' cannot use a non-ASCII host in {field}")
        );
    }
}

#[test]
fn a_non_ascii_host_the_url_parser_refuses_is_still_refused() {
    // U+FF0F (fullwidth solidus) normalises to "/": a URL parser raises, the host as written is judged.
    let config = ClientConfig {
        base_url: "https://v2api\u{ff0f}x.example/api".to_owned(),
        ..sandbox()
    };
    assert_eq!(
        refused(client(config)),
        "environment 'sandbox' cannot use a non-ASCII host in base_url"
    );
}

#[test]
fn an_ascii_url_the_parser_refuses_is_not_judged() {
    let config = ClientConfig {
        base_url: "https://[::1/api".to_owned(),
        ..sandbox()
    };
    let resolved = resolve_config(&config, None, Environment::Production).unwrap();
    assert_eq!(resolved.base_url, "https://[::1/api");
}

#[test]
fn the_non_ascii_check_comes_before_the_production_host_check() {
    let config = ClientConfig {
        base_url: "https://v2api.tradesmartonline.in/other".to_owned(),
        ws_url: "wss://v2api\u{3002}tradesmartonline.in/x/".to_owned(),
        ..sandbox()
    };
    assert!(refused(client(config)).contains("non-ASCII host in"));
}

#[test]
fn a_non_ascii_host_stays_allowed_in_production() {
    let config = ClientConfig {
        base_url: "https://pr\u{f8}xy.example/api".to_owned(),
        ..ClientConfig::default()
    };
    assert_eq!(
        client(config).unwrap().environment(),
        Environment::Production
    );
}

fn scheme_of(field: &str) -> &'static str {
    if field == "ws_url" { "wss" } else { "https" }
}

#[test]
fn sandbox_refuses_a_kelvin_sign_host() {
    // U+212A lower-cases to an ASCII "k"; the host as written is tested before any lower-casing.
    for field in ["base_url", "ws_url", "authorize_url"] {
        let url = format!("{}://pro\u{212a}y.example/x", scheme_of(field));
        assert_eq!(
            refused(client(set_field(sandbox(), field, &url))),
            format!("environment 'sandbox' cannot use a non-ASCII host in {field}")
        );
    }
}

/// A `%` or `\` anywhere in the authority (between the first `//` and the next `/`, `?` or `#`).
const ENCODED_HOSTS: [&str; 5] = [
    "://v2api%2Etradesmartonline.in/x",
    "://v2api.tradesmartonline.in\\@x.example/x",
    "://proxy%2Dsandbox.example/x",
    "://user%40@proxy.example/x",
    "://proxy.example\\x/y",
];

#[test]
fn sandbox_refuses_an_encoded_host() {
    for form in ENCODED_HOSTS {
        for field in ["base_url", "ws_url", "authorize_url"] {
            let url = format!("{}{form}", scheme_of(field));
            assert_eq!(
                refused(client(set_field(sandbox(), field, &url))),
                format!("environment 'sandbox' cannot use an encoded host in {field}"),
                "{url}"
            );
        }
    }
}

#[tokio::test]
async fn a_stream_refuses_an_encoded_host() {
    let config = set_field(sandbox(), "ws_url", "wss://v2api%2Etradesmartonline.in/x/");
    let options = StreamOptions::default().access_token("tok").config(config);
    assert_eq!(
        refused(AsyncTradeSmartStream::new("X", options)),
        "environment 'sandbox' cannot use an encoded host in ws_url"
    );
}

#[test]
fn the_encoded_host_check_comes_between_the_non_ascii_and_production_host_checks() {
    let first = ClientConfig {
        base_url: "https://v2api%2Etradesmartonline.in/x".to_owned(),
        ws_url: "wss://v2api\u{3002}tradesmartonline.in/x/".to_owned(),
        ..sandbox()
    };
    assert_eq!(
        refused(client(first)),
        "environment 'sandbox' cannot use a non-ASCII host in ws_url"
    );
    let second = ClientConfig {
        base_url: "https://v2api.tradesmartonline.in/other".to_owned(),
        authorize_url: "https://v2api%2Etradesmartonline.in/x".to_owned(),
        ..sandbox()
    };
    assert_eq!(
        refused(client(second)),
        "environment 'sandbox' cannot use an encoded host in authorize_url"
    );
}

#[test]
fn a_percent_outside_the_authority_is_not_judged() {
    let url = "https://proxy.example/a%20b?c=%2E#%25";
    let config = set_field(sandbox(), "base_url", url);
    assert_eq!(client(config).unwrap().config().base_url, url);
    let production = set_field(
        sandbox(),
        "base_url",
        "https://v2api.tradesmartonline.in/a%2Eb",
    );
    assert_eq!(
        refused(client(production)),
        "environment 'sandbox' cannot use the production host in base_url"
    );
}

#[test]
fn non_ascii_outside_the_host_is_not_judged() {
    let config = ClientConfig {
        base_url: "https://proxy.example/\u{e1}pi".to_owned(),
        ..sandbox()
    };
    assert_eq!(
        client(config).unwrap().config().base_url,
        "https://proxy.example/\u{e1}pi"
    );
}

#[test]
fn a_non_ascii_lookalike_variable_is_refused() {
    for value in ["\u{17f}andbox", "product\u{131}on", "SANDBOX\u{200b}"] {
        let mut env = test_env();
        env.set(ENVIRONMENT_VAR, value);
        assert_eq!(
            refused(environment_from_variable(&env)),
            "TRADESMART_ENVIRONMENT must be 'production' or 'sandbox'",
            "{value:?}"
        );
    }
}

#[test]
fn the_production_host_check_is_on_the_host_only() {
    let config = ClientConfig {
        base_url: "https://v2api.tradesmartonline.in.example/api".to_owned(),
        ..sandbox()
    };
    assert!(
        client(config)
            .unwrap()
            .config()
            .base_url
            .starts_with("https://v2api.")
    );
}

#[test]
fn the_script_master_production_host_is_allowed_in_the_sandbox() {
    let config = ClientConfig {
        script_master_base_url: "https://v2api.tradesmartonline.in/".to_owned(),
        ..sandbox()
    };
    assert_eq!(client(config).unwrap().environment(), Environment::Sandbox);
}

#[test]
fn sandbox_addresses_by_hand_stay_production() {
    let config = ClientConfig {
        base_url: SANDBOX_BASE_URL.to_owned(),
        ws_url: SANDBOX_WS_URL.to_owned(),
        authorize_url: SANDBOX_AUTHORIZE_URL.to_owned(),
        ..ClientConfig::default()
    };
    let c = client(config).unwrap();
    assert_eq!(c.environment(), Environment::Production);
    assert_eq!(c.config().base_url, SANDBOX_BASE_URL);
}

#[test]
fn a_bad_config_value_is_refused() {
    use crate::config::ConfigValue;
    for value in [
        ConfigValue::Text("uat".to_owned()),
        ConfigValue::Text("Sandbox".to_owned()),
        ConfigValue::Text(" sandbox".to_owned()),
        ConfigValue::Text("prod".to_owned()),
        ConfigValue::Text(String::new()),
        ConfigValue::Bool(true),
        ConfigValue::Int(1),
    ] {
        assert_eq!(
            refused(ClientConfig::from_map(&[("environment", value.clone())])),
            "environment must be 'production' or 'sandbox'",
            "{value:?}"
        );
    }
    let ok = ClientConfig::from_map(&[("environment", ConfigValue::Text("sandbox".to_owned()))])
        .unwrap();
    assert_eq!(ok.environment, Some(Environment::Sandbox));
    let unset = ClientConfig::from_map(&[("environment", ConfigValue::Null)]).unwrap();
    assert_eq!(unset.environment, None);
}

#[test]
fn the_constructor_ignores_the_variable() {
    for value in ["sandbox", "uat"] {
        // Not even validated.
        let mut env = test_env();
        env.set(ENVIRONMENT_VAR, value);
        let c = AsyncTradeSmart::with_deps(
            "X",
            ClientOptions::default(),
            MemoryTransport::new(),
            Arc::new(env),
        )
        .unwrap();
        assert_eq!(c.environment(), Environment::Production);
    }
}

#[test]
fn the_blocking_client_resolves_the_same_way() {
    let c = blocking::TradeSmart::new("X", ClientOptions::default().config(sandbox())).unwrap();
    assert_eq!(c.environment(), Environment::Sandbox);
    assert_eq!(c.config().ws_url, SANDBOX_WS_URL);
    assert_eq!(
        format!("{c:?}"),
        "TradeSmart { client_id: \"X\", environment: sandbox }"
    );
    let p = blocking::TradeSmart::new("X", ClientOptions::default()).unwrap();
    assert_eq!(p.environment(), Environment::Production);
}

// ----------------------------------------------------------------------------- from_env

fn sandbox_env() -> FakeEnv {
    env_with(&SANDBOX_VARIABLES)
}

#[test]
fn from_env_variable_selects_the_sandbox() {
    let mut env = sandbox_env();
    env.set(ENVIRONMENT_VAR, " Sandbox ");
    let c = from_env_in(Arc::new(env), None).unwrap();
    assert_eq!(c.environment(), Environment::Sandbox);
    assert_eq!(c.config().base_url, SANDBOX_BASE_URL);
    assert_eq!(c.client_id(), "SANDID1");
}

#[test]
fn from_env_refuses_a_bad_variable() {
    for value in ["uat", "sandbox1", "prod"] {
        let mut env = env_with(&PRODUCTION_VARIABLES);
        env.set(ENVIRONMENT_VAR, value);
        assert_eq!(
            refused(from_env_in(Arc::new(env), None)),
            "TRADESMART_ENVIRONMENT must be 'production' or 'sandbox'",
            "{value}"
        );
    }
}

#[test]
fn a_bad_variable_is_refused_even_when_the_config_sets_the_environment() {
    let mut env = env_with(&PRODUCTION_VARIABLES);
    env.set(ENVIRONMENT_VAR, "uat");
    let config = config_in(Some(Environment::Production));
    assert_eq!(
        refused(from_env_in(Arc::new(env), Some(config))),
        "TRADESMART_ENVIRONMENT must be 'production' or 'sandbox'"
    );
}

#[test]
fn a_blank_variable_is_unset() {
    let mut env = env_with(&PRODUCTION_VARIABLES);
    env.set(ENVIRONMENT_VAR, "  ");
    let c = from_env_in(Arc::new(env), None).unwrap();
    assert_eq!(c.environment(), Environment::Production);
}

#[test]
fn the_variable_conflicts_with_the_config() {
    for (variable, shown, config) in [
        (" SANDBOX ", "sandbox", Environment::Production),
        ("Production", "production", Environment::Sandbox),
    ] {
        let mut env = env_with(&PRODUCTION_VARIABLES);
        env.set(ENVIRONMENT_VAR, variable);
        assert_eq!(
            refused(from_env_in(Arc::new(env), Some(config_in(Some(config))))),
            format!(
                "TRADESMART_ENVIRONMENT={shown} conflicts with the config's environment '{config}'; remove one"
            )
        );
    }
}

#[test]
fn a_variable_matching_the_config_is_fine() {
    let mut env = sandbox_env();
    env.set(ENVIRONMENT_VAR, "sandbox");
    let c = from_env_in(Arc::new(env), Some(sandbox())).unwrap();
    assert_eq!(c.environment(), Environment::Sandbox);
}

#[test]
fn a_config_without_an_environment_takes_the_variable() {
    let mut env = sandbox_env();
    env.set(ENVIRONMENT_VAR, "sandbox");
    let config = ClientConfig {
        read_timeout: std::time::Duration::from_secs(20),
        ..ClientConfig::default()
    };
    let c = from_env_in(Arc::new(env), Some(config)).unwrap();
    assert_eq!(c.environment(), Environment::Sandbox);
    assert_eq!(c.config().read_timeout, std::time::Duration::from_secs(20));
    assert_eq!(c.config().ws_url, SANDBOX_WS_URL);
}

/// Both variable sets and the production token file at a saved production login.
fn both_sets() -> Arc<FakeEnv> {
    let mut env = env_with(&PRODUCTION_VARIABLES);
    for (name, value) in SANDBOX_VARIABLES {
        env.set(name, value);
    }
    env.set(ENVIRONMENT_VAR, "sandbox");
    save_login(
        &production_file(&env),
        "PRODID1",
        "production-saved-1",
        Environment::Production,
    );
    Arc::new(env)
}

#[test]
fn sandbox_ignores_production_variables() {
    let base = both_sets();
    let c = from_env_in(Overlay::new(&base, &[]), None).unwrap();
    assert_eq!(c.environment(), Environment::Sandbox);
    assert_eq!(c.client_id(), "SANDID1");
    let (token, app_key, secret_key) = c.secrets_for_test();
    assert_eq!(token.as_deref(), Some("sandbox-token-1"));
    assert_eq!(app_key.as_deref(), Some("sandbox-app-key-1"));
    assert_eq!(secret_key.as_deref(), Some("sandbox-secret-1"));
    assert_eq!(c.config().base_url, SANDBOX_BASE_URL);

    // With the sandbox variables gone nothing falls back to production: the message names the sandbox variable
    // and login command and no production variable, value or token file.
    let hidden: Vec<(&'static str, Option<&'static str>)> =
        SANDBOX_VARIABLES.iter().map(|(n, _)| (*n, None)).collect();
    let message = refused(from_env_in(Overlay::new(&base, &hidden), None));
    assert!(
        message.contains("TRADESMART_SANDBOX_CLIENT_ID"),
        "{message}"
    );
    assert!(message.contains(SANDBOX_COMMAND), "{message}");
    for (name, value) in PRODUCTION_VARIABLES {
        assert!(!message.contains(name), "{name}: {message}");
        assert!(!message.contains(value), "{value}: {message}");
    }
    assert!(!message.contains("production-saved-1"), "{message}");
    assert!(
        !message
            .replace("sandbox-token.json", "")
            .contains("token.json"),
        "{message}"
    );
    assert!(
        !message
            .replace("TRADESMART_SANDBOX_TOKEN_FILE", "")
            .contains("TRADESMART_TOKEN_FILE"),
        "{message}"
    );
}

#[test]
fn sandbox_uses_its_own_saved_login() {
    let mut env = test_env();
    let sand = env.root().join("sand").join("sandbox-token.json");
    env.set("TRADESMART_SANDBOX_TOKEN_FILE", sand.to_str().unwrap());
    env.set(ENVIRONMENT_VAR, "sandbox");
    save_login(&sand, "SANDID1", "sandbox-saved-1", Environment::Sandbox);
    let c = from_env_in(Arc::new(env), None).unwrap();
    assert_eq!(c.client_id(), "SANDID1");
    assert_eq!(c.secrets_for_test().0.as_deref(), Some("sandbox-saved-1"));
}

#[test]
fn the_sandbox_access_token_needs_the_sandbox_client_id() {
    let mut env = env_with(&[
        ("TRADESMART_CLIENT_ID", "PRODID1"), // ignored in the sandbox
        ("TRADESMART_SANDBOX_ACCESS_TOKEN", "sandbox-token-1"),
    ]);
    env.set(ENVIRONMENT_VAR, "sandbox");
    let message = refused(from_env_in(Arc::new(env), None));
    assert!(
        message.starts_with(
            "TRADESMART_SANDBOX_ACCESS_TOKEN is set but TRADESMART_SANDBOX_CLIENT_ID is not"
        ),
        "{message}"
    );
    assert!(message.contains(SANDBOX_COMMAND), "{message}");
}

#[test]
fn the_sandbox_without_a_token_names_the_sandbox_login() {
    let mut env = env_with(&[("TRADESMART_SANDBOX_CLIENT_ID", "SANDID1")]);
    env.set(ENVIRONMENT_VAR, "sandbox");
    let message = refused(from_env_in(Arc::new(env), None));
    assert!(
        message.contains("TRADESMART_SANDBOX_ACCESS_TOKEN is not set"),
        "{message}"
    );
    assert!(message.contains("sandbox-token.json"), "{message}");
    assert!(message.contains(SANDBOX_COMMAND), "{message}");
}

#[tokio::test]
async fn the_sandbox_missing_token_reason_names_the_sandbox_login() {
    let mut env = env_with(&[
        ("TRADESMART_SANDBOX_CLIENT_ID", "SANDID1"),
        ("TRADESMART_SANDBOX_APP_KEY", "sandbox-app-key-1"),
    ]);
    env.set(ENVIRONMENT_VAR, "sandbox");
    let c = from_env_in(Arc::new(env), None).unwrap();
    // A first call without a token: the authentication error names the sandbox login, never production's.
    let err = c
        .request(
            "Limits",
            crate::payload::Payload::new(),
            crate::client::RequestOptions::read(),
        )
        .await
        .unwrap_err();
    assert!(err.is_authentication(), "{err}");
    assert!(err.to_string().contains(SANDBOX_COMMAND), "{err}");
}

#[test]
fn production_ignores_sandbox_variables() {
    let mut env = env_with(&PRODUCTION_VARIABLES);
    for (name, value) in SANDBOX_VARIABLES {
        env.set(name, value);
    }
    let env = Arc::new(env);
    let c = from_env_in(Overlay::new(&env, &[]), None).unwrap();
    assert_eq!(c.environment(), Environment::Production);
    assert_eq!(c.client_id(), "PRODID1");
    let (token, app_key, secret_key) = c.secrets_for_test();
    assert_eq!(token.as_deref(), Some("production-token-1"));
    assert_eq!(app_key.as_deref(), Some("production-app-key-1"));
    assert_eq!(secret_key.as_deref(), Some("production-secret-1"));

    // With the production variables gone, a saved sandbox login and the sandbox variables are not used.
    save_login(
        &sandbox_file(&env),
        "SANDID1",
        "sandbox-saved-1",
        Environment::Sandbox,
    );
    let hidden: Vec<(&'static str, Option<&'static str>)> = PRODUCTION_VARIABLES
        .iter()
        .map(|(n, _)| (*n, None))
        .collect();
    let message = refused(from_env_in(Overlay::new(&env, &hidden), None));
    assert!(
        message.contains("TRADESMART_CLIENT_ID is not set"),
        "{message}"
    );
    assert!(!message.contains("TRADESMART_SANDBOX"), "{message}");
    assert!(!message.contains("--sandbox"), "{message}");
}

#[test]
fn copied_production_file_refused_in_sandbox() {
    let mut env = test_env();
    let production = production_file(&env);
    save_login(
        &production,
        "PRODID1",
        "production-saved-1",
        Environment::Production,
    );
    let copy = env.root().join("sand").join("sandbox-token.json");
    std::fs::create_dir_all(copy.parent().unwrap()).unwrap();
    std::fs::copy(&production, &copy).unwrap();
    env.set("TRADESMART_SANDBOX_TOKEN_FILE", copy.to_str().unwrap());
    env.set(ENVIRONMENT_VAR, "sandbox");
    let message = refused(from_env_in(Arc::new(env), None));
    assert!(
        message.contains(&format!(
            "the saved login at {} is for production; log in with: {SANDBOX_COMMAND}",
            copy.display()
        )),
        "{message}"
    );
    assert!(!message.contains("production-saved-1"), "{message}");
}

#[test]
fn a_sandbox_file_is_refused_in_production() {
    let env = test_env();
    let path = production_file(&env);
    save_login(&path, "SANDID1", "sandbox-saved-1", Environment::Sandbox);
    let message = refused(from_env_in(Arc::new(env), None));
    assert!(
        message.contains(&format!(
            "the saved login at {} is for the sandbox; log in with: tradesmart login",
            path.display()
        )),
        "{message}"
    );
    assert!(!message.contains("sandbox-saved-1"), "{message}");
}

// ----------------------------------------------------------------------------- streams

fn client_for(token: &str, config: ClientConfig) -> AsyncTradeSmart {
    client_with_token("SANDID1", token, config)
}

fn client_with_token(client_id: &str, token: &str, config: ClientConfig) -> AsyncTradeSmart {
    AsyncTradeSmart::with_deps(
        client_id,
        ClientOptions::default().access_token(token).config(config),
        MemoryTransport::new(),
        Arc::new(test_env()),
    )
    .unwrap()
}

#[tokio::test]
async fn stream_from_sandbox_client_uses_sandbox_ws() {
    let c = client_for("sandbox-token-1", sandbox());
    let stream = AsyncTradeSmartStream::from_client(&c, StreamOptions::default()).unwrap();
    assert_eq!(stream.environment(), Environment::Sandbox);
    assert_eq!(
        stream.address_and_token(),
        (SANDBOX_WS_URL.to_owned(), "sandbox-token-1".to_owned())
    );
    let shown = format!("{stream:?}");
    assert!(shown.contains("client_id: \"SANDID1\""), "{shown}");
    assert!(shown.contains("environment: sandbox"), "{shown}");
    assert!(!shown.contains("sandbox-token-1"), "{shown}");
    assert_eq!(
        shown,
        "AsyncTradeSmartStream { client_id: \"SANDID1\", environment: sandbox, state: DISCONNECTED }"
    );
    stream.close().await;
}

#[tokio::test]
async fn a_stream_from_client_resolves_a_passed_config_in_the_clients_environment() {
    let c = client_for("tok", sandbox());
    let config = ClientConfig {
        heartbeat_interval: std::time::Duration::from_secs(3),
        ..ClientConfig::default()
    };
    let stream =
        AsyncTradeSmartStream::from_client(&c, StreamOptions::default().config(config)).unwrap();
    assert_eq!(stream.environment(), Environment::Sandbox);
    assert_eq!(stream.address_and_token().0, SANDBOX_WS_URL);
    stream.close().await;
}

#[tokio::test]
async fn a_stream_from_client_refuses_the_other_environment() {
    for (client_env, config_env) in [
        (Environment::Sandbox, Environment::Production),
        (Environment::Production, Environment::Sandbox),
    ] {
        let c = client_for("tok", config_in(Some(client_env)));
        let options = StreamOptions::default().config(config_in(Some(config_env)));
        let message = refused(AsyncTradeSmartStream::from_client(&c, options));
        assert!(
            message.contains(config_env.as_str()) && message.contains(client_env.as_str()),
            "{message}"
        );
        assert!(
            message.ends_with(
                "; leave environment unset in the stream's config (or pass no config) and the stream takes \
                 the client's"
            ),
            "{message}"
        );
    }
}

#[tokio::test]
async fn the_stream_constructor_and_from_env_in_the_sandbox() {
    let plain =
        AsyncTradeSmartStream::new("X", StreamOptions::default().access_token("tok")).unwrap();
    assert_eq!(plain.environment(), Environment::Production);
    assert_eq!(
        format!("{plain:?}"),
        "AsyncTradeSmartStream { client_id: \"X\", environment: production, state: DISCONNECTED }"
    );
    plain.close().await;

    let mut env = env_with(&PRODUCTION_VARIABLES);
    for (name, value) in SANDBOX_VARIABLES {
        env.set(name, value);
    }
    env.set(ENVIRONMENT_VAR, "sandbox");
    let stream =
        AsyncTradeSmartStream::from_env_deps(StreamOptions::default(), Arc::new(env)).unwrap();
    assert_eq!(stream.environment(), Environment::Sandbox);
    assert_eq!(
        stream.address_and_token(),
        (SANDBOX_WS_URL.to_owned(), "sandbox-token-1".to_owned())
    );
    stream.close().await;
}

#[tokio::test]
async fn a_stream_refuses_the_production_host_in_the_sandbox() {
    let config = ClientConfig {
        ws_url: "wss://v2api.tradesmartonline.in/NorenWSAPI/x".to_owned(),
        ..sandbox()
    };
    let options = StreamOptions::default().access_token("tok").config(config);
    assert_eq!(
        refused(AsyncTradeSmartStream::new("X", options)),
        "environment 'sandbox' cannot use the production host in ws_url"
    );
}

#[test]
fn the_blocking_stream_resolves_the_same_way() {
    let options = blocking::StreamOptions::default()
        .access_token("tok")
        .config(sandbox());
    let stream = blocking::TradeSmartStream::new("X", options).unwrap();
    assert_eq!(stream.environment(), Environment::Sandbox);
    assert_eq!(
        format!("{stream:?}"),
        "TradeSmartStream { client_id: \"X\", environment: sandbox, state: DISCONNECTED }"
    );
}

// ----------------------------------------------------------------------------- reuse and logging

#[test]
fn resolved_config_reused_stays_sandbox() {
    let first = client(sandbox()).unwrap();
    let reused = ClientConfig {
        read_timeout: std::time::Duration::from_secs(20),
        ..first.config().clone()
    };
    let second = client(reused).unwrap();
    assert_eq!(second.environment(), Environment::Sandbox);
    assert_eq!(addresses(second.config()), addresses(first.config()));
    assert_eq!(
        second.config().read_timeout,
        std::time::Duration::from_secs(20)
    );
}

#[test]
fn a_reused_production_config_conflicts_with_a_sandbox_variable() {
    let config = client(ClientConfig::default()).unwrap().config().clone();
    let mut env = sandbox_env();
    env.set(ENVIRONMENT_VAR, "sandbox");
    let message = refused(from_env_in(Arc::new(env), Some(config)));
    assert!(
        message.contains("conflicts with the config's environment 'production'"),
        "{message}"
    );
}

fn sandbox_lines(text: &str) -> Vec<String> {
    logged(text, "INFO", "tradesmart")
        .into_iter()
        .filter(|line| line.starts_with("sandbox environment"))
        .collect()
}

#[tokio::test]
async fn the_info_line_is_logged_once_in_the_sandbox() {
    let (logs, _guard) = capture_logs();
    let c = client(sandbox()).unwrap();
    assert_eq!(
        sandbox_lines(&logs.text()),
        [format!("sandbox environment: REST host {}", sandbox_host())]
    );
    drop(c);
    let (logs, _guard) = capture_logs();
    let s = AsyncTradeSmartStream::new(
        "X",
        StreamOptions::default()
            .access_token("tok")
            .config(sandbox()),
    )
    .unwrap();
    assert_eq!(
        sandbox_lines(&logs.text()),
        [format!("sandbox environment: REST host {}", sandbox_host())]
    );
    s.close().await;
    // Production, set or not, logs no such line.
    let (logs, _guard) = capture_logs();
    client(ClientConfig::default()).unwrap();
    client(config_in(Some(Environment::Production))).unwrap();
    assert!(sandbox_lines(&logs.text()).is_empty());
}

#[tokio::test]
async fn the_info_line_is_logged_once_per_object_from_env() {
    let (logs, _guard) = capture_logs();
    let mut env = sandbox_env();
    env.set(ENVIRONMENT_VAR, "sandbox");
    let env = Arc::new(env);
    let _client = from_env_in(Overlay::new(&env, &[]), None).unwrap();
    let stream =
        AsyncTradeSmartStream::from_env_deps(StreamOptions::default(), Overlay::new(&env, &[]))
            .unwrap();
    assert_eq!(sandbox_lines(&logs.text()).len(), 2); // one per object built
    stream.close().await;
}

#[test]
fn the_info_line_host_has_no_port() {
    let (logs, _guard) = capture_logs();
    let config = ClientConfig {
        base_url: "https://Proxy.Example:8443/api".to_owned(),
        ..sandbox()
    };
    client(config).unwrap();
    assert_eq!(
        sandbox_lines(&logs.text()),
        ["sandbox environment: REST host proxy.example"]
    );
}

// ----------------------------------------------------------------------------- internal helpers

#[test]
fn variables_per_environment() {
    let p = variables_for(Environment::Production);
    assert_eq!(
        [
            p.client_id,
            p.access_token,
            p.app_key,
            p.secret_key,
            p.token_file
        ],
        [
            "TRADESMART_CLIENT_ID",
            "TRADESMART_ACCESS_TOKEN",
            "TRADESMART_APP_KEY",
            "TRADESMART_SECRET_KEY",
            "TRADESMART_TOKEN_FILE",
        ]
    );
    let s = variables_for(Environment::Sandbox);
    assert_eq!(
        [
            s.client_id,
            s.access_token,
            s.app_key,
            s.secret_key,
            s.token_file
        ],
        [
            "TRADESMART_SANDBOX_CLIENT_ID",
            "TRADESMART_SANDBOX_ACCESS_TOKEN",
            "TRADESMART_SANDBOX_APP_KEY",
            "TRADESMART_SANDBOX_SECRET_KEY",
            "TRADESMART_SANDBOX_TOKEN_FILE",
        ]
    );
}

#[test]
fn the_login_command() {
    assert_eq!(login_command(Environment::Production), "tradesmart login");
    assert_eq!(login_command(Environment::Sandbox), SANDBOX_COMMAND);
}

#[test]
fn selected_by_variable() {
    for (value, expected) in [
        (None, None),
        (Some(""), None),
        (Some("  "), None),
        (Some("sandbox"), Some(Environment::Sandbox)),
        (Some(" PRODUCTION\n"), Some(Environment::Production)),
    ] {
        let mut env = test_env();
        if let Some(value) = value {
            env.set(ENVIRONMENT_VAR, value);
        }
        assert_eq!(
            environment_from_variable(&env).unwrap(),
            expected,
            "{value:?}"
        );
    }
}

#[test]
fn a_variable_that_is_not_unicode_is_refused() {
    let mut env = test_env();
    env.set_not_unicode(ENVIRONMENT_VAR);
    assert!(refused(environment_from_variable(&env)).contains(ENVIRONMENT_VAR));
}

#[test]
fn resolving_is_idempotent() {
    let resolved = resolve_config(&sandbox(), None, Environment::Production).unwrap();
    let again = resolve_config(&resolved, None, Environment::Production).unwrap();
    assert_eq!(addresses(&resolved), addresses(&again));
    assert_eq!(again.environment, Some(Environment::Sandbox));
}

#[test]
fn the_refusal_texts() {
    let path = "/x/my token.json";
    let arg = "'/x/my token.json'";
    assert_eq!(
        save_refusal(path, Environment::Sandbox, arg, false),
        format!(
            "{path} holds a sandbox login; use another --token-file, or remove it with: tradesmart logout --sandbox \
             --token-file {arg}"
        )
    );
    assert_eq!(
        save_refusal(path, Environment::Production, arg, true),
        format!(
            "{path} holds a production login; use another --token-file, or remove it with: tradesmart logout \
             --token-file {arg} (unset TRADESMART_ENVIRONMENT first)"
        )
    );
    assert_eq!(
        logout_refusal(path, Environment::Sandbox, arg, false),
        format!(
            "{path} holds a sandbox login; not removed; remove it with: tradesmart logout --sandbox --token-file {arg}"
        )
    );
    assert_eq!(
        logout_refusal(path, Environment::Production, arg, true),
        format!(
            "{path} holds a production login; not removed; remove it with: tradesmart logout --token-file {arg} \
             (unset TRADESMART_ENVIRONMENT first)"
        )
    );
}

#[test]
fn the_powershell_mark_follows_the_path_and_precedes_the_suffix() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("it's $here.json");
    let login = StoredLogin {
        client_id: "SYNTH1".to_owned(),
        access_token: Secret::new("synthetic-token-value"),
        issued_at: utc_now().with_timezone(&IST),
        expires_at: utc_now().with_timezone(&IST),
    };
    write_token_file(&path, &login, Platform::host(), Environment::Sandbox).unwrap();
    let why =
        crate::environments::refuse_save(&path, Environment::Production, Platform::Windows, true)
            .unwrap();
    assert!(
        why.ends_with(" (PowerShell) (unset TRADESMART_ENVIRONMENT first)"),
        "{why}"
    );
    let why = crate::environments::refuse_logout(
        &path,
        Environment::Production,
        Platform::Windows,
        false,
    )
    .unwrap();
    assert!(why.ends_with(" (PowerShell)"), "{why}");
}

#[test]
fn environment_parses_from_text_exactly() {
    assert_eq!(
        "sandbox".parse::<Environment>().unwrap(),
        Environment::Sandbox
    );
    assert_eq!(
        "production".parse::<Environment>().unwrap(),
        Environment::Production
    );
    for bad in ["Sandbox", " sandbox", "uat", ""] {
        let err = bad.parse::<Environment>().unwrap_err();
        assert!(err.is_configuration(), "{bad}");
        assert_eq!(
            err.to_string(),
            "environment must be 'production' or 'sandbox'"
        );
    }
}

#[test]
fn the_auth_note_names_environment_and_host() {
    use crate::environments::{Side, auth_note, display_host};
    assert_eq!(
        display_host("https://User@Example.COM/api/x"),
        "example.com"
    );
    assert_eq!(display_host("https://example.com:443/x"), "example.com");
    assert_eq!(
        display_host("https://example.com:8443/x"),
        "example.com:8443"
    );
    assert_eq!(display_host("http://example.com:80"), "example.com");
    assert_eq!(display_host("ws://[::1]:9000/x"), "[::1]:9000");
    assert_eq!(display_host("wss://[::1]:443"), "[::1]");
    let config = ClientConfig {
        environment: Some(Environment::Sandbox),
        base_url: "https://rest.example.com/api".to_owned(),
        ws_url: "wss://ws.example.com:9443/ws".to_owned(),
        ..ClientConfig::default()
    };
    assert_eq!(
        auth_note(&config, Side::Client),
        " (this client: sandbox, rest.example.com)"
    );
    assert_eq!(
        auth_note(&config, Side::Stream),
        " (this stream: sandbox, ws.example.com:9443)"
    );
}

#[test]
fn the_environment_is_displayed_in_lower_case() {
    assert_eq!(Environment::Production.to_string(), "production");
    assert_eq!(Environment::Sandbox.to_string(), "sandbox");
    assert_eq!(Environment::Sandbox.as_str(), "sandbox");
}

#[test]
fn the_public_names_are_exported() {
    // Compiles only while the crate root re-exports them.
    let _ = (
        crate::SANDBOX_BASE_URL,
        crate::SANDBOX_WS_URL,
        crate::SANDBOX_AUTHORIZE_URL,
        crate::SANDBOX_SCRIPT_MASTER_BASE_URL,
    );
    let _: crate::Environment = crate::Environment::Sandbox;
    let _: Option<crate::Environment> = crate::ClientConfig::default().environment;
}

// ----------------------------------------------------------------------------- the blocking side, one INFO line

#[test]
fn blocking_stream_from_sandbox_client_uses_sandbox_ws() {
    let c = blocking::TradeSmart::wrap(client_for("sandbox-token-1", sandbox())).unwrap();
    let stream =
        blocking::TradeSmartStream::from_client(&c, blocking::StreamOptions::default()).unwrap();
    assert_eq!(stream.environment(), Environment::Sandbox);
    assert_eq!(
        stream.address_and_token(),
        (SANDBOX_WS_URL.to_owned(), "sandbox-token-1".to_owned())
    );
    let shown = format!("{stream:?}");
    assert_eq!(
        shown,
        "TradeSmartStream { client_id: \"SANDID1\", environment: sandbox, state: DISCONNECTED }"
    );
    assert!(!shown.contains("sandbox-token-1"), "{shown}");
    stream.close();
    c.close();
}

#[test]
fn blocking_resolved_config_reused_stays_sandbox() {
    let first = blocking::TradeSmart::new(
        "X",
        ClientOptions::default()
            .access_token("tok")
            .config(sandbox()),
    )
    .unwrap();
    let reused = ClientConfig {
        read_timeout: std::time::Duration::from_secs(20),
        ..first.config().clone()
    };
    let second = blocking::TradeSmart::new(
        "X",
        ClientOptions::default().access_token("tok").config(reused),
    )
    .unwrap();
    assert_eq!(second.environment(), Environment::Sandbox);
    assert_eq!(addresses(second.config()), addresses(first.config()));
    assert_eq!(
        addresses(second.config()),
        [
            SANDBOX_BASE_URL.to_owned(),
            SANDBOX_WS_URL.to_owned(),
            SANDBOX_AUTHORIZE_URL.to_owned(),
            SANDBOX_SCRIPT_MASTER_BASE_URL.to_owned(),
        ]
    );
    // A stream built from the reused configuration stays in the sandbox too.
    let stream = blocking::TradeSmartStream::from_client(
        &second,
        blocking::StreamOptions::default().config(second.config().clone()),
    )
    .unwrap();
    assert_eq!(stream.environment(), Environment::Sandbox);
    stream.close();
}

#[tokio::test]
async fn a_sandbox_stream_logs_one_info_line_even_after_its_script_client_is_made() {
    let (logs, _guard) = capture_logs();
    let stream = AsyncTradeSmartStream::new(
        "X",
        StreamOptions::default()
            .access_token("tok")
            .config(sandbox()),
    )
    .unwrap();
    // The first live chain makes the stream's own script client from its configuration.
    let script = stream.script_client_for_test().unwrap();
    assert_eq!(script.environment(), Environment::Sandbox);
    assert_eq!(
        sandbox_lines(&logs.text()),
        [format!("sandbox environment: REST host {}", sandbox_host())]
    );
    stream.close().await;
}

/// A production client and a sandbox client in one process do not mix: each request goes to its own
/// host, with its own token, and each client reports its own environment.
#[tokio::test]
async fn production_and_sandbox_clients_side_by_side() {
    let reply = std::fs::read_to_string(crate::testsupport::spec_path(
        "test-fixtures/user_details_success.json",
    ))
    .unwrap();
    let production_transport = MemoryTransport::new();
    let sandbox_transport = MemoryTransport::new();
    production_transport.set_fallback(MemReply::ok(&reply));
    sandbox_transport.set_fallback(MemReply::ok(&reply));
    let production = AsyncTradeSmart::with_deps(
        "PRODID1",
        ClientOptions::default().access_token("production-token-1"),
        production_transport.clone(),
        Arc::new(test_env()),
    )
    .unwrap();
    let sandbox = AsyncTradeSmart::with_deps(
        "SANDID1",
        ClientOptions::default()
            .access_token("sandbox-token-1")
            .config(sandbox()),
        sandbox_transport.clone(),
        Arc::new(test_env()),
    )
    .unwrap();

    production.profile().await.unwrap();
    sandbox.profile().await.unwrap();

    assert_eq!(production.environment(), Environment::Production);
    assert_eq!(sandbox.environment(), Environment::Sandbox);
    let seen_by_production = production_transport.requests();
    let seen_by_sandbox = sandbox_transport.requests();
    assert_eq!(seen_by_production.len(), 1);
    assert_eq!(seen_by_sandbox.len(), 1);
    assert!(
        seen_by_production[0]
            .url
            .starts_with(&ClientConfig::default().base_url)
    );
    assert!(!seen_by_production[0].url.starts_with(SANDBOX_BASE_URL));
    assert!(seen_by_sandbox[0].url.starts_with(SANDBOX_BASE_URL));
    assert_eq!(
        seen_by_production[0].authorization().as_deref(),
        Some("Bearer production-token-1")
    );
    assert_eq!(
        seen_by_sandbox[0].authorization().as_deref(),
        Some("Bearer sandbox-token-1")
    );
    production.close().await;
    sandbox.close().await;
}

// ----------------------------------------------------------------------------- the notes of a delayed token error

const VARIABLE_NOTE_TEXT: &str = "(selected by TRADESMART_ENVIRONMENT=sandbox; unset it, or set it to production, for your live account)";

#[tokio::test]
async fn the_first_call_without_a_token_ends_with_the_variable_note() {
    let env = env_with(&[
        (ENVIRONMENT_VAR, "sandbox"),
        ("TRADESMART_SANDBOX_CLIENT_ID", "SANDID1"),
        ("TRADESMART_SANDBOX_APP_KEY", "synthetic-sandbox-app-key"),
    ]);
    let c = from_env_in(Arc::new(env), None).unwrap();
    let err = c.profile().await.unwrap_err();
    let text = err.to_string();
    assert!(
        text.starts_with("No access token set: there is no saved login at "),
        "{text}"
    );
    assert!(
        text.ends_with(&format!(
            ", or call generate_session() {VARIABLE_NOTE_TEXT}"
        )),
        "{text}"
    );

    // The config chose the sandbox: no note.
    let env = env_with(&[
        ("TRADESMART_SANDBOX_CLIENT_ID", "SANDID1"),
        ("TRADESMART_SANDBOX_APP_KEY", "synthetic-sandbox-app-key"),
    ]);
    let c = from_env_in(Arc::new(env), Some(config_in(Some(Environment::Sandbox)))).unwrap();
    let text = c.profile().await.unwrap_err().to_string();
    assert!(text.ends_with(", or call generate_session()"), "{text}");
}

#[tokio::test]
async fn a_production_first_call_points_at_the_default_sandbox_login() {
    // The default sandbox file (beside the default production one), not the one a sandbox variable names.
    let mut env = test_env();
    env.set("TRADESMART_CLIENT_ID", "PRODID1");
    env.set("TRADESMART_APP_KEY", "synthetic-app-key");
    let env: Arc<dyn ProcessEnvironment> = Arc::new(env);
    let default_sandbox =
        crate::token::default_token_path(env.as_ref(), Environment::Sandbox).unwrap();
    save_login(
        &default_sandbox,
        "SANDID1",
        "synthetic-sandbox-token",
        Environment::Sandbox,
    );
    let c = from_env_in(Arc::clone(&env), None).unwrap();
    let text = c.profile().await.unwrap_err().to_string();
    assert!(
        text.ends_with(&format!(
            ", or call generate_session() (a sandbox login exists at {}; for the sandbox set environment sandbox or \
             TRADESMART_ENVIRONMENT=sandbox)",
            default_sandbox.display()
        )),
        "{text}"
    );
    assert!(!text.contains("synthetic-sandbox-token"), "{text}");
}
