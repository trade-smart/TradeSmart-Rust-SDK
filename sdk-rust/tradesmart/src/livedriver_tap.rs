//! The live-order driver's response tap. This module exists only in a build with `--cfg tradesmart_livedriver` (the
//! live-order driver of the shared test harness sets it through `RUSTFLAGS`), so the public API, its documentation and
//! every user's build never have it; unlike a Cargo feature, no crate in a dependency tree can switch it on.
//!
//! The driver must reply the wire body of every write it makes, and a successful write returns only its id: the tap is
//! how the driver sees the bodies. It observes only: it adds no request, and changes no request and no response.
//!
//! The driver also builds its client for the environment the harness selected, whose login lives in a token file of its
//! own (`<env>-token.json`): [`from_env_with_token_file`] is `from_env_with` reading that file, and
//! [`standard_token_file`] and [`token_file_of`] locate token files by the SDK's own rule, so the driver never copies
//! it. None of them changes the process environment.

use std::any::Any;
use std::ffi::OsString;
use std::panic::{AssertUnwindSafe, catch_unwind, resume_unwind};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, PoisonError};

use bytes::Bytes;

use crate::blocking::TradeSmart;
use crate::client::{AsyncTradeSmart, FromEnvOptions};
use crate::env::{Platform, ProcessEnv, ProcessEnvironment};
use crate::environments::Environment;
use crate::error::Error;
use crate::net::failure::TransportFailure;
use crate::net::pool::SendOptions;
use crate::net::transport::{PreparedRequest, RawResponse, Transport};

/// One response the client received: the endpoint (its canonical name, such as `PlaceOrder`), the HTTP status and the
/// body bytes exactly as received (a shared, immutable handle).
#[doc(hidden)]
#[derive(Debug, Clone)]
pub struct WireEntry {
    /// The endpoint's canonical name.
    pub endpoint: String,
    /// The HTTP status.
    pub status: u16,
    /// The body as received.
    pub body: Bytes,
}

/// What the tap tells. `on_send` runs once for each request handed to the connection (never for one that was not
/// handed over), with its endpoint and whether it is state-changing; a request handed over may still come back unsent,
/// so it can over-count, never under-count. `on_response` runs with every response received, before the SDK reads
/// it, whatever its status. A panic in `on_response` reaches the call like any panic in it (the blocking client
/// answers it as a lost reply: `Error::OrderStatusUnknown` for a state-changing call); a panic in `on_send` is held
/// and raised on the call once the send returns, so it never unwinds through the connection pool.
#[doc(hidden)]
// The two callback types spelled out where they are used: the driver builds them in one place.
#[allow(clippy::type_complexity)]
pub struct WireTap {
    /// Told of each request handed over: its endpoint and whether it is state-changing.
    pub on_send: Box<dyn Fn(&str, bool) + Send + Sync>,
    /// Told of each response received.
    pub on_response: Box<dyn Fn(WireEntry) + Send + Sync>,
}

/// Puts `tap` on `client` (and every clone of it). Call it once, before the client's first call.
///
/// # Errors
///
/// `Error::Configuration` for a closed client or one already tapped. The tap sends nothing itself.
#[doc(hidden)]
pub fn tap_responses(client: &TradeSmart, tap: WireTap) -> Result<(), Error> {
    client.inner().client.install_tap(tap)
}

/// The per-user default token file (`TRADESMART_TOKEN_FILE` ignored): the production login's file, by the SDK's own
/// rule.
///
/// # Errors
///
/// `Error::Configuration` when the home or config folder is unknown (named, never shown).
#[doc(hidden)]
pub fn standard_token_file() -> Result<PathBuf, Error> {
    standard_token_file_in(Arc::new(ProcessEnv))
}

