//! `environment.json` (contract §6.8, §4.2): the environment switch. Six kinds of case: `resolve` (a configuration,
//! optionally `TRADESMART_ENVIRONMENT`, built by the plain constructor or by `from_env`, as a client or a stream, with
//! the WARNING lines it logged), `variables` (which variables each environment reads, for a client and a stream, and
//! the notes of a `from_env` error), `token_file` (the default file names, and the token file's environment on read,
//! save and logout), `auth_note`, `server_auth` and `generate_session` (the environment note on an authentication
//! refusal the server sent). The vectors' messages name the Python login and logout commands; this SDK's
//! `tradesmart login` / `tradesmart logout` are mapped back to them. The process environment is always an injected
//! fake.

use super::config_defaults::to_config_value;
use super::skips;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use chrono::{DateTime, Utc};
use serde_json::{Value, json};

use crate::client::{AsyncTradeSmart, ClientOptions, FromEnvOptions};
use crate::config::{ClientConfig, SANDBOX_BASE_URL};
use crate::core::json::parse_json;
use crate::env::Platform;
use crate::environments::{
    ENVIRONMENT_VAR, Environment, login_command, refuse_logout, refuse_save, variables_for,
};
use crate::error::Error;
use crate::raw::{RawObject, RawValue};
use crate::secret::Secret;
use crate::shell::command_arg;
use crate::stream::{AsyncTradeSmartStream, StreamOptions};
use crate::testsupport::memory_transport::{MemReply, MemoryTransport};
use crate::testsupport::{FakeEnv, capture_logs, load_vectors, object, string, test_env};
use crate::token::StoredLogin;
use crate::token::keys::key_file_path;
use crate::token::resolve_token_path;
use crate::token::store::{read_token_file, write_token_file};

/// The values both environments' variables hold in every `resolve` case.
const SYNTHETIC: [(&str, &str); 4] = [
    ("TRADESMART_CLIENT_ID", "PRODID1"),
    ("TRADESMART_ACCESS_TOKEN", "production-token-1"),
    ("TRADESMART_SANDBOX_CLIENT_ID", "SANDID1"),
    ("TRADESMART_SANDBOX_ACCESS_TOKEN", "sandbox-token-1"),
];

/// The token a stream of a `resolve` or `auth_note` case is built with.
const STREAM_TOKEN: &str = "synthetic-stream-token-1";

/// The two `from_env` notes (contract §6.8): the variable note, and the sandbox-login pointer in its two wordings
/// (`<path>` the default sandbox token file).
const VARIABLE_NOTE: &str = " (selected by TRADESMART_ENVIRONMENT=sandbox; unset it, or set it to production, for your live account)";
const POINTER: &str = " (a sandbox login exists at <path>; for the sandbox set environment sandbox or TRADESMART_ENVIRONMENT=sandbox)";
const POINTER_IN_CONFIG: &str =
    " (a sandbox login exists at <path>; for the sandbox set environment sandbox in the config)";

fn to_json(raw: &RawValue) -> Value {
    serde_json::from_str(&raw.to_json_string()).unwrap()
}

/// The sandbox host, the host of `SANDBOX_BASE_URL` (the vectors write `<sandbox-host>` for it).
fn sandbox_host() -> String {
    let rest = SANDBOX_BASE_URL.split_once("://").unwrap().1;
    rest.split('/').next().unwrap().to_owned()
}

/// `raw` with the sandbox-host placeholders replaced (plain ASCII, so the JSON text can be edited as text).
fn unmark(raw: &RawValue) -> RawValue {
    let host = sandbox_host();
    let text = raw
        .to_json_string()
        .replace("<sandbox-host>", &host)
        .replace("<SANDBOX-HOST>", &host.to_uppercase());
    parse_json(text.as_bytes()).unwrap()
}

fn environment_of(input: &RawObject) -> Environment {
    match input.get("environment") {
        Some(RawValue::String(s)) if s == "sandbox" => Environment::Sandbox,
        _ => Environment::Production,
    }
}

fn configuration_error(case: &str, err: &Error) -> Value {
    assert!(err.is_configuration(), "{case}: {err:?}");
    json!({"error": "ConfigurationError", "message": err.to_string()})
}

