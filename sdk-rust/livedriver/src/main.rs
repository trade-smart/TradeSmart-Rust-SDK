//! The live-order driver (`specifications/live-driver.md`, protocol 2): the child process the shared live-order
//! harness starts to make the matrix's state-changing calls with this SDK. JSON lines in on stdin, JSON lines out on
//! stdout (nothing else is ever written there), masked logs on stderr.
//!
//! It refuses to start, exit status 2 with one line on stderr, before any client exists, unless the harness's per-run
//! nonce (`TRADESMART_LIVE_DRIVER_RUN`) and both order opt-ins (`TRADESMART_LIVE_TESTS=1`,
//! `TRADESMART_LIVE_ORDER_TESTS=1`) are set, and `TRADESMART_LIVE_DRIVER_ORDER_RATE`, when set, is a plain integer from
//! 10 to 600. It holds no gate of its own beyond that (every gate stays in the harness), never logs in, and never sends
//! a call it was not asked for. The blocking client is built by `TradeSmart::from_env_with` for the environment the
//! harness selected (`TRADESMART_ENV`), with the SDK's own timeouts; outside production it reads that environment's
//! own token file (the driver-only `from_env_with_token_file`, which leaves the process environment unchanged).
//!
//! Build (from `sdk-rust/`): `docker compose run --rm dev sh scripts/build-livedriver.sh` (static, musl, with the
//! response tap; copied to `bin/livedriver`).

use std::io;
use std::path::{Path, PathBuf};

use livedriver::errors::{Masker, MaskingWriter, is_secret_variable};
use livedriver::plan::{
    ORDER_RATE_VARIABLE, PRODUCTION, Plan, TokenPaths, order_rate, plan_environment,
};
use livedriver::protocol::{EXIT_REFUSED, Hello, TAPPED, serve_stdio};
#[cfg(tradesmart_livedriver)]
use tradesmart::FromEnvOptions;
use tradesmart::TradeSmart;

fn main() {
    std::process::exit(run());
}

/// Why the driver must not start (`live-driver.md`, "Start-up refusal"), or `None`: the nonce, both order opt-ins,
/// and the order rate when it is set.
fn start_refusal(lookup: &dyn Fn(&str) -> Option<String>) -> Option<String> {
    let nonce = lookup("TRADESMART_LIVE_DRIVER_RUN").unwrap_or_default();
    if nonce.trim().is_empty() {
        return Some(
            "refusing to start: TRADESMART_LIVE_DRIVER_RUN is not set (the live-order harness gives each run a nonce; \
             a driver started by hand has none)"
                .to_owned(),
        );
    }
    for name in ["TRADESMART_LIVE_TESTS", "TRADESMART_LIVE_ORDER_TESTS"] {
        let value = lookup(name).unwrap_or_default();
        if value != "1" {
            return Some(format!(
                "refusing to start: {name} must be 1 (both order opt-ins)"
            ));
        }
    }
    if let Some(text) = lookup(ORDER_RATE_VARIABLE) {
        if order_rate(&text).is_none() {
            return Some(format!(
                "refusing to start: {ORDER_RATE_VARIABLE} must be a plain integer from 10 to 600 (the harness sets it \
                 only with the mock-only rate switch on)"
            ));
        }
    }
    None
}

/// The process environment's value of `name` (text that is not Unicode counts as unset).
fn env_value(name: &str) -> Option<String> {
    std::env::var(name).ok()
}