/// The absolute path the SDK gives `value` as a `TRADESMART_TOKEN_FILE` (a leading `~` is the home folder, a relative
/// path is taken from the current folder).
///
/// # Errors
///
/// `Error::Configuration` for a value that is not a usable path.
#[doc(hidden)]
pub fn token_file_of(value: &str) -> Result<PathBuf, Error> {
    token_file_of_in(Arc::new(ProcessEnv), value)
}

/// [`TradeSmart::from_env_with`] with the login read from `token_file` instead of the file the environment names; the
/// process environment is unchanged and everything else comes from it.
///
/// # Errors
///
/// As [`TradeSmart::from_env_with`]; a missing or expired login in `token_file` is never replaced by another file's.
#[doc(hidden)]
pub fn from_env_with_token_file(
    options: FromEnvOptions,
    token_file: &Path,
) -> Result<TradeSmart, Error> {
    TradeSmart::wrap(from_env_in(options, Arc::new(ProcessEnv), token_file)?)
}

/// Whether the token file `a` holds the same access token as the token file `b`, both read with the SDK's own
/// reader and compared in constant time; `false` when either file does not exist. The driver refuses an
/// environment's token file that holds the production login's token (a copy, or a hard link it cannot see by path).
///
/// # Errors
///
/// `Error::Configuration` naming a file the SDK refuses to read (never its content).
#[doc(hidden)]
pub fn same_saved_token(a: &Path, b: &Path) -> Result<bool, Error> {
    same_saved_token_in(&ProcessEnv, a, b)
}

fn same_saved_token_in(env: &dyn ProcessEnvironment, a: &Path, b: &Path) -> Result<bool, Error> {
    let now = crate::client::utc_now();
    let Some(first) =
        crate::token::store::read_token_file(a, now, env.platform(), Environment::Production)?
    else {
        return Ok(false);
    };
    is_saved_token_in(env, &first.access_token, b)
}

/// Whether `token` (the login a client loaded) is the access token saved in `file` (the production login), read with
/// the SDK's own reader and compared in constant time; `false` when `file` does not exist. The driver compares an
/// environment's token file with the production login when it plans, then reads it again when it builds the client:
/// this check of the login actually loaded refuses a file swapped in between.
///
/// # Errors
///
/// `Error::Configuration` naming a file the SDK refuses to read (never its content).
#[doc(hidden)]
pub fn is_saved_token(token: &crate::Secret, file: &Path) -> Result<bool, Error> {
    is_saved_token_in(&ProcessEnv, token, file)
}

fn is_saved_token_in(
    env: &dyn ProcessEnvironment,
    token: &crate::Secret,
    file: &Path,
) -> Result<bool, Error> {
    let now = crate::client::utc_now();
    match crate::token::store::read_token_file(file, now, env.platform(), Environment::Production)?
    {
        Some(saved) => Ok(saved.access_token == *token),
        None => Ok(false),
    }
}

fn standard_token_file_in(base: Arc<dyn ProcessEnvironment>) -> Result<PathBuf, Error> {
    let unset = TokenFileOverlay {
        base,
        token_file: None,
    };
    crate::token::resolve_token_path(&unset, Environment::Production)
}

fn token_file_of_in(base: Arc<dyn ProcessEnvironment>, value: &str) -> Result<PathBuf, Error> {
    let given = TokenFileOverlay {
        base,
        token_file: Some(OsString::from(value)),
    };
    crate::token::resolve_token_path(&given, Environment::Production)
}

fn from_env_in(
    options: FromEnvOptions,
    base: Arc<dyn ProcessEnvironment>,
    token_file: &Path,
) -> Result<AsyncTradeSmart, Error> {
    let env = TokenFileOverlay {
        base,
        token_file: Some(token_file.as_os_str().to_owned()),
    };
    AsyncTradeSmart::from_env_deps(options, Arc::new(env), None)
}

