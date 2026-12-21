//! The client core over the in-memory transport: construction, tokens, `request()`, `generate_session`, `close` and
//! the SDK's own timeout after the hand-off.

use std::sync::Arc;
use std::time::Duration;

use chrono::TimeDelta;
use futures_util::FutureExt;

use super::outcome::{CancelWatch, watched};
use super::{
    AsyncTradeSmart, ClientOptions, FromEnvOptions, RequestOptions, http_transport, net_connector,
    utc_now,
};
use crate::auth::AccessToken;
use crate::config::ClientConfig;
use crate::env::ProcessEnvironment;
use crate::environments::Environment;
use crate::error::Error;
use crate::payload::Payload;
use crate::raw::RawValue;
use crate::secret::Secret;
use crate::testsupport::memory_transport::{MemReply, MemoryTransport};
use crate::testsupport::{FakeEnv, capture_logs, logged, test_env};

const ID: &str = "SYNTH01";
const TOKEN: &str = "synthetic-token-0001";
const OK_ORDER: &str = r#"{"stat":"Ok","norenordno":"26111000000001"}"#;

fn config() -> ClientConfig {
    ClientConfig {
        base_url: "http://127.0.0.1:1/api".to_owned(),
        ..ClientConfig::default()
    }
}

fn options() -> ClientOptions {
    ClientOptions::default()
        .config(config())
        .access_token(TOKEN)
}

fn client_with(options: ClientOptions) -> (AsyncTradeSmart, Arc<MemoryTransport>) {
    let transport = MemoryTransport::new();
    let c =
        AsyncTradeSmart::with_deps(ID, options, transport.clone(), Arc::new(test_env())).unwrap();
    (c, transport)
}

fn client() -> (AsyncTradeSmart, Arc<MemoryTransport>) {
    client_with(options())
}

fn place(c: &AsyncTradeSmart) -> impl std::future::Future<Output = Result<RawValue, Error>> + '_ {
    c.request(
        "PlaceOrder",
        Payload::new().with("exch", "NSE"),
        RequestOptions::write(),
    )
}

#[test]
fn the_client_is_send_sync_clone_and_its_futures_are_send() {
    fn assert_send_sync_clone<T: Send + Sync + Clone + 'static>() {}
    fn assert_send<F: std::future::Future + Send>(_: F) {}
    assert_send_sync_clone::<AsyncTradeSmart>();
    let (c, _) = client();
    assert_send(c.request("Limits", Payload::new(), RequestOptions::read()));
    assert_send(c.generate_session("code"));
    assert_send(c.close());
}

#[test]
fn an_empty_client_id_is_a_configuration_error() {
    let err =
        AsyncTradeSmart::with_deps("", options(), MemoryTransport::new(), Arc::new(test_env()))
            .unwrap_err();
    assert!(err.is_configuration(), "{err}");
    assert!(
        AsyncTradeSmart::new("", ClientOptions::default())
            .unwrap_err()
            .is_configuration()
    );
}

#[test]
fn both_token_forms_are_a_configuration_error() {
    let token = AccessToken::new(TOKEN, utc_now()).unwrap();
    let both = ClientOptions::default().access_token(TOKEN).token(token);
    let err = AsyncTradeSmart::new(ID, both).unwrap_err();
    assert!(err.is_configuration(), "{err}");
    assert!(!err.to_string().contains(TOKEN));
}