/// The program: the refusal checks first, then the client, then the protocol loop; its exit status.
fn run() -> i32 {
    let secrets: Vec<String> = std::env::vars_os()
        .filter_map(|(name, value)| {
            let name = name.to_str()?;
            is_secret_variable(name).then(|| value.to_string_lossy().into_owned())
        })
        .collect();
    let stderr = MaskingWriter::new(io::stderr(), secrets.clone());
    let masker = stderr.masker().clone();
    install_logging(stderr, masker.clone());
    let refuse = |why: &str| {
        tracing::error!(target: "livedriver", "{}", masker.mask(why));
        EXIT_REFUSED
    };

    let lookup = |name: &str| env_value(name);
    if let Some(why) = start_refusal(&lookup) {
        return refuse(&why);
    }
    let nonce = env_value("TRADESMART_LIVE_DRIVER_RUN").unwrap_or_default();
    masker.add(&nonce);
    if !TAPPED {
        return refuse(
            "refusing to start: this driver was built without its response tap (--cfg tradesmart_livedriver); build \
             it with sh scripts/build-livedriver.sh",
        );
    }

    let standard = match standard_token_file() {
        Ok(standard) => standard,
        Err(why) => return refuse(&format!("refusing to start: {why}")),
    };
    let paths = token_paths(standard);
    let plan = match plan_environment(&lookup, &paths) {
        Ok(plan) => plan,
        Err(why) => return refuse(&format!("refusing to start: {why}")),
    };

    let client = match build_client(&plan, &paths.standard) {
        Ok(client) => client,
        Err(why) => return refuse(&format!("refusing to start: {why}")),
    };
    masker.add(client.client_id());
    let token = client.access_token();
    if let Some(token) = &token {
        masker.add(token.value().expose());
    }
    let env_token = env_value("TRADESMART_ACCESS_TOKEN").unwrap_or_default();
    if token.is_none() && (plan.name != PRODUCTION || env_token.trim().is_empty()) {
        client.close();
        return refuse(&format!(
            "refusing to start: no usable login for {}; log in first: the driver never logs in",
            plan.name
        ));
    }
    if let Err(error) = tap(&client) {
        client.close();
        return refuse(&format!("refusing to start: {error}"));
    }
    let hello = Hello::new(&plan.name, client.client_id(), &nonce);
    // The stdout masker gets the same secret values as stderr's: a text token from the environment is not an
    // `AccessToken` the client holds, and the keys never are.
    let code = serve_stdio(&client, hello, &secrets);
    client.close();
    code
}

/// Puts the driver's response tap on `client` (this build has it: checked by [`TAPPED`] first).
#[cfg(tradesmart_livedriver)]
fn tap(client: &TradeSmart) -> Result<(), tradesmart::Error> {
    tradesmart::livedriver_tap::tap_responses(client, livedriver::protocol::tap(client))
}

/// A build without the tap never gets here ([`TAPPED`] is false); refused all the same.
#[cfg(not(tradesmart_livedriver))]
fn tap(_client: &TradeSmart) -> Result<(), String> {
    Err(UNTAPPED.to_owned())
}

/// Every log line, the SDK's and the driver's, goes to the masked stderr, plain text; a panic too (masked).
fn install_logging(stderr: MaskingWriter<io::Stderr>, masker: Masker) {
    let subscriber = tracing_subscriber::fmt()
        .with_writer(stderr)
        .with_ansi(false)
        .with_max_level(tracing::Level::INFO)
        .finish();
    // The driver's own process: no other subscriber can exist yet.
    let _ = tracing::subscriber::set_global_default(subscriber);
    std::panic::set_hook(Box::new(move |info| {
        tracing::error!(target: "livedriver", "driver: a panic: {}", masker.mask(&info.to_string()));
    }));
}

/// The production login's token file by the SDK's own rule (`TRADESMART_TOKEN_FILE` ignored).
#[cfg(tradesmart_livedriver)]
fn standard_token_file() -> Result<PathBuf, String> {
    tradesmart::livedriver_tap::standard_token_file().map_err(|e| e.to_string())
}

/// The absolute path the SDK gives a `TRADESMART_TOKEN_FILE` value.
#[cfg(tradesmart_livedriver)]
fn token_file_of(value: &str) -> Result<PathBuf, String> {
    tradesmart::livedriver_tap::token_file_of(value).map_err(|e| e.to_string())
}

/// Whether the token file `a` holds the production login's token (`b`), read with the SDK's own reader.
#[cfg(tradesmart_livedriver)]
fn same_login(a: &Path, b: &Path) -> Result<bool, String> {
    tradesmart::livedriver_tap::same_saved_token(a, b).map_err(|e| e.to_string())
}