/// `base` with `TRADESMART_TOKEN_FILE` answered by `token_file` (`None`: unset), and `TRADESMART_ENVIRONMENT` unset: the
/// driver's addresses are given by hand and follow production's rules (contract §6.8), whatever the shell says.
struct TokenFileOverlay {
    base: Arc<dyn ProcessEnvironment>,
    token_file: Option<OsString>,
}

impl ProcessEnvironment for TokenFileOverlay {
    fn var_os(&self, name: &str) -> Option<OsString> {
        let token_variable = match self.base.platform() {
            Platform::Windows => name.eq_ignore_ascii_case(crate::token::TOKEN_FILE_VAR),
            Platform::Posix => name == crate::token::TOKEN_FILE_VAR,
        };
        let environment_variable = match self.base.platform() {
            Platform::Windows => name.eq_ignore_ascii_case(crate::environments::ENVIRONMENT_VAR),
            Platform::Posix => name == crate::environments::ENVIRONMENT_VAR,
        };
        if environment_variable {
            None
        } else if token_variable {
            self.token_file.clone()
        } else {
            self.base.var_os(name)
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

/// A panic payload held until the send returns.
type Held = Arc<Mutex<Option<Box<dyn Any + Send>>>>;

/// Sends `request` through `transport`, telling `tap` (when there is one) of the hand-off and of the response.
pub(crate) async fn send(
    tap: Option<&Arc<WireTap>>,
    transport: &dyn Transport,
    endpoint: &str,
    state_changing: bool,
    request: PreparedRequest,
    mut opts: SendOptions,
) -> Result<RawResponse, TransportFailure> {
    let Some(tap) = tap else {
        return transport.send(request, opts).await;
    };
    let held: Held = Arc::new(Mutex::new(None));
    let given = opts.on_handed_off.take();
    let hook_tap = Arc::clone(tap);
    let hook_held = Arc::clone(&held);
    let hook_endpoint = endpoint.to_owned();
    opts.on_handed_off = Some(Box::new(move || {
        if let Some(given) = given {
            given();
        }
        let told = catch_unwind(AssertUnwindSafe(|| {
            (hook_tap.on_send)(&hook_endpoint, state_changing);
        }));
        if let Err(payload) = told {
            *hook_held.lock().unwrap_or_else(PoisonError::into_inner) = Some(payload);
        }
    }));
    let outcome = transport.send(request, opts).await;
    let payload = held.lock().unwrap_or_else(PoisonError::into_inner).take();
    if let Some(payload) = payload {
        // The tap's own panic, moved to the caller's call.
        resume_unwind(payload);
    }
    if let Ok(response) = &outcome {
        (tap.on_response)(WireEntry {
            endpoint: endpoint.to_owned(),
            status: response.status,
            body: response.body.clone(),
        });
    }
    outcome
}

#[cfg(all(test, feature = "testing"))]
#[allow(
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::panic,
    clippy::indexing_slicing
)]
mod tests {
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::time::Duration;

    use super::*;
    use crate::payload::Payload;
    use crate::testing::{Drill, Instrument, OfflineBroker};
    use crate::{
        Exchange, OrderType, PlaceOrderParams, Price, Product, RequestOptions, TransactionType,
    };

    struct Seen {
        sends: AtomicUsize,
        writes: AtomicUsize,
        entries: Mutex<Vec<WireEntry>>,
    }

    fn recording() -> (Arc<Seen>, WireTap) {
        let seen = Arc::new(Seen {
            sends: AtomicUsize::new(0),
            writes: AtomicUsize::new(0),
            entries: Mutex::new(Vec::new()),
        });
        let (a, b) = (Arc::clone(&seen), Arc::clone(&seen));
        let tap = WireTap {
            on_send: Box::new(move |_, state_changing| {
                a.sends.fetch_add(1, Ordering::SeqCst);
                if state_changing {
                    a.writes.fetch_add(1, Ordering::SeqCst);
                }
            }),
            on_response: Box::new(move |entry| b.entries.lock().unwrap().push(entry)),
        };
        (seen, tap)
    }