/// The configuration of `input.config`, or the error `from_map` gives.
fn config_of(case: &str, input: &RawObject) -> Result<ClientConfig, Error> {
    let overrides = object(input.get("config").unwrap());
    let values: Vec<(&str, _)> = overrides
        .iter()
        .map(|(k, v)| (k, to_config_value(case, v)))
        .collect();
    ClientConfig::from_map(&values)
}

fn flag(input: &RawObject, key: &str) -> bool {
    matches!(input.get(key), Some(RawValue::Bool(true)))
}

// ---- resolve ----

fn addresses(config: &ClientConfig, environment: Environment, warnings: Vec<String>) -> Value {
    json!({
        "base_url": config.base_url,
        "ws_url": config.ws_url,
        "authorize_url": config.authorize_url,
        "script_master_base_url": config.script_master_base_url,
        "environment": environment.as_str(),
        "warnings": warnings,
    })
}

/// The WARNING (and ERROR) lines on the SDK's main logger in `text`, in order.
fn warnings_in(text: &str) -> Vec<String> {
    let mut lines: Vec<(usize, String)> = Vec::new();
    for level in ["WARN", "ERROR"] {
        let marker = format!("{level} tradesmart: ");
        for (at, line) in text.lines().enumerate() {
            if let Some(i) = line.find(&marker) {
                lines.push((at, line[i + marker.len()..].to_owned()));
            }
        }
    }
    lines.sort();
    lines.into_iter().map(|(_, line)| line).collect()
}

async fn resolve(case: &str, input: &RawObject) -> Value {
    let mut env = test_env();
    for (name, value) in SYNTHETIC {
        env.set(name, value);
    }
    if let Some(RawValue::String(variable)) = input.get("variable") {
        // The plain constructor never reads it, even a bad one: it is in the injected environment too.
        env.set(ENVIRONMENT_VAR, variable);
    }
    let config = match config_of(case, input) {
        Ok(config) => config,
        Err(err) => return configuration_error(case, &err),
    };
    let from_env = flag(input, "from_env");
    let (logs, guard) = capture_logs();
    if flag(input, "stream") {
        let built = if from_env {
            AsyncTradeSmartStream::from_env_deps(
                StreamOptions::default().config(config),
                Arc::new(env),
            )
        } else {
            AsyncTradeSmartStream::new(
                "X",
                StreamOptions::default()
                    .access_token(STREAM_TOKEN)
                    .config(config),
            )
        };
        drop(guard);
        return match built {
            Err(err) => configuration_error(case, &err),
            Ok(stream) => {
                let shown = addresses(
                    &stream.resolved_config_for_test(),
                    stream.environment(),
                    warnings_in(&logs.text()),
                );
                stream.close().await;
                shown
            }
        };
    }
    let built = if from_env {
        AsyncTradeSmart::from_env_deps(
            FromEnvOptions::default().config(config),
            Arc::new(env),
            Some(MemoryTransport::new()),
        )
    } else {
        AsyncTradeSmart::with_deps(
            "X",
            ClientOptions::default().config(config),
            MemoryTransport::new(),
            Arc::new(env),
        )
    };
    drop(guard);
    match built {
        Err(err) => configuration_error(case, &err),
        Ok(client) => addresses(
            client.config(),
            client.environment(),
            warnings_in(&logs.text()),
        ),
    }
}

// ---- variables ----

/// The sorted `TRADESMART_*` variables a message names.
fn names_in(message: &str) -> Vec<Value> {
    let mut names = vec![ENVIRONMENT_VAR];
    for environment in [Environment::Production, Environment::Sandbox] {
        let v = variables_for(environment);
        names.extend([
            v.client_id,
            v.access_token,
            v.app_key,
            v.secret_key,
            v.token_file,
        ]);
    }
    names.sort_unstable();
    names
        .into_iter()
        .filter(|name| message.contains(name))
        .map(Value::from)
        .collect()
}