/// The blocking client for `plan`: production by the SDK's own resolution, any other environment from its own token
/// file (`<env>-token.json`, or the `TRADESMART_TOKEN_FILE` the plan accepted), never from the production login
/// (`standard`); `Err` is why the driver must not start.
#[cfg(tradesmart_livedriver)]
fn build_client(plan: &Plan, standard: &Path) -> Result<TradeSmart, String> {
    let options = FromEnvOptions::default().config(plan.config.clone());
    let no_client = |error: tradesmart::Error| {
        format!("no usable client ({error}); log in first: the driver never logs in")
    };
    let Some(file) = &plan.token_file else {
        return TradeSmart::from_env_with(options).map_err(no_client);
    };
    let client =
        tradesmart::livedriver_tap::from_env_with_token_file(options, file).map_err(no_client)?;
    // The plan compared the file with the production login; the client read it again since. The login actually
    // loaded is compared too (constant time), so a file swapped in between is refused.
    let Some(token) = client.access_token() else {
        return Ok(client);
    };
    match tradesmart::livedriver_tap::is_saved_token(token.value(), standard) {
        Ok(false) => Ok(client),
        Ok(true) => {
            client.close();
            Err(format!(
                "the login loaded for {} is the production login's token (its token file changed after it was \
                 checked); log in to {} so that it has a login of its own",
                plan.name, plan.name
            ))
        }
        Err(error) => {
            client.close();
            Err(format!(
                "cannot compare the login loaded for {} with the production login ({error}); fix or remove the file \
                 named",
                plan.name
            ))
        }
    }
}

/// The token paths the driver plans with: the production login's file, and the SDK's own path rule and token
/// comparison.
fn token_paths(standard: PathBuf) -> TokenPaths<'static> {
    TokenPaths {
        standard,
        resolve: &token_file_of,
        same_login: &same_login,
    }
}

/// A build without the tap never gets here ([`TAPPED`] is false); refused all the same.
#[cfg(not(tradesmart_livedriver))]
fn standard_token_file() -> Result<PathBuf, String> {
    Err(UNTAPPED.to_owned())
}

/// A build without the tap never gets here ([`TAPPED`] is false); refused all the same.
#[cfg(not(tradesmart_livedriver))]
fn token_file_of(_value: &str) -> Result<PathBuf, String> {
    Err(UNTAPPED.to_owned())
}

/// A build without the tap never gets here ([`TAPPED`] is false); refused all the same.
#[cfg(not(tradesmart_livedriver))]
fn build_client(_plan: &Plan, _standard: &Path) -> Result<TradeSmart, String> {
    Err(UNTAPPED.to_owned())
}

/// A build without the tap never gets here ([`TAPPED`] is false); refused all the same.
#[cfg(not(tradesmart_livedriver))]
fn same_login(_a: &Path, _b: &Path) -> Result<bool, String> {
    Err(UNTAPPED.to_owned())
}

/// Why a build without the tap refuses.
#[cfg(not(tradesmart_livedriver))]
const UNTAPPED: &str = "this driver was built without its response tap";

#[cfg(test)]
#[allow(
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::panic,
    clippy::indexing_slicing
)]
mod tests {
    use std::collections::HashMap;

    use super::*;

    fn refusal(pairs: &[(&str, &str)]) -> Option<String> {
        let map: HashMap<String, String> = pairs
            .iter()
            .map(|(k, v)| ((*k).to_owned(), (*v).to_owned()))
            .collect();
        start_refusal(&|name: &str| map.get(name).cloned())
    }

    const ALL: [(&str, &str); 3] = [
        ("TRADESMART_LIVE_DRIVER_RUN", "nonce-1"),
        ("TRADESMART_LIVE_TESTS", "1"),
        ("TRADESMART_LIVE_ORDER_TESTS", "1"),
    ];

    #[test]
    fn it_starts_only_with_the_nonce_and_both_opt_ins() {
        assert_eq!(refusal(&ALL), None);
        assert!(refusal(&[]).unwrap().contains("TRADESMART_LIVE_DRIVER_RUN"));
        for (name, _) in ALL {
            let pairs: Vec<_> = ALL.iter().filter(|(n, _)| *n != name).copied().collect();
            let why = refusal(&pairs).unwrap();
            assert!(why.starts_with("refusing to start: "), "{why}");
            assert!(why.contains(name), "{why}");
        }
        for (name, bad) in [
            ("TRADESMART_LIVE_DRIVER_RUN", "  "),
            ("TRADESMART_LIVE_TESTS", "true"),
            ("TRADESMART_LIVE_TESTS", " 1"),
            ("TRADESMART_LIVE_ORDER_TESTS", "0"),
        ] {
            let pairs: Vec<_> = ALL
                .iter()
                .map(|(k, v)| if *k == name { (*k, bad) } else { (*k, *v) })
                .collect();
            assert!(refusal(&pairs).is_some(), "{name}={bad:?}");
        }
    }