    fn broker() -> (tokio::runtime::Runtime, OfflineBroker) {
        let runtime = tokio::runtime::Builder::new_multi_thread()
            .worker_threads(1)
            .enable_all()
            .build()
            .unwrap();
        let broker = runtime.block_on(OfflineBroker::start(None)).unwrap();
        broker
            .add_instrument(Instrument::new("NSE", "3045", "ITC-EQ"))
            .unwrap();
        (runtime, broker)
    }

    fn client(broker: &OfflineBroker, max_retries: u32) -> TradeSmart {
        let mut config = broker.config();
        config.max_retries = max_retries;
        config.read_timeout = Duration::from_millis(400);
        TradeSmart::new(broker.client_id(), broker.client_options().config(config)).unwrap()
    }

    fn order() -> PlaceOrderParams {
        PlaceOrderParams::new(
            Exchange::Nse,
            "ITC-EQ",
            1,
            TransactionType::Buy,
            Product::Cnc,
            OrderType::Limit,
        )
        .price(Price::text("360.05"))
    }

    #[test]
    fn each_response_is_recorded_once_with_its_status_and_exact_bytes() {
        let (runtime, broker) = broker();
        let client = client(&broker, 0);
        let (seen, tap) = recording();
        tap_responses(&client, tap).unwrap();
        let body = "{ \"stat\" :\"Ok\",  \"n\": 1.50 , \"list\":[ ]}";
        broker.set_reply("GetOrderMargin", body).unwrap();
        client
            .request("GetOrderMargin", Payload::new(), RequestOptions::read())
            .unwrap();
        let id = client.place_order(order()).unwrap();
        let entries = seen.entries.lock().unwrap().clone();
        assert_eq!(entries.len(), 2);
        assert_eq!(entries[0].endpoint, "GetOrderMargin");
        assert_eq!(entries[0].status, 200);
        assert_eq!(&entries[0].body[..], body.as_bytes());
        assert_eq!(entries[1].endpoint, "PlaceOrder");
        assert!(String::from_utf8_lossy(&entries[1].body).contains(&id));
        assert_eq!(seen.sends.load(Ordering::SeqCst), 2);
        assert_eq!(seen.writes.load(Ordering::SeqCst), 1);
        // Nothing extra reached the server.
        assert_eq!(broker.requests().len(), 2);
        client.close();
        runtime.block_on(broker.close());
    }

    #[test]
    fn a_retried_read_is_told_once_per_attempt() {
        let (runtime, broker) = broker();
        let client = client(&broker, 1);
        let (seen, tap) = recording();
        tap_responses(&client, tap).unwrap();
        broker
            .fail_next(
                "OrderBook",
                Drill::ServerError {
                    status: 503,
                    json: false,
                },
            )
            .unwrap();
        client.orders().unwrap();
        let entries = seen.entries.lock().unwrap().clone();
        let statuses: Vec<u16> = entries.iter().map(|e| e.status).collect();
        assert_eq!(statuses, [503, 200]);
        assert_eq!(seen.sends.load(Ordering::SeqCst), 2);
        assert_eq!(seen.writes.load(Ordering::SeqCst), 0);
        client.close();
        runtime.block_on(broker.close());
    }

    #[test]
    fn a_failed_send_tells_no_response() {
        let (runtime, broker) = broker();
        let client = client(&broker, 0);
        let (seen, tap) = recording();
        tap_responses(&client, tap).unwrap();
        broker
            .fail_next("PlaceOrder", Drill::TimeoutAfterSend)
            .unwrap();
        let error = client.place_order(order()).unwrap_err();
        assert!(error.is_order_status_unknown(), "{error:?}");
        assert!(seen.entries.lock().unwrap().is_empty());
        assert_eq!(seen.writes.load(Ordering::SeqCst), 1);
        client.close();
        runtime.block_on(broker.close());
    }