/// How many times `message` names this SDK's own login command of `environment`: `tradesmart login` (with
/// ` --sandbox` for the sandbox), never counting another SDK's command that holds it (`python -m tradesmart login`,
/// `npx tradesmart login`) nor, for production, the sandbox one.
fn own_logins(message: &str, environment: Environment) -> usize {
    let command = login_command(environment);
    message
        .match_indices(command)
        .filter(|(at, _)| {
            let before = &message[..*at];
            let after = &message[at + command.len()..];
            !before.ends_with("python -m ")
                && !before.ends_with("npx ")
                && (environment == Environment::Sandbox || !after.starts_with(" --sandbox"))
        })
        .count()
}

/// Whose login command a message names: the sandbox's (checked first, it holds the other as a prefix),
/// production's, or none; and how many times.
fn login_for(message: &str) -> (Value, usize) {
    for (environment, word) in [
        (Environment::Sandbox, "sandbox"),
        (Environment::Production, "production"),
    ] {
        let count = own_logins(message, environment);
        if count > 0 {
            return (json!(word), count);
        }
    }
    (Value::Null, 0)
}

fn set_all(env: &mut FakeEnv, set: &RawObject, token_folder: &Path) {
    let folder = token_folder.display().to_string();
    for (name, value) in set.iter() {
        env.set(name, &string(value).replace("<token-folder>", &folder));
    }
}

/// The pinned note `message` ends with, `<path>` standing for `sandbox_default`, or null.
fn ends_with(message: &str, sandbox_default: &Path) -> Value {
    let path = sandbox_default.display().to_string();
    for note in [VARIABLE_NOTE, POINTER, POINTER_IN_CONFIG] {
        if message.ends_with(&note.replace("<path>", &path)) {
            return json!(note);
        }
    }
    Value::Null
}

fn variable_failure(case: &str, err: &Error, sandbox_default: &Path) -> Value {
    assert!(
        err.is_configuration() || err.is_authentication(),
        "{case}: {err:?}"
    );
    let message = err.to_string();
    let (login, count) = login_for(&message);
    json!({
        "error": err.contract_name(),
        "names": names_in(&message),
        "login_for": login,
        "login_count": count,
        "ends_with": ends_with(&message, sandbox_default),
    })
}

/// A valid login with the case's extra fields (its dates long past).
fn login_content(extra: &RawObject) -> String {
    let mut content = json!({
        "client_id": "TEST123",
        "access_token": "synthetic-token",
        "issued_at": "2026-11-10T09:15:30+05:30",
        "expires_at": "2026-11-11T06:00:00+05:30",
    });
    let map = content.as_object_mut().unwrap();
    for (key, value) in extra.iter() {
        map.insert(key.to_owned(), to_json(value));
    }
    content.to_string()
}

/// Writes each file of `input.saved` into `folder`.
fn write_saved(folder: &Path, saved: Option<&RawValue>) {
    let Some(RawValue::Object(saved)) = saved else {
        return;
    };
    for (name, content) in saved.iter() {
        let path = folder.join(name);
        match content {
            RawValue::String(s) => {
                assert_eq!(s, "not_json");
                write_raw(&path, "{not json");
            }
            RawValue::Object(extra) => write_raw(&path, &login_content(extra)),
            other => panic!("unknown saved content {other:?}"),
        }
    }
}

async fn variables(case: &str, input: &RawObject) -> Value {
    let mut env = test_env();
    // No production token file variable: the defaults lie in the temporary folders.
    env.remove("TRADESMART_TOKEN_FILE");
    let default_file = resolve_token_path(&env, Environment::Production).unwrap();
    let token_folder = default_file.parent().unwrap().to_path_buf();
    let sandbox_default: PathBuf = token_folder.join("sandbox-token.json");
    set_all(&mut env, object(input.get("set").unwrap()), &token_folder);
    if let Some(RawValue::String(variable)) = input.get("variable") {
        env.set(ENVIRONMENT_VAR, variable);
    }
    write_saved(&token_folder, input.get("saved"));
    let config = config_of(case, input).unwrap();
    if flag(input, "stream") {
        return match AsyncTradeSmartStream::from_env_deps(
            StreamOptions::default().config(config),
            Arc::new(env),
        ) {
            Err(err) => variable_failure(case, &err, &sandbox_default),
            Ok(stream) => {
                let (_, token) = stream.address_and_token();
                let shown = json!({
                    "environment": stream.environment().as_str(),
                    "client_id": stream.client_id(),
                    "access_token": token,
                });
                stream.close().await;
                shown
            }
        };
    }
    match AsyncTradeSmart::from_env_deps(
        FromEnvOptions::default().config(config),
        Arc::new(env),
        Some(MemoryTransport::new()),
    ) {
        Err(err) => variable_failure(case, &err, &sandbox_default),
        Ok(client) => {
            // An App Key without a token builds a client; its first call names why there is no token.
            let (token, app_key, secret_key) = client.secrets_for_test();
            json!({
                "environment": client.environment().as_str(),
                "client_id": client.client_id(),
                "access_token": token,
                "app_key": app_key,
                "secret_key": secret_key,
            })
        }
    }
}