#[test]
fn an_invalid_configuration_is_refused_and_a_trailing_slash_is_stripped() {
    let bad = ClientConfig {
        base_url: "ftp://x".to_owned(),
        ..ClientConfig::default()
    };
    assert!(
        AsyncTradeSmart::new(ID, ClientOptions::default().config(bad))
            .unwrap_err()
            .is_configuration()
    );
    let (c, transport) = client_with(options().config(ClientConfig {
        base_url: "http://127.0.0.1:1/api//".to_owned(),
        ..ClientConfig::default()
    }));
    assert_eq!(c.config().base_url, "http://127.0.0.1:1/api");
    transport.script([MemReply::ok(r#"{"stat":"Ok"}"#)]);
    tokio_test(async {
        c.request("Limits", Payload::new(), RequestOptions::read())
            .await
            .unwrap();
    });
    assert_eq!(transport.requests()[0].url, "http://127.0.0.1:1/api/Limits");
}

#[test]
fn an_unsendable_token_is_refused_at_once_and_never_shown() {
    let err =
        AsyncTradeSmart::new(ID, ClientOptions::default().access_token("bad token")).unwrap_err();
    assert!(err.is_configuration(), "{err}");
    assert!(!err.to_string().contains("bad token"));
}

/// Runs `f` on a paused current-thread runtime.
fn tokio_test<F: std::future::Future>(f: F) -> F::Output {
    tokio::runtime::Builder::new_current_thread()
        .enable_time()
        .start_paused(true)
        .build()
        .unwrap()
        .block_on(f)
}

#[test]
fn set_access_token_refuses_a_bad_token_and_keeps_the_old_one() {
    let (c, transport) = client();
    let err = c.set_access_token("bad token").unwrap_err();
    assert!(err.is_configuration(), "{err}");
    transport.script([MemReply::ok(r#"{"stat":"Ok"}"#)]);
    tokio_test(async {
        c.request("Limits", Payload::new(), RequestOptions::read())
            .await
            .unwrap()
    });
    assert_eq!(
        transport.requests()[0].authorization().unwrap(),
        format!("Bearer {TOKEN}")
    );

    // A good one replaces it (stripped); a blank one means no token.
    c.set_access_token("  other-token\r\n").unwrap();
    transport.script([MemReply::ok(r#"{"stat":"Ok"}"#)]);
    tokio_test(async {
        c.request("Limits", Payload::new(), RequestOptions::read())
            .await
            .unwrap()
    });
    assert_eq!(
        transport.requests()[1].authorization().unwrap(),
        "Bearer other-token"
    );
    assert!(c.access_token().is_none());
    c.set_access_token("   ").unwrap();
    let err = tokio_test(c.request("Limits", Payload::new(), RequestOptions::read())).unwrap_err();
    assert!(err.is_authentication(), "{err}");
    assert_eq!(transport.count(), 2);
}

#[test]
fn set_token_is_returned_by_access_token() {
    let (c, _) = client();
    let token = AccessToken::new("token-two", utc_now()).unwrap();
    c.set_token(token.clone());
    assert_eq!(c.access_token(), Some(token));
}

#[test]
fn an_expired_token_is_an_authentication_error_and_nothing_is_sent() {
    let expired = AccessToken::new(TOKEN, utc_now() - TimeDelta::hours(72)).unwrap();
    let (c, transport) = client_with(
        ClientOptions::default()
            .config(config())
            .token(expired.clone()),
    );
    let err = tokio_test(c.request("Limits", Payload::new(), RequestOptions::read())).unwrap_err();
    assert!(err.is_authentication(), "{err}");
    assert!(err.to_string().contains("expired"), "{err}");
    assert_eq!(transport.count(), 0);

    // With check_token_expiry off the token is sent.
    let off = ClientConfig {
        check_token_expiry: false,
        ..config()
    };
    let (c, transport) = client_with(ClientOptions::default().config(off).token(expired));
    transport.script([MemReply::ok(r#"{"stat":"Ok"}"#)]);
    tokio_test(c.request("Limits", Payload::new(), RequestOptions::read())).unwrap();
    assert_eq!(transport.count(), 1);
}

#[test]
fn no_token_is_an_authentication_error_and_nothing_is_sent() {
    let (c, transport) = client_with(ClientOptions::default().config(config()));
    let err = tokio_test(c.request("Limits", Payload::new(), RequestOptions::read())).unwrap_err();
    assert!(err.is_authentication(), "{err}");
    assert_eq!(transport.count(), 0);
}

#[test]
fn after_close_every_call_is_refused_sends_nothing_and_an_order_logs_not_sent() {
    let (logs, _guard) = capture_logs();
    let (c, transport) = client();
    tokio_test(async {
        c.close().await;
        c.close().await; // idempotent
        assert!(transport.is_closed());
        let err = place(&c).await.unwrap_err();
        assert!(err.is_configuration(), "{err}");
        assert_eq!(err.to_string(), "client is closed; create a new client");
        let clone = c.clone();
        let err = clone
            .request("Limits", Payload::new(), RequestOptions::read())
            .await
            .unwrap_err();
        assert_eq!(err.to_string(), "client is closed; create a new client");
    });
    assert_eq!(transport.count(), 0);
    let info = logged(&logs.text(), "INFO", "tradesmart.orders");
    assert_eq!(info.len(), 1, "{info:?}");
    assert!(
        info[0].starts_with("PlaceOrder not_sent order_id=- in "),
        "{info:?}"
    );
}

#[test]
fn request_canonicalises_the_name_sends_once_and_never_retries_a_write() {
    let (c, transport) = client();
    transport.set_fallback(MemReply::status(503, r#"{"stat":"Not_Ok","emsg":"busy"}"#));
    // `read()` on purpose: the known name alone makes it a write.
    let err = tokio_test(c.request(
        "placeorder",
        Payload::new().with("exch", "NSE"),
        RequestOptions::read(),
    ))
    .unwrap_err();
    assert!(err.is_api(), "{err}");
    let requests = transport.requests();
    assert_eq!(requests.len(), 1);
    assert_eq!(requests[0].url, "http://127.0.0.1:1/api/PlaceOrder");
    assert_eq!(
        requests[0].authorization().unwrap(),
        format!("Bearer {TOKEN}")
    );
    // uid is added last when absent.
    assert_eq!(
        requests[0].body,
        format!(r#"jData={{"exch":"NSE","uid":"{ID}"}}"#)
    );
}

#[test]
fn request_options_are_built_as_a_read_or_a_write() {
    let read = RequestOptions::read();
    assert!(!read.state_changing);
    assert!(!read.expect_list);
    let write = RequestOptions::write();
    assert!(write.state_changing);
    assert!(!write.expect_list);
    assert_eq!(RequestOptions::new(true), write);
    assert_eq!(RequestOptions::new(false), read);
    assert!(RequestOptions::write().expect_list(true).expect_list);
}

/// A write the SDK has no name for (an undocumented or future endpoint) is protected only by the caller's choice:
/// `RequestOptions::write()` sends it once, whatever the answer; `RequestOptions::read()` lets it be retried.
#[test]
fn an_unknown_endpoint_built_as_a_write_is_sent_once() {
    let (c, transport) = client();
    transport.set_fallback(MemReply::status(503, r#"{"stat":"Not_Ok","emsg":"busy"}"#));
    let err =
        tokio_test(c.request("FutureWrite", Payload::new(), RequestOptions::write())).unwrap_err();
    assert!(!err.is_server(), "{err}");
    assert_eq!(transport.count(), 1, "a write is never retried");
    let err =
        tokio_test(c.request("FutureWrite", Payload::new(), RequestOptions::read())).unwrap_err();
    assert!(err.is_server(), "{err}");
    assert_eq!(transport.count(), 4, "a read is retried twice");
}

#[test]
fn a_read_is_retried_on_503_and_a_given_uid_is_kept() {
    let (c, transport) = client();
    transport.set_fallback(MemReply::status(503, r#"{"stat":"Not_Ok","emsg":"busy"}"#));
    let err = tokio_test(c.request(
        "Limits",
        Payload::new().with("uid", "OTHER"),
        RequestOptions::read(),
    ))
    .unwrap_err();
    assert!(err.is_server(), "{err}");
    let requests = transport.requests();
    assert_eq!(requests.len(), 3);
    assert_eq!(requests[0].body, r#"jData={"uid":"OTHER"}"#);
}

#[test]
fn a_server_429_retry_after_sets_the_read_retry_delay() {
    let (c, transport) = client();
    transport.script([
        MemReply::Response {
            status: 429,
            body: bytes::Bytes::from_static(br#"{"stat":"Not_Ok","emsg":"slow down"}"#),
            retry_after: Some("3".to_owned()),
        },
        MemReply::ok(r#"{"stat":"Ok"}"#),
    ]);
    tokio_test(async {
        let start = tokio::time::Instant::now();
        c.request("Limits", Payload::new(), RequestOptions::read())
            .await
            .unwrap();
        assert_eq!(start.elapsed(), Duration::from_secs(3));
    });
    assert_eq!(transport.count(), 2);
}

#[test]
fn a_misspelt_gtt_write_answered_ok_is_never_a_success() {
    let (c, transport) = client();
    transport.script([MemReply::ok(r#"{"stat":"Ok","al_id":"1"}"#)]);
    // `read()` on purpose: the known name alone makes it a write.
    let err = tokio_test(c.request(" placegttorder ", Payload::new(), RequestOptions::read()))
        .unwrap_err();
    assert!(err.is_order_status_unknown(), "{err}");
    assert_eq!(
        transport.requests()[0].url,
        "http://127.0.0.1:1/api/PlaceGTTOrder"
    );
}

#[test]
fn an_endpoint_name_that_is_not_letters_is_a_configuration_error() {
    let (c, transport) = client();
    let err =
        tokio_test(c.request("Limits/../x", Payload::new(), RequestOptions::read())).unwrap_err();
    assert!(err.is_configuration(), "{err}");
    assert_eq!(transport.count(), 0);
}

#[test]
fn a_state_changing_list_request_answered_with_an_ok_object_is_unknown() {
    let (c, transport) = client();
    transport.script([MemReply::ok(r#"{"stat":"Ok"}"#)]);
    let options = RequestOptions::write().expect_list(true);
    let err = tokio_test(c.request("OrderBook", Payload::new(), options)).unwrap_err();
    assert!(err.is_order_status_unknown(), "{err}");
    // A read keeps ResponseParseError for the same wrong shape; Not_Ok "no data" is never an empty list.
    transport.script([MemReply::ok(r#"{"stat":"Ok"}"#)]);
    let err = tokio_test(c.request(
        "OrderBook",
        Payload::new(),
        RequestOptions::read().expect_list(true),
    ))
    .unwrap_err();
    assert!(err.is_response_parse(), "{err}");
    transport.script([MemReply::ok(r#"{"stat":"Not_Ok","emsg":"no data"}"#)]);
    let err = tokio_test(c.request(
        "OrderBook",
        Payload::new(),
        RequestOptions::read().expect_list(true),
    ))
    .unwrap_err();
    assert!(err.is_api(), "{err}");
}

#[test]
fn the_empty_signal_reaches_a_read_decoder_but_never_a_write() {
    use super::engine::{CallSpec, Reply};
    use crate::core::classify::Expect;
    let (c, transport) = client();
    let no_data = r#"{"stat":"Not_Ok","emsg":"no data"}"#;
    let spec = || {
        CallSpec::new("OrderBook", Payload::new(), |r: Reply<'_>| {
            Ok(r.value.is_none())
        })
        .expect(Expect::List)
        .allow_empty(true)
    };
    transport.script([MemReply::ok(no_data)]);
    assert!(
        tokio_test(c.call(spec())).unwrap(),
        "a read gets the empty signal"
    );
    // A state-changing call never does: the same reply is an error.
    transport.script([MemReply::ok(no_data)]);
    let err = tokio_test(c.call(spec().state_changing(true))).unwrap_err();
    assert!(err.is_api(), "{err}");
    // Nor does a GTT write, whatever the spec says: its own words make it state-changing.
    transport.script([MemReply::ok(no_data)]);
    let gtt = CallSpec::new("placegttorder", Payload::new(), |r: Reply<'_>| {
        Ok(r.value.is_none())
    })
    .allow_empty(true);
    let err = tokio_test(c.call(gtt)).unwrap_err();
    assert!(err.is_api(), "{err}");
    assert_eq!(transport.count(), 3);
}

#[test]
fn request_returns_the_parsed_body() {
    let (c, transport) = client();
    transport.script([MemReply::ok(r#"[{"a":"1.10"},2]"#)]);
    let value = tokio_test(c.request(
        "OrderBook",
        Payload::new(),
        RequestOptions::read().expect_list(true),
    ))
    .unwrap();
    let RawValue::Array(items) = value else {
        panic!("{value:?}")
    };
    assert_eq!(items.len(), 2);
}

#[test]
fn the_sdks_own_timeout_after_the_hand_off_is_unknown_with_the_timeout_as_source() {
    let (logs, _guard) = capture_logs();
    let (c, transport) = client();
    transport.script([MemReply::SdkReadTimeout]);
    let err = tokio_test(place(&c)).unwrap_err();
    assert!(err.is_order_status_unknown(), "{err}");
    assert!(std::error::Error::source(&err).is_some());
    assert_eq!(transport.count(), 1);
    let text = logs.text();
    let info = logged(&text, "INFO", "tradesmart.orders");
    assert!(
        info[0].starts_with("PlaceOrder unknown order_id=- in "),
        "{info:?}"
    );
    assert_eq!(
        logged(&text, "WARN", "tradesmart.orders"),
        ["PlaceOrder: order status unknown; check orders() before acting"]
    );
    // A read's timeout chains nothing.
    transport.set_fallback(MemReply::SdkReadTimeout);
    let err = tokio_test(c.request("Limits", Payload::new(), RequestOptions::read())).unwrap_err();
    assert!(err.is_request_timeout(), "{err}");
    assert!(std::error::Error::source(&err).is_none());
}

#[test]
fn an_accepted_order_logs_its_id() {
    let (logs, _guard) = capture_logs();
    let (c, transport) = client();
    transport.script([MemReply::ok(OK_ORDER)]);
    tokio_test(place(&c)).unwrap();
    let info = logged(&logs.text(), "INFO", "tradesmart.orders");
    assert!(
        info[0].starts_with("PlaceOrder accepted order_id=26111000000001 in "),
        "{info:?}"
    );
}

#[test]
fn a_call_outside_a_tokio_runtime_is_a_configuration_error() {
    let (c, transport) = client();
    let err = place(&c).now_or_never().unwrap().unwrap_err();
    assert!(err.is_configuration(), "{err}");
    assert!(err.to_string().contains("tokio runtime"), "{err}");
    assert_eq!(transport.count(), 0);
}

/// A loopback HTTP/1.1 server on a plain thread: answers every request on a kept-alive connection with `body`, and
/// counts the requests it read.
fn keep_alive_server(body: &'static str) -> (String, Arc<std::sync::atomic::AtomicUsize>) {
    use std::io::{Read, Write};
    use std::sync::atomic::{AtomicUsize, Ordering};
    let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let url =
        crate::testsupport::loopback_url(&format!("http://{}/api", listener.local_addr().unwrap()));
    let count = Arc::new(AtomicUsize::new(0));
    let seen = count.clone();
    std::thread::spawn(move || {
        for stream in listener.incoming() {
            let Ok(mut stream) = stream else { return };
            let seen = seen.clone();
            std::thread::spawn(move || {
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
                    buf.drain(..end + 4 + length);
                    seen.fetch_add(1, Ordering::SeqCst);
                    let reply = format!(
                        "HTTP/1.1 200 OK\r\nContent-Length: {}\r\n\r\n{body}",
                        body.len()
                    );
                    if stream.write_all(reply.as_bytes()).is_err() {
                        return;
                    }
                }
            });
        }
    });
    (url, count)
}

/// A pooled connection opened on a runtime with timers, then a call from a runtime without them: the call is the
/// configuration error "nothing was sent", before anything counts as sent, and the server reads nothing more.
#[test]
fn a_call_on_a_runtime_without_timers_sends_nothing() {
    use std::sync::atomic::Ordering;
    let (logs, _guard) = capture_logs();
    let (url, count) = keep_alive_server(OK_ORDER);
    let config = ClientConfig {
        base_url: url,
        ..ClientConfig::default()
    };
    let connector = net_connector(&test_env()).unwrap();
    let transport = http_transport(&config, &connector);
    let c = AsyncTradeSmart::with_deps(
        ID,
        ClientOptions::default().config(config).access_token(TOKEN),
        transport,
        Arc::new(test_env()),
    )
    .unwrap();
    let timers = tokio::runtime::Builder::new_multi_thread()
        .worker_threads(1)
        .enable_all()
        .build()
        .unwrap();
    timers.block_on(place(&c)).unwrap();
    assert_eq!(count.load(Ordering::SeqCst), 1);
    let no_timers = tokio::runtime::Builder::new_current_thread()
        .enable_io()
        .build()
        .unwrap();
    let err = no_timers.block_on(place(&c)).unwrap_err();
    assert!(err.is_configuration(), "{err:?}");
    assert!(err.to_string().contains("nothing was sent"), "{err}");
    std::thread::sleep(Duration::from_millis(200));
    assert_eq!(count.load(Ordering::SeqCst), 1);
    let info = logged(&logs.text(), "INFO", "tradesmart.orders");
    assert!(
        info.last().unwrap().starts_with("PlaceOrder not_sent "),
        "{info:?}"
    );
    drop(no_timers);
    drop(timers);
}

#[test]
fn generate_session_sends_no_authorization_and_stores_the_token() {
    let (c, transport) = client_with(
        ClientOptions::default()
            .config(config())
            .app_key("app-key")
            .secret_key(Secret::new("secret-key")),
    );
    transport.script([MemReply::ok(
        r#"{"stat":"Ok","access_token":"fresh-token"}"#,
    )]);
    let token = tokio_test(c.generate_session("auth-code")).unwrap();
    assert_eq!(token.value().expose(), "fresh-token");
    assert_eq!(c.access_token().unwrap().value().expose(), "fresh-token");
    let requests = transport.requests();
    assert_eq!(requests[0].url, "http://127.0.0.1:1/api/GenAcsTok");
    assert!(requests[0].authorization().is_none());
    let checksum = crate::auth::compute_checksum("app-key", "secret-key", "auth-code").unwrap();
    assert_eq!(
        requests[0].body,
        format!(r#"jData={{"code":"auth-code","checksum":"{checksum}"}}"#)
    );
    // Later calls carry the new token.
    transport.script([MemReply::ok(r#"{"stat":"Ok"}"#)]);
    tokio_test(c.request("Limits", Payload::new(), RequestOptions::read())).unwrap();
    assert_eq!(
        transport.requests()[1].authorization().unwrap(),
        "Bearer fresh-token"
    );
}

#[test]
fn generate_session_decodes_the_fields_of_the_reply() {
    let (c, transport) = client_with(
        ClientOptions::default()
            .config(config())
            .app_key("app-key")
            .secret_key(Secret::new("secret-key")),
    );
    let fixture = std::fs::read_to_string(crate::testsupport::spec_path(
        "test-fixtures/gen_acs_tok_success.json",
    ))
    .unwrap();
    transport.script([MemReply::ok(&fixture)]);
    let token = tokio_test(c.generate_session("auth-code")).unwrap();
    assert_eq!(token.value().expose(), "test-access-token");
    assert_eq!(token.susertoken().unwrap().expose(), "test-access-token");
    assert_eq!(
        token.refresh_token().unwrap().expose(),
        "test-refresh-token"
    );
    assert_eq!(token.expires_in(), Some("1789723906"));
    assert_eq!(token.user_id(), Some("TEST123"));
    assert_eq!(token.account_id(), Some("TEST123"));
    assert_eq!(token.uname(), Some("Test User"));
    assert_eq!(c.access_token(), Some(token));

    // A field of the wrong type is an unreadable success: the code is single-use, no secret in the error.
    let (c, transport) = client_with(
        ClientOptions::default()
            .config(config())
            .app_key("app-key")
            .secret_key(Secret::new("secret-key")),
    );
    transport.script([MemReply::ok(
        r#"{"stat":"Ok","access_token":"fresh-token","susertoken":"secret-suser-xyz","refresh_token":7}"#,
    )]);
    let err = tokio_test(c.generate_session("auth-code")).unwrap_err();
    assert!(err.is_authentication(), "{err}");
    assert_eq!(
        err.to_string(),
        "GenAcsTok response could not be parsed; the authorisation code is single-use; restart the login"
    );
    let out = format!("{err} {err:?}");
    assert!(
        !out.contains("fresh-token") && !out.contains("secret-suser-xyz"),
        "{out}"
    );
    assert!(c.access_token().is_none());
}

/// A client whose orders are limited to one a second, over the memory transport answering every order `Ok`.
fn one_order_a_second(options: ClientOptions) -> (AsyncTradeSmart, Arc<MemoryTransport>) {
    let (c, transport) = client_with(options.config(ClientConfig {
        order_rate_limit_per_second: 1,
        ..config()
    }));
    transport.set_fallback(MemReply::ok(OK_ORDER));
    (c, transport)
}

/// A watched call (the blocking client's state-changing calls) cancelled in the rate-limit wait: the watch says
/// nothing was handed off and the call logs `not_sent` (the blocking caller then gets the closed client's error).
#[test]
fn a_watched_order_cancelled_in_the_rate_limit_wait_logs_not_sent() {
    let (logs, _guard) = capture_logs();
    let (c, transport) = one_order_a_second(ClientOptions::default().access_token(TOKEN));
    let watch = Arc::new(CancelWatch::default());
    tokio_test(async {
        place(&c).await.unwrap();
        let cut = tokio::time::timeout(
            Duration::from_millis(100),
            watched(watch.clone(), place(&c)),
        )
        .await;
        assert!(cut.is_err(), "the second order did not wait");
    });
    assert!(!watch.handed_off());
    assert_eq!(transport.count(), 1);
    let info = logged(&logs.text(), "INFO", "tradesmart.orders");
    assert_eq!(info.len(), 2, "{info:?}");
    assert!(
        info[1].starts_with("PlaceOrder not_sent order_id=- in "),
        "{info:?}"
    );
    assert!(logged(&logs.text(), "WARN", "tradesmart.orders").is_empty());
}

/// A watched call cancelled after the hand-off: the watch says so, and the line is `unknown` with the WARNING.
#[test]
fn a_watched_order_cancelled_after_the_hand_off_logs_unknown() {
    let (logs, _guard) = capture_logs();
    let (c, transport) = client();
    transport.set_fallback(MemReply::Hold);
    let watch = Arc::new(CancelWatch::default());
    tokio_test(async {
        let cut = tokio::time::timeout(
            Duration::from_millis(100),
            watched(watch.clone(), place(&c)),
        )
        .await;
        assert!(cut.is_err());
    });
    assert!(watch.handed_off());
    let info = logged(&logs.text(), "INFO", "tradesmart.orders");
    assert_eq!(info.len(), 1, "{info:?}");
    assert!(info[0].starts_with("PlaceOrder unknown "), "{info:?}");
    assert_eq!(logged(&logs.text(), "WARN", "tradesmart.orders").len(), 1);
}

/// An unwatched call (the async client) dropped in the rate-limit wait logs nothing (a drop before the
/// hand-off is silent).
#[test]
fn an_unwatched_order_dropped_in_the_rate_limit_wait_logs_nothing() {
    let (logs, _guard) = capture_logs();
    let (c, _transport) = one_order_a_second(ClientOptions::default().access_token(TOKEN));
    tokio_test(async {
        place(&c).await.unwrap();
        let cut = tokio::time::timeout(Duration::from_millis(100), place(&c)).await;
        assert!(cut.is_err());
    });
    let info = logged(&logs.text(), "INFO", "tradesmart.orders");
    assert_eq!(info.len(), 1, "{info:?}");
}

#[test]
fn a_token_that_expires_during_the_rate_limit_wait_sends_nothing_and_logs_not_sent() {
    let (logs, _guard) = capture_logs();
    // Valid now, expired in one second of wall-clock time (the token check reads the system clock).
    let now = utc_now();
    let token = AccessToken::until(
        Secret::new(TOKEN),
        now,
        (now + TimeDelta::seconds(1)).fixed_offset(),
    );
    let (c, transport) = one_order_a_second(ClientOptions::default().token(token));
    let err = tokio_test(async {
        place(&c).await.unwrap();
        // The second order passes the token check, then waits about a second (paused time) for the window.
        let waiting = tokio::spawn({
            let c = c.clone();
            async move { place(&c).await }
        });
        for _ in 0..10 {
            tokio::task::yield_now().await;
        }
        // The token expires during the wait.
        std::thread::sleep(Duration::from_millis(1200));
        waiting.await.unwrap().unwrap_err()
    });
    assert!(err.is_authentication(), "{err:?}");
    assert!(err.to_string().contains("expired"), "{err}");
    assert_eq!(transport.count(), 1);
    let info = logged(&logs.text(), "INFO", "tradesmart.orders");
    assert_eq!(info.len(), 2, "{info:?}");
    assert!(
        info[1].starts_with("PlaceOrder not_sent order_id=- in "),
        "{info:?}"
    );
    assert!(logged(&logs.text(), "WARN", "tradesmart.orders").is_empty());
}

#[test]
fn a_close_during_the_rate_limit_wait_sends_nothing_and_logs_not_sent() {
    let (logs, _guard) = capture_logs();
    let (c, transport) = one_order_a_second(ClientOptions::default().access_token(TOKEN));
    let err = tokio_test(async {
        place(&c).await.unwrap();
        let waiting = tokio::spawn({
            let c = c.clone();
            async move { place(&c).await }
        });
        for _ in 0..10 {
            tokio::task::yield_now().await;
        }
        c.close().await;
        waiting.await.unwrap().unwrap_err()
    });
    assert!(err.is_configuration(), "{err:?}");
    assert_eq!(err.to_string(), "client is closed; create a new client");
    assert_eq!(transport.count(), 1);
    let info = logged(&logs.text(), "INFO", "tradesmart.orders");
    assert_eq!(info.len(), 2, "{info:?}");
    assert!(
        info[1].starts_with("PlaceOrder not_sent order_id=- in "),
        "{info:?}"
    );
}

#[test]
fn generate_session_errors_follow_the_contract() {
    let keys = || {
        ClientOptions::default()
            .config(config())
            .app_key("app-key")
            .secret_key(Secret::new("secret"))
    };
    // No keys, or an empty code: nothing sent.
    let (c, transport) = client_with(ClientOptions::default().config(config()));
    assert!(
        tokio_test(c.generate_session("code"))
            .unwrap_err()
            .is_configuration()
    );
    let (c2, transport2) = client_with(keys());
    assert!(
        tokio_test(c2.generate_session(""))
            .unwrap_err()
            .is_configuration()
    );
    assert_eq!(transport.count() + transport2.count(), 0);

    // A refusal: AuthenticationError "GenAcsTok failed: <emsg>", sent once.
    let (c, transport) = client_with(keys());
    transport.set_fallback(MemReply::status(
        500,
        r#"{"stat":"Not_Ok","emsg":"Invalid code"}"#,
    ));
    let err = tokio_test(c.generate_session("code")).unwrap_err();
    assert!(err.is_authentication(), "{err}");
    assert_eq!(
        err.as_api().unwrap().message,
        format!(
            "GenAcsTok failed: Invalid code (this client: production, {})",
            crate::environments::display_host(&config().base_url)
        )
    );
    assert_eq!(transport.count(), 1);
    // No emsg.
    let (c, transport) = client_with(keys());
    transport.script([MemReply::ok(r#"{"stat":"Not_Ok"}"#)]);
    let err = tokio_test(c.generate_session("code")).unwrap_err();
    assert_eq!(
        err.as_api().unwrap().message,
        format!(
            "GenAcsTok failed (no error message from the server) (this client: production, {})",
            crate::environments::display_host(&config().base_url)
        )
    );
    // Unknown outcome and an unreadable success: the code is single-use.
    let (c, transport) = client_with(keys());
    transport.script([MemReply::failure("read_timeout")]);
    let err = tokio_test(c.generate_session("code")).unwrap_err();
    assert!(err.is_authentication(), "{err}");
    assert_eq!(
        err.to_string(),
        "GenAcsTok outcome unknown: the authorisation code is single-use; restart the login"
    );
    let (c, transport) = client_with(keys());
    transport.script([MemReply::ok(r#"{"stat":"Ok","access_token":""}"#)]);
    let err = tokio_test(c.generate_session("code")).unwrap_err();
    assert!(err.is_authentication(), "{err}");
    assert_eq!(
        err.to_string(),
        "GenAcsTok response could not be parsed; the authorisation code is single-use; restart the login"
    );
    assert!(c.access_token().is_none());
    // A failure that provably sent nothing keeps its type.
    let (c, transport) = client_with(keys());
    transport.script([MemReply::failure("connect_error")]);
    assert!(
        tokio_test(c.generate_session("code"))
            .unwrap_err()
            .is_network()
    );
    assert_eq!(transport.count(), 1);
}

#[test]
fn login_url_needs_the_app_key() {
    let (c, _) = client();
    assert!(c.login_url().unwrap_err().is_configuration());
    let (c, _) = client_with(options().app_key("my app"));
    assert_eq!(
        c.login_url().unwrap(),
        "https://v2api.tradesmartonline.in/OAuthlogin/authorize/oauth?client_id=my%20app"
    );
}

#[test]
fn debug_shows_the_client_id_only() {
    let (c, _) = client_with(
        options()
            .app_key("app-key-value")
            .secret_key(Secret::new("secret-value")),
    );
    let text = format!("{c:?}");
    assert_eq!(
        text,
        format!(r#"AsyncTradeSmart {{ client_id: "{ID}", environment: production }}"#)
    );
    let o = options()
        .app_key("app-key-value")
        .secret_key(Secret::new("secret-value"));
    let text = format!("{o:?}");
    assert!(
        !text.contains(TOKEN) && !text.contains("app-key-value") && !text.contains("secret-value"),
        "{text}"
    );
}

fn env_with(vars: &[(&str, &str)]) -> FakeEnv {
    let mut env = test_env();
    for (k, v) in vars {
        env.set(k, v);
    }
    env
}

#[test]
fn from_env_takes_the_client_id_and_token_from_the_environment() {
    let env = env_with(&[
        ("TRADESMART_CLIENT_ID", ID),
        ("TRADESMART_ACCESS_TOKEN", " env-token\n"),
    ]);
    let transport = MemoryTransport::new();
    let c = AsyncTradeSmart::from_env_deps(
        FromEnvOptions::default().config(config()),
        Arc::new(env),
        Some(transport.clone()),
    )
    .unwrap();
    assert_eq!(c.client_id(), ID);
    transport.script([MemReply::ok(r#"{"stat":"Ok"}"#)]);
    tokio_test(c.request("Limits", Payload::new(), RequestOptions::read())).unwrap();
    assert_eq!(
        transport.requests()[0].authorization().unwrap(),
        "Bearer env-token"
    );
}

#[test]
fn from_env_refuses_an_unsendable_environment_token_at_once() {
    let env = env_with(&[
        ("TRADESMART_CLIENT_ID", ID),
        ("TRADESMART_ACCESS_TOKEN", "bad token"),
    ]);
    let err = AsyncTradeSmart::from_env_deps(
        FromEnvOptions::default(),
        Arc::new(env),
        Some(MemoryTransport::new()),
    )
    .unwrap_err();
    assert!(err.is_configuration(), "{err}");
    assert!(!err.to_string().contains("bad token"));
}

#[test]
fn from_env_reads_the_saved_login_also_inside_a_runtime() {
    use crate::token::StoredLogin;
    use crate::token::store::write_token_file;
    let env = test_env();
    let path = crate::token::resolve_token_path(&env, Environment::Production).unwrap();
    let issued = utc_now().with_timezone(&crate::time_input::IST);
    let login = StoredLogin {
        client_id: ID.to_owned(),
        access_token: Secret::new("saved-token"),
        issued_at: issued,
        expires_at: crate::auth::next_expiry(&issued).unwrap(),
    };
    write_token_file(&path, &login, env.platform(), Environment::Production).unwrap();
    let env = Arc::new(env);
    // Outside a runtime the file is read directly; inside one on a blocking thread.
    let c = AsyncTradeSmart::from_env_deps(
        FromEnvOptions::default(),
        env.clone(),
        Some(MemoryTransport::new()),
    )
    .unwrap();
    assert_eq!(c.access_token().unwrap().value().expose(), "saved-token");
    let c = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .unwrap()
        .block_on(async {
            AsyncTradeSmart::from_env_deps(
                FromEnvOptions::default(),
                env,
                Some(MemoryTransport::new()),
            )
        })
        .unwrap();
    assert_eq!(c.client_id(), ID);
    assert_eq!(c.access_token().unwrap().value().expose(), "saved-token");
}

#[test]
fn from_env_without_a_token_or_app_key_names_the_login_command() {
    let err = AsyncTradeSmart::from_env_deps(
        FromEnvOptions::default(),
        Arc::new(env_with(&[("TRADESMART_CLIENT_ID", ID)])),
        Some(MemoryTransport::new()),
    )
    .unwrap_err();
    assert!(err.is_configuration(), "{err}");
    assert!(err.to_string().contains("login"), "{err}");
    // With an app key the client is built and the first call says why there is no token.
    let env = env_with(&[("TRADESMART_CLIENT_ID", ID), ("TRADESMART_APP_KEY", "k")]);
    let transport = MemoryTransport::new();
    let c = AsyncTradeSmart::from_env_deps(
        FromEnvOptions::default(),
        Arc::new(env),
        Some(transport.clone()),
    )
    .unwrap();
    let err = tokio_test(c.request("Limits", Payload::new(), RequestOptions::read())).unwrap_err();
    assert!(err.is_authentication(), "{err}");
    assert!(err.to_string().contains("no saved login"), "{err}");
    assert_eq!(transport.count(), 0);
}

/// The DEBUG response line carries the reply's top-level `stat` word when it is one of the contract's words (any
/// letter case, shown as received, quoted); any other text is the fixed `stat=<other>`, so server text such as a
/// price-band message is never echoed. A list, a nested `stat`, a non-text `stat` or a body that is not JSON adds
/// nothing.
#[test]
fn the_response_line_carries_the_top_level_stat_word() {
    let long = "A".repeat(100);
    let cases: [(String, Option<String>); 11] = [
        (
            r#"{"stat":"Ok"}"#.to_owned(),
            Some(r#"stat="Ok""#.to_owned()),
        ),
        (
            r#"{"al_id":"1","stat":"Oi created"}"#.to_owned(),
            Some(r#"stat="Oi created""#.to_owned()),
        ),
        (
            r#"{"stat":"not_ok","emsg":"x"}"#.to_owned(),
            Some(r#"stat="not_ok""#.to_owned()),
        ),
        (
            r#"{"stat":"OI deleted"}"#.to_owned(),
            Some(r#"stat="OI deleted""#.to_owned()),
        ),
        (
            r#"{"stat":"true"}"#.to_owned(),
            Some(r#"stat="true""#.to_owned()),
        ),
        (
            r#"{"stat":"17070: The Price is out of the current LPP range NIFTY 24000"}"#.to_owned(),
            Some("stat=<other>".to_owned()),
        ),
        (
            format!(r#"{{"stat":"{long}"}}"#),
            Some("stat=<other>".to_owned()),
        ),
        (r#"[{"stat":"Ok"}]"#.to_owned(), None),
        (r#"{"data":{"stat":"Ok"},"x":1}"#.to_owned(), None),
        (r#"{"stat":5}"#.to_owned(), None),
        ("<html>busy</html>".to_owned(), None),
    ];
    for (body, expected) in cases {
        let (logs, _guard) = capture_logs();
        let (c, transport) = client();
        transport.script([MemReply::ok(&body)]);
        let _ = tokio_test(c.request("Limits", Payload::new(), RequestOptions::read()));
        let lines = logged(&logs.text(), "DEBUG", "tradesmart.transport");
        let line = lines
            .iter()
            .find(|l| l.starts_with("POST /Limits -> HTTP 200"))
            .unwrap_or_else(|| panic!("no response line for {body}: {lines:?}"));
        match &expected {
            Some(stat) => assert!(
                line.starts_with(&format!("POST /Limits -> HTTP 200 {stat} ")),
                "{body}: {line}"
            ),
            None => assert!(!line.contains("stat="), "{body}: {line}"),
        }
        for echoed in ["LPP", "NIFTY", "24000", "AAAA"] {
            assert!(!line.contains(echoed), "{body}: {line}");
        }
    }
}