    #[test]
    fn a_bad_order_rate_is_a_refusal_and_a_good_one_is_not() {
        let mut pairs = ALL.to_vec();
        pairs.push((ORDER_RATE_VARIABLE, "601"));
        assert!(refusal(&pairs).unwrap().contains(ORDER_RATE_VARIABLE));
        pairs.pop();
        pairs.push((ORDER_RATE_VARIABLE, "120"));
        assert_eq!(refusal(&pairs), None);
    }

    #[test]
    fn every_refusal_is_one_line() {
        let why = refusal(&[]).unwrap();
        assert!(!why.contains('\n'));
    }

    /// Writes a login holding `token` to `path` as another SDK would (mode 0600 on Unix); synthetic values only.
    #[cfg(tradesmart_livedriver)]
    fn write_login(path: &Path, token: &str) {
        let now = chrono::DateTime::<chrono::Utc>::from(std::time::SystemTime::now());
        let ist = chrono::FixedOffset::east_opt(19_800).unwrap();
        let issued = now.with_timezone(&ist).format("%Y-%m-%dT%H:%M:%S%:z");
        let expires = (now + chrono::TimeDelta::hours(12))
            .with_timezone(&ist)
            .format("%Y-%m-%dT%H:%M:%S%:z");
        let text = format!(
            r#"{{"client_id": "SYNTH01", "access_token": "{token}", "issued_at": "{issued}", "expires_at": "{expires}"}}"#
        );
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(path, text).unwrap();
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o600)).unwrap();
        }
    }

    /// `TRADESMART_ENV=uat`, with `TRADESMART_TOKEN_FILE` set to `token_file`.
    #[cfg(tradesmart_livedriver)]
    fn uat(token_file: &Path) -> HashMap<String, String> {
        let given = token_file.to_string_lossy().into_owned();
        [
            ("TRADESMART_ENV", "uat"),
            ("TRADESMART_ENV_BASE_URL", "https://uat.invalid/rest"),
            ("TRADESMART_ENV_WS_URL", "wss://uat.invalid/ws"),
            (
                "TRADESMART_ENV_AUTHORIZE_URL",
                "https://uat.invalid/authorize",
            ),
            ("TRADESMART_TOKEN_FILE", given.as_str()),
        ]
        .iter()
        .map(|(k, v)| ((*k).to_owned(), (*v).to_owned()))
        .collect()
    }

    /// `run()`'s token paths compare token files with the SDK's own reader: a copy of the production login is refused
    /// at planning, a login of its own passes.
    #[cfg(tradesmart_livedriver)]
    #[test]
    fn runs_token_paths_refuse_a_copy_of_the_production_login() {
        let dir = tempfile::tempdir().unwrap();
        let standard = dir.path().join("tradesmart/token.json");
        write_login(&standard, "synthetic-production-token");
        let copy = dir.path().join("other/uat.json");
        write_login(&copy, "synthetic-production-token");
        let map = uat(&copy);
        let lookup = |name: &str| map.get(name).cloned();
        let error = plan_environment(&lookup, &token_paths(standard.clone())).unwrap_err();
        assert!(
            error.contains("holds the production login's token"),
            "{error}"
        );
        assert!(!error.contains("synthetic-production-token"), "{error}");
        write_login(&copy, "synthetic-uat-token");
        let plan = plan_environment(&lookup, &token_paths(standard)).unwrap();
        assert_eq!(plan.token_file, Some(copy));
    }

    /// The token file is read again when the client is built: a file swapped for the production login after the
    /// plan accepted it is refused by the login actually loaded.
    #[cfg(tradesmart_livedriver)]
    #[test]
    fn a_login_swapped_in_after_planning_is_refused_when_the_client_is_built() {
        let dir = tempfile::tempdir().unwrap();
        let standard = dir.path().join("tradesmart/token.json");
        write_login(&standard, "synthetic-production-token");
        let own = dir.path().join("other/uat.json");
        write_login(&own, "synthetic-uat-token");
        let map = uat(&own);
        let lookup = |name: &str| map.get(name).cloned();
        let plan = plan_environment(&lookup, &token_paths(standard.clone())).unwrap();
        build_client(&plan, &standard).unwrap().close();
        write_login(&own, "synthetic-production-token");
        let Err(why) = build_client(&plan, &standard) else {
            panic!("a client was built with the production login");
        };
        assert!(why.contains("production login"), "{why}");
        assert!(!why.contains("synthetic-production-token"), "{why}");
        assert!(!why.contains('\n'), "{why}");
    }
}