// ---- token_file ----

/// Maps this SDK's login and logout commands to the Python ones the vectors name.
fn in_python_words(text: &str) -> String {
    text.replace("tradesmart log", "python -m tradesmart log")
}

fn write_raw(path: &Path, text: &str) {
    std::fs::create_dir_all(path.parent().unwrap()).unwrap();
    std::fs::write(path, text).unwrap();
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o600)).unwrap();
    }
}

fn file_name(path: &Path) -> String {
    path.file_name().unwrap().to_string_lossy().into_owned()
}

fn default_path(input: &RawObject, environment: Environment) -> Value {
    let mut env = test_env();
    env.remove("TRADESMART_TOKEN_FILE");
    // The default lies in the production default's folder; a variable names its own file.
    let default_file = resolve_token_path(&env, Environment::Production).unwrap();
    let folder = default_file.parent().unwrap().to_path_buf();
    set_all(&mut env, object(input.get("set").unwrap()), &folder);
    let file = resolve_token_path(&env, environment).unwrap();
    let from = if file.parent() == default_file.parent() {
        "default"
    } else {
        "variable"
    };
    json!({"name": file_name(&file), "from": from})
}

fn reader_now() -> DateTime<Utc> {
    DateTime::parse_from_rfc3339("2026-11-10T04:00:00Z")
        .unwrap()
        .to_utc()
}

/// Whether `TRADESMART_ENVIRONMENT` as `input.variable` sets it is set (not blank).
fn variable_set(input: &RawObject) -> bool {
    matches!(input.get("variable"), Some(RawValue::String(s)) if !s.trim().is_empty())
}

fn token_file(input: &RawObject) -> Value {
    let operation = string(input.get("operation").unwrap());
    let environment = environment_of(input);
    if operation == "default_path" {
        return default_path(input, environment);
    }
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("vectors").join("token-file.json");
    match operation {
        "keys_file_name" => return json!({"name": file_name(&key_file_path(&path, environment))}),
        "write" => {
            let issued = DateTime::parse_from_rfc3339("2026-11-10T09:15:30+05:30").unwrap();
            let login = StoredLogin {
                client_id: "TEST123".to_owned(),
                access_token: Secret::new("synthetic-token"),
                issued_at: issued,
                expires_at: crate::auth::next_expiry(&issued).unwrap(),
            };
            write_token_file(&path, &login, Platform::host(), environment).unwrap();
            let file = parse_json(&std::fs::read(&path).unwrap()).unwrap();
            let file = object(&file);
            let keys: Vec<&str> = file.keys().collect();
            let held = file.get("environment").map_or(Value::Null, to_json);
            return json!({"keys": keys, "environment": held});
        }
        _ => {}
    }
    match input.get("existing") {
        None | Some(RawValue::Null) => {}
        Some(RawValue::String(s)) => {
            assert_eq!(s, "not_json");
            write_raw(&path, "{not json");
        }
        Some(RawValue::Object(extra)) => write_raw(&path, &login_content(extra)),
        Some(other) => panic!("unknown existing {other:?}"),
    }
    let shown = path.display().to_string();
    let (path_arg, powershell_only) = command_arg(&shown, Platform::host());
    assert!(!powershell_only, "the vectors' paths never need the mark");
    let say = |text: &str| {
        in_python_words(
            &text
                .replace(&path_arg, "<path-arg>")
                .replace(&shown, "<path>"),
        )
    };
    match operation {
        "read" => match read_token_file(&path, reader_now(), Platform::host(), environment) {
            Err(err) => {
                assert!(err.is_configuration(), "{err:?}");
                json!({"error": "invalid", "message": say(&err.to_string())})
            }
            Ok(login) => json!({"client_id": login.unwrap().client_id}),
        },
        "save" | "logout" => {
            let set = variable_set(input);
            let refusal = if operation == "save" {
                refuse_save(&path, environment, Platform::host(), set)
            } else {
                refuse_logout(&path, environment, Platform::host(), set)
            };
            match refusal {
                None => json!({"allowed": true}),
                Some(text) => json!({"error": "refused", "message": say(&text)}),
            }
        }
        other => panic!("unknown operation {other}"),
    }
}