    #[test]
    fn a_panic_in_on_send_reaches_the_call_not_the_pool() {
        let (runtime, broker) = broker();
        let client = client(&broker, 0);
        let calls = Arc::new(AtomicUsize::new(0));
        let counted = Arc::clone(&calls);
        let tap = WireTap {
            on_send: Box::new(move |_, _| {
                if counted.fetch_add(1, Ordering::SeqCst) == 0 {
                    panic!("synthetic on_send failure");
                }
            }),
            on_response: Box::new(|_| {}),
        };
        tap_responses(&client, tap).unwrap();
        let error = client.place_order(order()).unwrap_err();
        assert!(error.is_order_status_unknown(), "{error:?}");
        // The connection pool is unharmed: the next call goes through.
        client.place_order(order()).unwrap();
        assert_eq!(calls.load(Ordering::SeqCst), 2);
        client.close();
        runtime.block_on(broker.close());
    }

    #[test]
    fn a_second_tap_and_a_closed_client_are_refused() {
        let (runtime, broker) = broker();
        let client = client(&broker, 0);
        tap_responses(&client, recording().1).unwrap();
        assert!(
            tap_responses(&client, recording().1)
                .unwrap_err()
                .is_configuration()
        );
        let other = self::client(&broker, 0);
        other.close();
        assert!(
            tap_responses(&other, recording().1)
                .unwrap_err()
                .is_configuration()
        );
        client.close();
        runtime.block_on(broker.close());
    }

    // ---- the token file of the selected environment ----

    use crate::secret::Secret;
    use crate::testsupport::{FakeEnv, test_env};
    use crate::token::StoredLogin;
    use crate::token::store::write_token_file;

    const ID: &str = "SYNTH01";

    /// Saves a login of `ID` with `token` in `path`.
    fn save(env: &FakeEnv, path: &Path, token: &str) {
        let issued = crate::client::utc_now().with_timezone(&crate::time_input::IST);
        let login = StoredLogin {
            client_id: ID.to_owned(),
            access_token: Secret::new(token),
            issued_at: issued,
            expires_at: crate::auth::next_expiry(&issued).unwrap(),
        };
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        write_token_file(path, &login, env.platform(), Environment::Production).unwrap();
    }

    fn token_of(client: &AsyncTradeSmart) -> String {
        client.access_token().unwrap().value().expose().to_owned()
    }

    #[test]
    fn the_standard_token_file_is_the_sdks_own_and_ignores_the_variable() {
        // The test environment sets TRADESMART_TOKEN_FILE; without it the SDK's rule gives the per-user default.
        let mut plain = test_env();
        let named = crate::token::resolve_token_path(&plain, Environment::Production).unwrap();
        plain.remove("TRADESMART_TOKEN_FILE");
        let expected = crate::token::resolve_token_path(&plain, Environment::Production).unwrap();
        assert_ne!(named, expected);
        assert!(
            expected.ends_with(Path::new("tradesmart").join("token.json")),
            "{}",
            expected.display()
        );
        plain.set("TRADESMART_TOKEN_FILE", &named.to_string_lossy());
        assert_eq!(standard_token_file_in(Arc::new(plain)).unwrap(), expected);
    }

    #[test]
    fn a_token_file_value_is_resolved_by_the_sdks_rule() {
        let env = test_env();
        let cwd = env.cwd();
        let home = env.home();
        let base: Arc<dyn ProcessEnvironment> = Arc::new(env);
        assert_eq!(
            token_file_of_in(Arc::clone(&base), "sub/uat-token.json").unwrap(),
            cwd.join("sub").join("uat-token.json")
        );
        assert_eq!(
            token_file_of_in(Arc::clone(&base), "~/uat-token.json").unwrap(),
            home.join("uat-token.json")
        );
        assert!(token_file_of_in(base, "a\0b").is_err());
    }