// ---- auth_note, server_auth, generate_session ----

async fn auth_note(case: &str, input: &RawObject) -> Value {
    let config = config_of(case, input).unwrap();
    let note = match string(input.get("side").unwrap()) {
        "client" => {
            let client = AsyncTradeSmart::with_deps(
                "X",
                ClientOptions::default().config(config),
                MemoryTransport::new(),
                Arc::new(test_env()),
            )
            .unwrap();
            client.auth_note_for_test().to_owned()
        }
        "stream" => {
            let stream = AsyncTradeSmartStream::new(
                "X",
                StreamOptions::default()
                    .access_token(STREAM_TOKEN)
                    .config(config),
            )
            .unwrap();
            let note = stream.auth_note_for_test();
            stream.close().await;
            note
        }
        other => panic!("{case}: unknown side {other}"),
    };
    json!({"note": note})
}

/// A client of `input.config` whose every request gets `input.status` / `input.body`.
fn replying_client(case: &str, input: &RawObject, options: ClientOptions) -> AsyncTradeSmart {
    let config = config_of(case, input).unwrap();
    let transport = MemoryTransport::new();
    let status = match input.get("status") {
        Some(RawValue::Number(n)) => n.as_str().parse().unwrap(),
        other => panic!("{case}: status {other:?}"),
    };
    transport.set_fallback(MemReply::status(status, string(input.get("body").unwrap())));
    AsyncTradeSmart::with_deps("X", options.config(config), transport, Arc::new(test_env()))
        .unwrap()
}

fn failure(err: &Error) -> Value {
    json!({"error": err.contract_name(), "message": err.to_string()})
}

async fn server_auth(case: &str, input: &RawObject) -> Value {
    let client = replying_client(
        case,
        input,
        ClientOptions::default().access_token("synthetic-token-1"),
    );
    match client.margins().await {
        Ok(_) => panic!("{case}: the call succeeded"),
        Err(err) => failure(&err),
    }
}

async fn generate_session(case: &str, input: &RawObject) -> Value {
    let client = replying_client(
        case,
        input,
        ClientOptions::default()
            .app_key("synthetic-app-key-1")
            .secret_key(Secret::new("synthetic-secret-key-1")),
    );
    match client.generate_session("synthetic-code-1").await {
        Ok(_) => panic!("{case}: the exchange succeeded"),
        Err(err) => failure(&err),
    }
}

#[tokio::test]
async fn every_case() {
    let vectors = load_vectors("environment.json");
    assert_eq!(
        vectors.cases.len(),
        162,
        "the vector file changed: every case must be checked"
    );
    for case in &vectors.cases {
        skips::ran("environment.json", &case.name);
        let raw_input = unmark(&case.input);
        let input = object(&raw_input);
        let got = match string(input.get("function").unwrap()) {
            "resolve" => resolve(&case.name, input).await,
            "variables" => variables(&case.name, input).await,
            "token_file" => token_file(input),
            "auth_note" => auth_note(&case.name, input).await,
            "server_auth" => server_auth(&case.name, input).await,
            "generate_session" => generate_session(&case.name, input).await,
            other => panic!("{}: unknown function {other}", case.name),
        };
        let want = to_json(&unmark(&case.expected));
        assert_eq!(got, want, "{}", case.name);
    }
    skips::finish("environment.json");
}