    #[test]
    fn the_client_reads_the_given_token_file_not_the_standard_one() {
        let mut env = test_env();
        let standard = crate::token::resolve_token_path(&env, Environment::Production).unwrap();
        let uat = standard.with_file_name("uat-token.json");
        save(&env, &standard, "production-token");
        save(&env, &uat, "uat-token");
        // Even a variable that names the production file is overridden for this client.
        env.set("TRADESMART_TOKEN_FILE", &standard.to_string_lossy());
        let base: Arc<dyn ProcessEnvironment> = Arc::new(env);
        let client = from_env_in(FromEnvOptions::default(), Arc::clone(&base), &uat).unwrap();
        assert_eq!(client.client_id(), ID);
        assert_eq!(token_of(&client), "uat-token");
        // The ordinary path still reads the production file.
        let ordinary =
            AsyncTradeSmart::from_env_deps(FromEnvOptions::default(), base, None).unwrap();
        assert_eq!(token_of(&ordinary), "production-token");
    }

    #[test]
    fn a_missing_token_file_fails_closed_and_never_falls_back_to_production() {
        let env = test_env();
        let standard = crate::token::resolve_token_path(&env, Environment::Production).unwrap();
        save(&env, &standard, "production-token");
        let missing = standard.with_file_name("uat-token.json");
        let error = from_env_in(FromEnvOptions::default(), Arc::new(env), &missing).unwrap_err();
        assert!(
            error.is_configuration() || error.is_authentication(),
            "{error}"
        );
        assert!(!error.to_string().contains("production-token"));
    }

    /// A file of its own that holds the production login's token (a copy, or a rewrite with other timestamps) is the
    /// same login; another token is not; a missing file compares as different, and a file the SDK refuses to read is
    /// an error that never shows a token.
    #[test]
    fn two_files_holding_the_same_token_are_the_same_login() {
        let env = test_env();
        let standard = crate::token::resolve_token_path(&env, Environment::Production).unwrap();
        let uat = standard.with_file_name("uat-token.json");
        let missing = standard.with_file_name("none-token.json");
        save(&env, &standard, "production-token");
        std::fs::copy(&standard, &uat).unwrap();
        assert!(same_saved_token_in(&env, &uat, &standard).unwrap());
        save(&env, &uat, "production-token");
        assert!(same_saved_token_in(&env, &uat, &standard).unwrap());
        save(&env, &uat, "uat-token");
        assert!(!same_saved_token_in(&env, &uat, &standard).unwrap());
        assert!(!same_saved_token_in(&env, &missing, &standard).unwrap());
        assert!(!same_saved_token_in(&env, &uat, &missing).unwrap());
        std::fs::write(&standard, b"not JSON").unwrap();
        let error = same_saved_token_in(&env, &uat, &standard).unwrap_err();
        assert!(error.is_configuration(), "{error}");
        assert!(!error.to_string().contains("token-"), "{error}");
    }

    /// The login a client loaded is checked against the production file: the same token is found, another is not, a
    /// missing file is not, and a file the SDK refuses to read is an error that never shows a token.
    #[test]
    fn a_loaded_login_is_compared_with_the_saved_production_token() {
        let env = test_env();
        let standard = crate::token::resolve_token_path(&env, Environment::Production).unwrap();
        save(&env, &standard, "production-token");
        let production = Secret::new("production-token");
        assert!(is_saved_token_in(&env, &production, &standard).unwrap());
        assert!(!is_saved_token_in(&env, &Secret::new("uat-token"), &standard).unwrap());
        let missing = standard.with_file_name("none-token.json");
        assert!(!is_saved_token_in(&env, &production, &missing).unwrap());
        std::fs::write(&standard, b"not JSON").unwrap();
        let error = is_saved_token_in(&env, &production, &standard).unwrap_err();
        assert!(error.is_configuration(), "{error}");
        assert!(!error.to_string().contains("token-"), "{error}");
    }
}
