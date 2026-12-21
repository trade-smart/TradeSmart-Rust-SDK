//! The script master over a loopback HTTP server (the real download path: a fresh connection, one GET, never
//! retried, never redirected), the cache folder, the atomic writer, the parse off the runtime thread and the
//! parsed-row cache.

use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, SystemTime};

use chrono::{DateTime, Utc};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpListener;
use tokio::task::JoinHandle;

use super::cache_dir::{resolve_cache_dir, script_master_target};
use super::download::{FillError, write_atomic};
use super::freshness::parse_check_stamp;
use super::parse::{LoadError, load_script_master, open_shared};
use super::rows::{IndexRef, RowCache};
use super::{DownloadInstrumentsOptions, InstrumentsOptions};
use crate::client::{AsyncTradeSmart, utc_now};
use crate::config::ClientConfig;
use crate::env::{Platform, ProcessEnvironment};
use crate::error::Error;
use crate::models::Exchange;
use crate::testsupport::memory_transport::MemoryTransport;
use crate::testsupport::script_master::{write_cached, zip_of};
use crate::testsupport::{FakeEnv, capture_logs, logged, loopback_url, test_env};
use crate::{ClientOptions, InstrumentRow};

// ----- a loopback HTTP server -----

/// A minimal HTTP/1.1 server on `127.0.0.1:0`: records every request head and answers by `answer(n, head)`, then
/// closes the connection. `None` closes it without an answer.
struct Server {
    base: String,
    heads: Arc<Mutex<Vec<String>>>,
    task: JoinHandle<()>,
}

type Answer = Arc<dyn Fn(usize, &str) -> Option<Vec<u8>> + Send + Sync>;

impl Server {
    async fn start(
        answer: impl Fn(usize, &str) -> Option<Vec<u8>> + Send + Sync + 'static,
    ) -> Self {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let base = loopback_url(&format!("http://{}", listener.local_addr().unwrap()));
        let heads = Arc::new(Mutex::new(Vec::new()));
        let answer: Answer = Arc::new(answer);
        let seen = heads.clone();
        let task = tokio::spawn(async move {
            loop {
                let Ok((mut sock, _)) = listener.accept().await else {
                    return;
                };
                let seen = seen.clone();
                let answer = answer.clone();
                tokio::spawn(async move {
                    let mut head = Vec::new();
                    let mut buf = [0u8; 1024];
                    while !head.windows(4).any(|w| w == b"\r\n\r\n") {
                        match sock.read(&mut buf).await {
                            Ok(0) | Err(_) => return,
                            Ok(n) => head.extend_from_slice(&buf[..n]),
                        }
                    }
                    let head = String::from_utf8_lossy(&head).into_owned();
                    let n = {
                        let mut seen = seen.lock().unwrap();
                        seen.push(head.clone());
                        seen.len() - 1
                    };
                    if let Some(reply) = answer(n, &head) {
                        let _ = sock.write_all(&reply).await;
                    }
                    let _ = sock.shutdown().await;
                });
            }
        });
        Self { base, heads, task }
    }

    fn heads(&self) -> Vec<String> {
        self.heads.lock().unwrap().clone()
    }

    fn count(&self) -> usize {
        self.heads.lock().unwrap().len()
    }
}

impl Drop for Server {
    fn drop(&mut self) {
        self.task.abort();
    }
}

/// A whole response with `status`, extra header lines and `body`.
fn response(status: &str, headers: &[&str], body: &[u8]) -> Vec<u8> {
    let mut out = format!(
        "HTTP/1.1 {status}\r\nContent-Length: {}\r\nConnection: close\r\n",
        body.len()
    );
    for h in headers {
        out.push_str(h);
        out.push_str("\r\n");
    }
    out.push_str("\r\n");
    let mut out = out.into_bytes();
    out.extend_from_slice(body);
    out
}

const NSE_TEXT: &str = "Exchange,Token,LotSize,Symbol,TradingSymbol,Instrument,TickSize,\n\
                        NSE,22,1,ACC,ACC-EQ,EQ,0.05,\n\
                        NSE,2885,1,RELIANCE,RELIANCE-EQ,EQ,0.10,\n";

/// An NFO file: futures and options of two symbols, the OPT -> FUT fallback family and a duplicate symbol.
const NFO_TEXT: &str = "Exchange,Token,LotSize,Symbol,TradingSymbol,Expiry,Instrument,OptionType,StrikePrice,TickSize,\n\
     NFO,1,65,NIFTY,NIFTY25NOV26F,25-NOV-2026,FUTIDX,XX,0,0.10,\n\
     NFO,2,65,NIFTY,NIFTY25NOV2626000CE,25-NOV-2026,OPTIDX,CE,26000,0.05,\n\
     NFO,3,65,NIFTY,NIFTY25NOV2626000PE,25-NOV-2026,OPTIDX,PE,26000,0.05,\n\
     NFO,4,65,nifty ,NIFTY30DEC26F,30-DEC-2026,futidx,XX,0,0.10,\n\
     NFO,5,20,BSXOPT,SENSEX26NOV81400CE,26-NOV-2026,OPTIDX,CE,81400,0.05,\n\
     NFO,6,20,BSXFUT,SENSEX26NOVFUT,26-NOV-2026,FUTIDX,XX,0,0.05,\n\
     NFO,7,1,ACC,ACC-EQ,,EQ,,,0.05,\n\
     NFO,8,1,ACC,acc-eq,,EQ,,,0.05,\n";

/// A zip of one member.
fn zip_one(name: &str, text: &str) -> Vec<u8> {
    zip_of(&[(name, text.as_bytes())])
}

/// A server answering every request with the NSE zip and `last_modified`.
async fn master_server(last_modified: &str) -> Server {
    let body = zip_one("NSE_symbols.txt", NSE_TEXT);
    let lm = format!("Last-Modified: {last_modified}");
    Server::start(move |_, _| Some(response("200 OK", &[&lm], &body))).await
}

/// A client in `env` whose script master comes from `base`.
fn client_in(env: FakeEnv, base: &str, config: ClientConfig) -> AsyncTradeSmart {
    let config = ClientConfig {
        script_master_base_url: base.to_owned(),
        ..config
    };
    AsyncTradeSmart::with_deps(
        "T1",
        ClientOptions::default().config(config).access_token("tok"),
        MemoryTransport::new(),
        Arc::new(env),
    )
    .unwrap()
}

/// The HTTP date of a time (whole seconds).
fn http_date(t: DateTime<Utc>) -> String {
    t.format("%a, %d %b %Y %H:%M:%S GMT").to_string()
}

fn mtime(path: &Path) -> DateTime<Utc> {
    DateTime::<Utc>::from(std::fs::metadata(path).unwrap().modified().unwrap())
}

fn opts() -> DownloadInstrumentsOptions {
    DownloadInstrumentsOptions::default()
}

/// The files in `dir` (names), sorted.
fn names(dir: &Path) -> Vec<String> {
    let mut out: Vec<String> = match std::fs::read_dir(dir) {
        Ok(entries) => entries
            .map(|e| e.unwrap().file_name().to_string_lossy().into_owned())
            .collect(),
        Err(_) => Vec::new(),
    };
    out.sort();
    out
}

// ----- the download -----

#[tokio::test]
async fn download_writes_the_file_and_sidecar_into_the_cache_folder() {
    let srv = master_server("Tue, 10 Nov 2026 01:30:00 GMT").await;
    let env = test_env();
    let folder = crate::testsupport::cache_folder(&env);
    let client = client_in(env, &srv.base, ClientConfig::default());
    let path = client
        .download_instruments(Exchange::Nse, opts())
        .await
        .unwrap();
    assert_eq!(path, folder.join("NSE_symbols.txt"));
    assert_eq!(std::fs::read_to_string(&path).unwrap(), NSE_TEXT);
    assert_eq!(
        mtime(&path),
        DateTime::parse_from_rfc3339("2026-11-10T01:30:00Z")
            .unwrap()
            .to_utc()
    );
    let stamp = std::fs::read(folder.join("NSE_symbols.txt.checked")).unwrap();
    let checked = parse_check_stamp(&stamp).unwrap();
    assert!((utc_now() - checked).num_seconds().abs() < 60, "{checked}");
    assert_eq!(
        names(&folder),
        vec!["NSE_symbols.txt", "NSE_symbols.txt.checked"]
    );
    let heads = srv.heads();
    assert_eq!(heads.len(), 1);
    let head = heads[0].to_ascii_lowercase();
    assert!(
        head.starts_with("get /nse_symbols.txt.zip http/1.1\r\n"),
        "{head}"
    );
    assert!(
        head.contains("\r\nuser-agent: tradesmart-rust/2.4.0\r\n"),
        "{head}"
    );
    assert!(!head.contains("authorization"), "{head}");
    assert!(!head.contains("if-modified-since"), "{head}");
}

#[tokio::test]
async fn windows_rules_save_under_localappdata() {
    let srv = master_server("Tue, 10 Nov 2026 01:30:00 GMT").await;
    let mut env = test_env();
    env.set_platform(Platform::Windows);
    let want = env
        .root()
        .join("localappdata")
        .join("tradesmart")
        .join("Cache")
        .join("NSE_symbols.txt");
    let client = client_in(env, &srv.base, ClientConfig::default());
    let path = client
        .download_instruments(Exchange::Nse, opts())
        .await
        .unwrap();
    assert_eq!(path, want);
    assert!(path.is_file());
}

/// Linux and macOS alike: `~/.cache/tradesmart` without `XDG_CACHE_HOME` (never `~/Library/Caches`).
#[tokio::test]
async fn posix_rules_without_xdg_save_under_the_home_cache() {
    let srv = master_server("Tue, 10 Nov 2026 01:30:00 GMT").await;
    let mut env = test_env();
    env.set_platform(Platform::Posix);
    env.remove("XDG_CACHE_HOME");
    let want = env
        .home()
        .join(".cache")
        .join("tradesmart")
        .join("NSE_symbols.txt");
    let client = client_in(env, &srv.base, ClientConfig::default());
    let path = client
        .download_instruments(Exchange::Nse, opts())
        .await
        .unwrap();
    assert_eq!(path, want);
    assert!(path.is_file());
}

#[tokio::test]
async fn a_redirect_is_not_followed() {
    let other = master_server("Tue, 10 Nov 2026 01:30:00 GMT").await;
    let location = format!("Location: {}/NSE_symbols.txt.zip", other.base);
    let srv = Server::start(move |_, _| Some(response("302 Found", &[&location], b""))).await;
    let env = test_env();
    let folder = env.root().join("masters");
    let client = client_in(
        env,
        &srv.base,
        ClientConfig {
            instruments_dir: Some(folder.clone()),
            ..ClientConfig::default()
        },
    );
    let err = client
        .download_instruments(Exchange::Nse, opts())
        .await
        .unwrap_err();
    let Error::ResponseParse(parse) = &err else {
        panic!("{err:?}")
    };
    assert_eq!(
        parse.message,
        "script master download was redirected (HTTP 302); redirects are never followed"
    );
    assert_eq!(parse.http_status, Some(302));
    assert_eq!(parse.endpoint, "script_master");
    assert_eq!(srv.count(), 1);
    assert_eq!(other.count(), 0, "the redirect was followed");
    assert!(names(&folder).is_empty());
}

#[tokio::test]
async fn a_failed_download_is_one_request() {
    for (answer, class) in [
        (
            Some(response(
                "503 Service Unavailable",
                &[],
                b"{\"stat\":\"Not_Ok\"}",
            )),
            "ServerError",
        ),
        (
            Some(response("500 Internal Server Error", &[], b"")),
            "ServerError",
        ),
        (Some(response("404 Not Found", &[], b"")), "NotFoundError"),
        (
            Some(response("401 Unauthorized", &[], b"")),
            "AuthenticationError",
        ),
        (
            Some(response("403 Forbidden", &[], b"")),
            "AuthenticationError",
        ),
        (
            Some(response("429 Too Many Requests", &[], b"")),
            "RateLimitError",
        ),
        (Some(response("418 I'm a teapot", &[], b"")), "APIError"),
        (
            Some(response("204 No Content", &[], b"")),
            "ResponseParseError",
        ),
        (None, "NetworkError"),
    ] {
        let reply = answer.clone();
        let srv = Server::start(move |_, _| reply.clone()).await;
        let env = test_env();
        let folder = env.root().join("masters");
        let client = client_in(
            env,
            &srv.base,
            ClientConfig {
                instruments_dir: Some(folder.clone()),
                ..ClientConfig::default()
            },
        );
        let err = client
            .download_instruments(Exchange::Nse, opts())
            .await
            .unwrap_err();
        assert_eq!(err.contract_name(), class, "{err}");
        assert_eq!(srv.count(), 1, "{class}: one request, never retried");
        assert!(names(&folder).is_empty(), "{class}: nothing saved");
        if let Some(api) = err.as_api() {
            assert_eq!(api.endpoint, "script_master");
            assert!(
                api.message.starts_with("script_master: HTTP "),
                "{}",
                api.message
            );
        }
    }
}

/// A server error's JSON body is kept, redacted, as `raw`; the message holds the status only.
#[tokio::test]
async fn a_refused_download_keeps_a_json_body_redacted() {
    let body = br#"{"stat":"Not_Ok","emsg":"down","susertoken":"abc123secret"}"#.to_vec();
    let srv =
        Server::start(move |_, _| Some(response("503 Service Unavailable", &[], &body))).await;
    let env = test_env();
    let folder = env.root().join("masters");
    let client = client_in(
        env,
        &srv.base,
        ClientConfig {
            instruments_dir: Some(folder.clone()),
            ..ClientConfig::default()
        },
    );
    let err = client
        .download_instruments(Exchange::Nse, opts())
        .await
        .unwrap_err();
    let api = err.as_api().unwrap();
    assert_eq!(api.message, "script_master: HTTP 503");
    assert_eq!(api.http_status, Some(503));
    let raw = api.raw.as_ref().unwrap().to_json_string();
    assert!(!raw.contains("abc123secret"), "{raw}");
    assert!(raw.contains("\"emsg\":\"down\""), "{raw}");
}

/// A saved download and a fresh file reused each log one DEBUG line on `tradesmart.instruments`, naming the file only.
#[tokio::test]
async fn a_download_and_a_cache_hit_log_debug_lines() {
    let (logs, _guard) = capture_logs();
    let srv = master_server("Mon, 02 Nov 2026 01:30:00 GMT").await;
    let client = client_in(test_env(), &srv.base, ClientConfig::default());
    client
        .download_instruments(Exchange::Nse, opts())
        .await
        .unwrap();
    client
        .download_instruments(Exchange::Nse, opts())
        .await
        .unwrap();
    assert_eq!(srv.count(), 1);
    assert_eq!(
        logged(&logs.text(), "DEBUG", "tradesmart.instruments"),
        [
            "script master NSE_symbols.txt downloaded and saved",
            "script master NSE_symbols.txt is current; nothing downloaded",
        ],
        "{}",
        logs.text()
    );
}

/// A 304 to a re-check logs one DEBUG line: the saved file is kept.
#[tokio::test]
async fn a_not_modified_answer_logs_a_debug_line() {
    let (logs, _guard) = capture_logs();
    let srv = Server::start(|_, _| Some(response("304 Not Modified", &[], b""))).await;
    let env = test_env();
    let folder = env.root().join("masters");
    std::fs::create_dir_all(&folder).unwrap();
    let old = DateTime::parse_from_rfc3339("2026-11-02T01:30:00Z")
        .unwrap()
        .to_utc();
    write_cached(
        &folder.join("NSE_symbols.txt"),
        NSE_TEXT,
        SystemTime::from(old),
    );
    let client = client_in(
        env,
        &srv.base,
        ClientConfig {
            instruments_dir: Some(folder),
            ..ClientConfig::default()
        },
    );
    client
        .download_instruments(Exchange::Nse, opts())
        .await
        .unwrap();
    assert_eq!(
        logged(&logs.text(), "DEBUG", "tradesmart.instruments"),
        ["script master NSE_symbols.txt not modified; the saved file is kept"],
        "{}",
        logs.text()
    );
}

#[tokio::test]
async fn a_second_call_within_the_recheck_window_sends_nothing() {
    // A file the server has not regenerated since the last refresh: stale, but checked just now.
    let srv = master_server("Mon, 02 Nov 2026 01:30:00 GMT").await;
    let client = client_in(test_env(), &srv.base, ClientConfig::default());
    let first = client
        .download_instruments(Exchange::Nse, opts())
        .await
        .unwrap();
    let second = client
        .download_instruments(Exchange::Nse, opts())
        .await
        .unwrap();
    assert_eq!(first, second);
    assert_eq!(srv.count(), 1, "the second call sent a request");
}

#[tokio::test]
async fn a_stale_file_is_rechecked_with_if_modified_since() {
    let srv = Server::start(|_, _| Some(response("304 Not Modified", &[], b""))).await;
    let env = test_env();
    let folder = env.root().join("masters");
    std::fs::create_dir_all(&folder).unwrap();
    let target = folder.join("NSE_symbols.txt");
    let old = DateTime::parse_from_rfc3339("2026-11-02T01:30:00Z")
        .unwrap()
        .to_utc();
    write_cached(&target, NSE_TEXT, SystemTime::from(old));
    let client = client_in(
        env,
        &srv.base,
        ClientConfig {
            instruments_dir: Some(folder.clone()),
            ..ClientConfig::default()
        },
    );
    let path = client
        .download_instruments(Exchange::Nse, opts())
        .await
        .unwrap();
    assert_eq!(path, target);
    assert_eq!(mtime(&target), old, "a 304 leaves the file untouched");
    let head = srv.heads()[0].to_ascii_lowercase();
    assert!(
        head.contains("\r\nif-modified-since: mon, 02 nov 2026 01:30:00 gmt\r\n"),
        "{head}"
    );
    assert!(folder.join("NSE_symbols.txt.checked").is_file());
}

#[tokio::test]
async fn force_and_dest_dir() {
    let now = utc_now();
    let srv = master_server(&http_date(now)).await;
    let env = test_env();
    let home = env.home();
    let client = client_in(env, &srv.base, ClientConfig::default());
    let path = client
        .download_instruments(Exchange::Nse, opts().dest_dir("~/x"))
        .await
        .unwrap();
    assert_eq!(path, home.join("x").join("NSE_symbols.txt"));
    // Fresh: no request.
    client
        .download_instruments(Exchange::Nse, opts().dest_dir("~/x"))
        .await
        .unwrap();
    assert_eq!(srv.count(), 1);
    // Forced: a full download (no If-Modified-Since) even though it is fresh.
    client
        .download_instruments(Exchange::Nse, opts().dest_dir("~/x").force(true))
        .await
        .unwrap();
    assert_eq!(srv.count(), 2);
    assert!(
        !srv.heads()[1]
            .to_ascii_lowercase()
            .contains("if-modified-since")
    );
    // Any letter case of the exchange code.
    let path = client
        .download_instruments("nse".parse().unwrap(), opts().dest_dir(home.join("y")))
        .await
        .unwrap();
    assert_eq!(path, home.join("y").join("NSE_symbols.txt"));
}

#[tokio::test]
async fn a_future_last_modified_is_capped_at_now() {
    let srv = master_server("Fri, 01 Jan 2100 00:00:00 GMT").await;
    let client = client_in(test_env(), &srv.base, ClientConfig::default());
    let before = utc_now();
    let path = client
        .download_instruments(Exchange::Nse, opts())
        .await
        .unwrap();
    let after = utc_now();
    let m = mtime(&path);
    assert!(
        m >= before - chrono::TimeDelta::seconds(1) && m <= after,
        "{m}"
    );
}

#[tokio::test]
async fn a_download_over_the_size_limit_is_a_parse_error() {
    let srv = Server::start(|_, _| {
        Some(b"HTTP/1.1 200 OK\r\nContent-Length: 300000000\r\n\r\nPK".to_vec())
    })
    .await;
    let env = test_env();
    let folder = env.root().join("masters");
    let client = client_in(
        env,
        &srv.base,
        ClientConfig {
            instruments_dir: Some(folder.clone()),
            ..ClientConfig::default()
        },
    );
    let err = client
        .download_instruments(Exchange::Nse, opts())
        .await
        .unwrap_err();
    let Error::ResponseParse(parse) = &err else {
        panic!("{err:?}")
    };
    assert_eq!(
        parse.message,
        "script master download is too large (over 268435456 bytes)"
    );
    assert_eq!(parse.http_status, Some(200));
    assert_eq!(srv.count(), 1);
    assert!(names(&folder).is_empty());
}

/// Sets the declared uncompressed size of the only member of a zip (local header and central directory).
fn with_declared_size(mut zip: Vec<u8>, size: u32) -> Vec<u8> {
    let local = zip.windows(4).position(|w| w == b"PK\x03\x04").unwrap();
    zip[local + 22..local + 26].copy_from_slice(&size.to_le_bytes());
    let central = zip.windows(4).position(|w| w == b"PK\x01\x02").unwrap();
    zip[central + 24..central + 28].copy_from_slice(&size.to_le_bytes());
    zip
}

#[tokio::test]
async fn zip_guards() {
    let big = "x".repeat(64);
    // Small enough for the lowered limit, so the CRC-32 check is what refuses it (the CRC-32 changed in the local
    // header and the central directory alike).
    let mut damaged = zip_one("NSE_symbols.txt", "A,B\n1,2\n");
    let local = damaged.windows(4).position(|w| w == b"PK\x03\x04").unwrap();
    damaged[local + 14] ^= 0xff;
    let central = damaged.windows(4).position(|w| w == b"PK\x01\x02").unwrap();
    damaged[central + 16] ^= 0xff;
    let cases: Vec<(Vec<u8>, &str)> = vec![
        (
            b"not a zip at all".to_vec(),
            "script master response is not a valid zip file",
        ),
        (Vec::new(), "script master response is not a valid zip file"),
        (
            zip_of(&[("readme.md", b"x"), ("folder/", b"")]),
            "script master zip contains no .txt file",
        ),
        (
            zip_one("NSE_symbols.txt", &big),
            "script master zip member is too large to unpack (over 16 bytes)",
        ),
        (damaged, "script master response is not a valid zip file"),
    ];
    for (body, message) in cases {
        let reply = body.clone();
        let srv = Server::start(move |_, _| Some(response("200 OK", &[], &reply))).await;
        let env = test_env();
        let folder = env.root().join("masters");
        let client = client_in(
            env,
            &srv.base,
            ClientConfig {
                instruments_dir: Some(folder.clone()),
                ..ClientConfig::default()
            },
        );
        client.scripts().set_unpack_limit(16);
        let err = client
            .download_instruments(Exchange::Nse, opts())
            .await
            .unwrap_err();
        let Error::ResponseParse(parse) = &err else {
            panic!("{message}: {err:?}")
        };
        assert_eq!(parse.message, message);
        assert_eq!(parse.http_status, Some(200));
        assert_eq!(parse.body, "");
        assert!(names(&folder).is_empty(), "{message}: {:?}", names(&folder));
    }
    // A member that declares a small size but inflates past the limit: unpacking stops (or the size check fails);
    // nothing is saved either way.
    let lying = with_declared_size(zip_one("NSE_symbols.txt", &big), 8);
    let srv = Server::start(move |_, _| Some(response("200 OK", &[], &lying))).await;
    let env = test_env();
    let folder = env.root().join("masters");
    let client = client_in(
        env,
        &srv.base,
        ClientConfig {
            instruments_dir: Some(folder.clone()),
            ..ClientConfig::default()
        },
    );
    client.scripts().set_unpack_limit(16);
    let err = client
        .download_instruments(Exchange::Nse, opts())
        .await
        .unwrap_err();
    assert!(err.is_response_parse(), "{err:?}");
    assert!(names(&folder).is_empty());
}

#[tokio::test]
async fn the_member_is_chosen_by_name_and_never_used_as_a_path() {
    let cases: Vec<(Vec<u8>, &str)> = vec![
        (
            zip_of(&[
                ("readme.txt", b"readme"),
                ("dir/", b""),
                ("dir/nse_SYMBOLS.TXT", b"chosen"),
            ]),
            "chosen",
        ),
        (
            zip_of(&[
                ("notes.md", b"x"),
                ("other.TXT", b"first"),
                ("more.txt", b"second"),
            ]),
            "first",
        ),
        (
            zip_of(&[("../../evil/NSE_x.txt", b"by base name")]),
            "by base name",
        ),
        (
            zip_of(&[("a\\b\\NSE_symbols.txt", b"windows path")]),
            "windows path",
        ),
    ];
    for (body, want) in cases {
        let reply = body.clone();
        let srv = Server::start(move |_, _| Some(response("200 OK", &[], &reply))).await;
        let env = test_env();
        let folder = env.root().join("masters");
        let client = client_in(
            env,
            &srv.base,
            ClientConfig {
                instruments_dir: Some(folder.clone()),
                ..ClientConfig::default()
            },
        );
        let path = client
            .download_instruments(Exchange::Nse, opts())
            .await
            .unwrap();
        assert_eq!(std::fs::read_to_string(&path).unwrap(), want);
        assert_eq!(
            names(&folder),
            vec!["NSE_symbols.txt", "NSE_symbols.txt.checked"],
            "{want}"
        );
    }
}

// ----- instruments() -----

#[tokio::test]
async fn instruments_returns_a_fresh_list_each_call() {
    let srv = master_server(&http_date(utc_now())).await;
    let client = client_in(test_env(), &srv.base, ClientConfig::default());
    let first = client
        .instruments(Exchange::Nse, InstrumentsOptions::default())
        .await
        .unwrap();
    assert_eq!(first.len(), 2);
    assert_eq!(first[1].get("Token"), Some("2885"));
    assert_eq!(first[1].get(""), Some(""), "the empty trailing column");
    assert_eq!(
        first[0].keys().collect::<Vec<_>>(),
        vec![
            "Exchange",
            "Token",
            "LotSize",
            "Symbol",
            "TradingSymbol",
            "Instrument",
            "TickSize",
            ""
        ]
    );
    let second = client
        .instruments(Exchange::Nse, InstrumentsOptions::default())
        .await
        .unwrap();
    assert_eq!(first, second);
    assert_eq!(srv.count(), 1, "the fresh file is reused");
}

/// `instruments()` is served from the client's parsed-row cache: an unchanged file is parsed once, however often
/// (and however many tasks at once) ask, and each caller still gets a list of its own; a changed file is parsed again.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn instruments_parses_an_unchanged_file_once() {
    let srv = master_server(&http_date(utc_now())).await;
    let env = test_env();
    let folder = env.root().join("masters");
    let client = client_in(
        env,
        &srv.base,
        ClientConfig {
            instruments_dir: Some(folder.clone()),
            ..ClientConfig::default()
        },
    );
    let mut first = client
        .instruments(Exchange::Nse, InstrumentsOptions::default())
        .await
        .unwrap();
    let calls = (0..4).map(|_| {
        let client = client.clone();
        tokio::spawn(async move {
            client
                .instruments(Exchange::Nse, InstrumentsOptions::default())
                .await
        })
    });
    for call in futures_util::future::join_all(calls).await {
        assert_eq!(call.unwrap().unwrap(), first);
    }
    assert_eq!(client.scripts().rows().parse_count(), 1);
    // The list is the caller's own: changing it changes nothing the next caller gets.
    first.clear();
    let again = client
        .instruments(Exchange::Nse, InstrumentsOptions::default())
        .await
        .unwrap();
    assert_eq!(again.len(), 2);
    // A newer file version (other rows) is parsed again, and its rows are returned.
    let path = folder.join("NSE_symbols.txt");
    std::fs::write(
        &path,
        format!("{NSE_TEXT}NSE,11536,1,TCS,TCS-EQ,EQ,0.05,\n"),
    )
    .unwrap();
    let later = SystemTime::now() + Duration::from_secs(60);
    std::fs::File::options()
        .write(true)
        .open(&path)
        .unwrap()
        .set_modified(later)
        .unwrap();
    let refreshed = client
        .instruments(Exchange::Nse, InstrumentsOptions::default())
        .await
        .unwrap();
    assert_eq!(refreshed.len(), 3);
    assert_eq!(refreshed[2].get("TradingSymbol"), Some("TCS-EQ"));
    assert_eq!(client.scripts().rows().parse_count(), 2);
    assert_eq!(srv.count(), 1);
}

/// A forced download that saves a file with the same `Last-Modified` and the same size but other content (so the same
/// modification time and size) is never answered from the rows of the file it replaced: the client's own save drops
/// that exchange's cached rows, for `instruments()` and for the sliced orders and live chains alike.
#[tokio::test]
async fn a_saved_download_drops_the_cached_rows_even_with_the_same_time_and_size() {
    let other = NSE_TEXT.replace("NSE,22,", "NSE,23,");
    assert_eq!(other.len(), NSE_TEXT.len());
    let bodies = [
        zip_one("NSE_symbols.txt", NSE_TEXT),
        zip_one("NSE_symbols.txt", &other),
    ];
    let lm = format!("Last-Modified: {}", http_date(utc_now()));
    let srv = Server::start(move |n, _| Some(response("200 OK", &[&lm], &bodies[n.min(1)]))).await;
    let env = test_env();
    let folder = env.root().join("masters");
    let client = client_in(
        env,
        &srv.base,
        ClientConfig {
            instruments_dir: Some(folder.clone()),
            ..ClientConfig::default()
        },
    );
    let before = client
        .instruments(Exchange::Nse, InstrumentsOptions::default())
        .await
        .unwrap();
    assert_eq!(before[0].get("Token"), Some("22"));
    let path = folder.join("NSE_symbols.txt");
    let (time, size) = (mtime(&path), std::fs::metadata(&path).unwrap().len());
    client
        .download_instruments(Exchange::Nse, opts().force(true))
        .await
        .unwrap();
    assert_eq!(srv.count(), 2);
    assert_eq!(
        (mtime(&path), std::fs::metadata(&path).unwrap().len()),
        (time, size),
        "the same file version key"
    );
    let after = client
        .instruments(Exchange::Nse, InstrumentsOptions::default())
        .await
        .unwrap();
    assert_eq!(after[0].get("Token"), Some("23"));
    let index = client.script_index(&Exchange::Nse).await.unwrap();
    assert_eq!(
        index.instrument_row("ACC-EQ").unwrap().get("Token"),
        Some("23")
    );
}

/// A call dropped while its save runs on the blocking pool (a timeout or `select!` around it) still drops the
/// exchange's cached rows: the save finishes there, and the drop of the rows with it, so the next call gets the new
/// file's rows (same `Last-Modified`, same size: the same version key).
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_save_that_outlives_its_dropped_call_still_drops_the_cached_rows() {
    let other = NSE_TEXT.replace("NSE,22,", "NSE,23,");
    let bodies = [
        zip_one("NSE_symbols.txt", NSE_TEXT),
        zip_one("NSE_symbols.txt", &other),
    ];
    let lm = format!("Last-Modified: {}", http_date(utc_now()));
    let srv = Server::start(move |n, _| Some(response("200 OK", &[&lm], &bodies[n.min(1)]))).await;
    let env = test_env();
    let folder = env.root().join("masters");
    let client = client_in(
        env,
        &srv.base,
        ClientConfig {
            instruments_dir: Some(folder),
            ..ClientConfig::default()
        },
    );
    let before = client
        .instruments(Exchange::Nse, InstrumentsOptions::default())
        .await
        .unwrap();
    assert_eq!(before[0].get("Token"), Some("22"));
    let (reached, reached_rx) = std::sync::mpsc::channel();
    let (release_tx, release) = std::sync::mpsc::channel();
    let (done, done_rx) = std::sync::mpsc::channel();
    client.scripts().hold_save(super::SaveHold {
        reached,
        release,
        done,
    });
    let call = {
        let client = client.clone();
        tokio::spawn(async move {
            client
                .download_instruments(Exchange::Nse, opts().force(true))
                .await
        })
    };
    // The save is on the blocking pool: the call is dropped there, then the save is let go.
    tokio::task::spawn_blocking(move || reached_rx.recv())
        .await
        .unwrap()
        .unwrap();
    call.abort();
    assert!(call.await.unwrap_err().is_cancelled());
    release_tx.send(()).unwrap();
    tokio::task::spawn_blocking(move || done_rx.recv())
        .await
        .unwrap()
        .unwrap();
    assert_eq!(srv.count(), 2);
    let after = client
        .instruments(Exchange::Nse, InstrumentsOptions::default())
        .await
        .unwrap();
    assert_eq!(after[0].get("Token"), Some("23"));
}

#[tokio::test]
async fn refusals_send_nothing() {
    let srv = master_server(&http_date(utc_now())).await;
    let env = test_env();
    let folder = env.root().join("masters");
    let client = client_in(
        env,
        &srv.base,
        ClientConfig {
            instruments_dir: Some(folder.clone()),
            ..ClientConfig::default()
        },
    );
    let unknown = Exchange::Unknown("XYZ".to_owned());
    let err = client
        .instruments(unknown.clone(), InstrumentsOptions::default())
        .await
        .unwrap_err();
    let Error::RequestValidation(v) = &err else {
        panic!("{err:?}")
    };
    assert_eq!(v.errors[0].loc, vec!["exch".to_owned()]);
    let err = client
        .download_instruments(unknown, opts())
        .await
        .unwrap_err();
    assert!(matches!(err, Error::RequestValidation(_)), "{err:?}");
    let err = client
        .download_instruments(Exchange::Nse, opts().dest_dir("a\0b"))
        .await
        .unwrap_err();
    assert!(err.is_configuration(), "{err:?}");
    assert!(!err.to_string().contains("a\0b"));
    client.close().await;
    let err = client
        .instruments(Exchange::Nse, InstrumentsOptions::default())
        .await
        .unwrap_err();
    assert_eq!(err.to_string(), "client is closed; create a new client");
    let err = client
        .download_instruments(Exchange::Nse, opts())
        .await
        .unwrap_err();
    assert!(err.is_configuration());
    assert_eq!(srv.count(), 0);
    assert!(names(&folder).is_empty());
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn concurrent_downloads_share_one_request() {
    let body = zip_one("NSE_symbols.txt", NSE_TEXT);
    let lm = format!("Last-Modified: {}", http_date(utc_now()));
    let srv = Server::start(move |_, _| {
        std::thread::sleep(Duration::from_millis(100));
        Some(response("200 OK", &[&lm], &body))
    })
    .await;
    let client = client_in(test_env(), &srv.base, ClientConfig::default());
    let mut tasks = Vec::new();
    for _ in 0..8 {
        let c = client.clone();
        tasks.push(tokio::spawn(async move {
            c.instruments(Exchange::Nse, InstrumentsOptions::default())
                .await
                .map(|rows| rows.len())
        }));
    }
    for t in tasks {
        assert_eq!(t.await.unwrap().unwrap(), 2);
    }
    assert_eq!(srv.count(), 1);
}

#[tokio::test]
async fn a_file_removed_before_the_read_is_downloaded_once_more() {
    let srv = master_server(&http_date(utc_now())).await;
    let client = client_in(test_env(), &srv.base, ClientConfig::default());
    let reads = Arc::new(AtomicUsize::new(0));
    let counter = reads.clone();
    let rows = client
        .scripts()
        .with_file(&client, &Exchange::Nse, move |path: PathBuf| {
            let n = counter.fetch_add(1, Ordering::SeqCst);
            async move {
                if n == 0 {
                    std::fs::remove_file(&path).unwrap();
                }
                load_script_master(&path, &Exchange::Nse).map(|rows| rows.len())
            }
        })
        .await
        .unwrap();
    assert_eq!((rows, reads.load(Ordering::SeqCst), srv.count()), (2, 2, 2));
    let err = client
        .scripts()
        .with_file(&client, &Exchange::Nse, |path: PathBuf| async move {
            std::fs::remove_file(&path).unwrap();
            load_script_master(&path, &Exchange::Nse).map(|rows| rows.len())
        })
        .await
        .unwrap_err();
    assert!(err.is_response_parse(), "{err:?}");
    assert_eq!(
        err.to_string(),
        "script master file NSE_symbols.txt was removed before it could be read; download the instruments again"
    );
}

/// The parse runs on the blocking pool: a `current_thread` runtime keeps answering a timer while a 50 MB file
/// parses.
#[test]
fn the_parse_never_runs_on_a_runtime_worker() {
    let rt = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .unwrap();
    rt.block_on(async {
        let env = test_env();
        let folder = env.root().join("masters");
        std::fs::create_dir_all(&folder).unwrap();
        let mut text = String::from("Exchange,Token,Payload\n");
        let payload = "x".repeat(1000);
        let mut i = 0;
        while text.len() < 50 * 1024 * 1024 {
            text.push_str(&format!("NSE,{i},{payload}\n"));
            i += 1;
        }
        std::fs::write(folder.join("NSE_symbols.txt"), &text).unwrap();
        drop(text);
        // Fresh (written now, after today's refresh or before it with the window): no request is needed; a request
        // would fail (nothing listens on port 9).
        let client = client_in(
            env,
            "http://127.0.0.1:9",
            ClientConfig {
                instruments_dir: Some(folder.clone()),
                ..ClientConfig::default()
            },
        );
        let now = utc_now();
        std::fs::write(
            folder.join("NSE_symbols.txt.checked"),
            crate::instruments::freshness::check_stamp_text(now),
        )
        .unwrap();
        let ticks = Arc::new(AtomicUsize::new(0));
        let counter = ticks.clone();
        let ticker = tokio::spawn(async move {
            loop {
                tokio::time::sleep(Duration::from_millis(1)).await;
                counter.fetch_add(1, Ordering::SeqCst);
            }
        });
        let started = std::time::Instant::now();
        let rows = client
            .instruments(Exchange::Nse, InstrumentsOptions::default())
            .await
            .unwrap();
        let took = started.elapsed();
        ticker.abort();
        assert_eq!(rows.len(), i);
        let ticks = ticks.load(Ordering::SeqCst);
        // A parse on the runtime thread would allow at most a tick or two while it runs.
        assert!(
            ticks >= 10 && took >= Duration::from_millis(20),
            "{ticks} ticks in {took:?}"
        );
    });
}

// ----- the cache folder -----

#[test]
fn the_cache_folder() {
    let sep = std::path::MAIN_SEPARATOR;
    type Setup = fn(&mut FakeEnv, &mut ClientConfig);
    type Want = fn(&FakeEnv) -> PathBuf;
    let cases: Vec<(&str, Setup, Want)> = vec![
        (
            "windows LOCALAPPDATA",
            |env, _| env.set_platform(Platform::Windows),
            |env| {
                env.root()
                    .join("localappdata")
                    .join("tradesmart")
                    .join("Cache")
            },
        ),
        (
            "windows LOCALAPPDATA with backslashes",
            |env, _| {
                env.set_platform(Platform::Windows);
                let v = format!("{}\\local\\app", env.root().display());
                env.set("LOCALAPPDATA", &v);
            },
            |env| {
                env.root()
                    .join("local")
                    .join("app")
                    .join("tradesmart")
                    .join("Cache")
            },
        ),
        (
            "windows blank LOCALAPPDATA",
            |env, _| {
                env.set_platform(Platform::Windows);
                env.set("LOCALAPPDATA", "  ");
            },
            |env| {
                env.home()
                    .join("AppData")
                    .join("Local")
                    .join("tradesmart")
                    .join("Cache")
            },
        ),
        (
            "posix XDG_CACHE_HOME",
            |env, _| {
                env.set_platform(Platform::Posix);
                let v = env.root().join("xdg-cache").to_string_lossy().into_owned();
                env.set("XDG_CACHE_HOME", &v);
            },
            |env| env.root().join("xdg-cache").join("tradesmart"),
        ),
        (
            "posix relative XDG_CACHE_HOME is ignored",
            |env, _| {
                env.set_platform(Platform::Posix);
                env.set("XDG_CACHE_HOME", "relative/cache");
            },
            |env| env.home().join(".cache").join("tradesmart"),
        ),
        (
            "posix without XDG_CACHE_HOME (Linux and macOS)",
            |env, _| {
                env.set_platform(Platform::Posix);
                env.remove("XDG_CACHE_HOME");
            },
            |env| env.home().join(".cache").join("tradesmart"),
        ),
        (
            "instruments_dir",
            |env, cfg| cfg.instruments_dir = Some(env.root().join("masters")),
            |env| env.root().join("masters"),
        ),
        (
            "instruments_dir with a leading ~",
            |_, cfg| cfg.instruments_dir = Some("~/masters".into()),
            |env| env.home().join("masters"),
        ),
        (
            "instruments_dir ~ alone",
            |_, cfg| cfg.instruments_dir = Some("~".into()),
            |env| env.home(),
        ),
        (
            "instruments_dir ~user is not expanded",
            |_, cfg| cfg.instruments_dir = Some("~other".into()),
            |env| env.cwd().join("~other"),
        ),
        (
            "relative instruments_dir",
            |_, cfg| cfg.instruments_dir = Some("data/masters".into()),
            |env| env.cwd().join("data").join("masters"),
        ),
        (
            "instruments_dir with dot parts",
            |_, cfg| cfg.instruments_dir = Some("./data/../masters".into()),
            |env| env.cwd().join("masters"),
        ),
    ];
    for (name, setup, want) in cases {
        // Posix rules take only a `/`-rooted XDG_CACHE_HOME, and a Windows host's temporary folder is `C:\...`: this
        // one case needs a Linux or macOS host (CI's Docker, macOS and arm64 jobs run it).
        if cfg!(windows) && name == "posix XDG_CACHE_HOME" {
            continue;
        }
        let mut env = test_env();
        let mut cfg = ClientConfig::default();
        setup(&mut env, &mut cfg);
        let got = resolve_cache_dir(&env, &cfg).unwrap_or_else(|e| panic!("{name}: {e}"));
        assert_eq!(got, want(&env), "{name} ({sep})");
    }
}

#[test]
fn cache_folder_errors_name_the_variable_never_the_value() {
    for (platform, variable) in [
        (Platform::Posix, "HOME"),
        (Platform::Windows, "USERPROFILE"),
    ] {
        let mut env = test_env();
        env.set_platform(platform);
        env.remove("XDG_CACHE_HOME");
        env.remove("LOCALAPPDATA");
        env.remove("HOME");
        env.remove("USERPROFILE");
        let err = resolve_cache_dir(&env, &ClientConfig::default()).unwrap_err();
        let text = err.to_string();
        assert!(err.is_configuration(), "{err:?}");
        assert!(
            text.contains(&format!("{variable} is not set")) && text.contains("instruments_dir"),
            "{text}"
        );
    }
    let mut env = test_env();
    env.set_cwd(PathBuf::new());
    let cfg = ClientConfig {
        instruments_dir: Some("relative".into()),
        ..ClientConfig::default()
    };
    let err = resolve_cache_dir(&env, &cfg).unwrap_err();
    assert!(err.to_string().contains("instruments_dir"), "{err}");
    let mut env = test_env();
    env.set_platform(Platform::Windows);
    env.set("LOCALAPPDATA", "C:\\bad\0path");
    let err = resolve_cache_dir(&env, &ClientConfig::default()).unwrap_err();
    let text = err.to_string();
    assert!(
        !text.contains("bad") && text.contains("LOCALAPPDATA"),
        "{text}"
    );
}

#[test]
fn the_target_file() {
    let env = test_env();
    let cfg = ClientConfig::default();
    let got = script_master_target(&env, &cfg, "NFO", Some(Path::new("~/x"))).unwrap();
    assert_eq!(got, env.home().join("x").join("NFO_symbols.txt"));
    let got = script_master_target(&env, &cfg, "NFO", None).unwrap();
    assert_eq!(
        got,
        resolve_cache_dir(&env, &cfg)
            .unwrap()
            .join("NFO_symbols.txt")
    );
    assert!(script_master_target(&env, &cfg, "NFO", Some(Path::new("a\0b"))).is_err());
}

// ----- the atomic writer and the shared reader -----

fn write_text(target: &Path, text: &str) -> Result<bool, Error> {
    let text = text.to_owned();
    write_atomic(
        target,
        move |file| {
            use std::io::Write;
            file.write_all(text.as_bytes()).map_err(FillError::Write)
        },
        None,
        None,
    )
}

/// A fresh file replaces the saved one while another reader still has the old one open through the shared open:
/// the replace succeeds and the reader keeps its old copy (on Windows this needs the reader's delete sharing).
#[test]
fn a_replace_while_a_reader_holds_the_file_open() {
    use std::io::Read;
    let dir = tempfile::tempdir().unwrap();
    let target = dir.path().join("NSE_symbols.txt");
    std::fs::write(&target, "old\n").unwrap();
    let mut reader = open_shared(&target).unwrap();
    write_text(&target, "new\n").unwrap();
    assert_eq!(std::fs::read_to_string(&target).unwrap(), "new\n");
    let mut old = String::new();
    reader.read_to_string(&mut old).unwrap();
    assert_eq!(old, "old\n");
    assert_eq!(
        names(dir.path()),
        vec!["NSE_symbols.txt"],
        "no temporary file is left"
    );
}

/// A replace that fails (the target is a folder that is not empty) leaves the saved copy, removes the temporary
/// file and says so.
#[test]
fn a_replace_that_fails_keeps_the_saved_copy() {
    let dir = tempfile::tempdir().unwrap();
    let target = dir.path().join("NSE_symbols.txt");
    std::fs::create_dir_all(target.join("inside")).unwrap();
    let err = write_text(&target, "new\n").unwrap_err();
    let text = err.to_string();
    assert!(
        text.contains("could not replace NSE_symbols.txt")
            && text.contains("the saved copy is unchanged"),
        "{text}"
    );
    assert_eq!(names(dir.path()), vec!["NSE_symbols.txt"]);
    assert!(target.join("inside").is_dir());
}

/// A missing folder is created; a source failure removes the temporary file and passes the source's error through.
#[test]
fn the_writer_creates_the_folder_and_cleans_up_after_a_source_failure() {
    let dir = tempfile::tempdir().unwrap();
    let target = dir.path().join("a").join("b").join("NSE_symbols.txt");
    write_text(&target, "x").unwrap();
    assert_eq!(std::fs::read_to_string(&target).unwrap(), "x");
    let err = write_atomic(
        &target,
        |_| Err(FillError::Source(Error::tradesmart("source failed"))),
        None,
        None,
    )
    .unwrap_err();
    assert_eq!(err.to_string(), "source failed");
    assert_eq!(names(target.parent().unwrap()), vec!["NSE_symbols.txt"]);
    assert_eq!(std::fs::read_to_string(&target).unwrap(), "x");
    let when = SystemTime::UNIX_EPOCH + Duration::from_secs(1_700_000_000);
    assert!(write_atomic(&target, |_| Ok(()), Some(when), None).unwrap());
    assert_eq!(
        std::fs::metadata(&target).unwrap().modified().unwrap(),
        when
    );
}

// ----- the parsed-row cache -----

fn write_master(dir: &Path, code: &str, text: &str) -> PathBuf {
    let path = dir.join(format!("{code}_symbols.txt"));
    std::fs::write(&path, text).unwrap();
    path
}

fn tokens<'a>(rows: impl IntoIterator<Item = &'a InstrumentRow>) -> Vec<String> {
    rows.into_iter()
        .map(|r| r.get("Token").unwrap().to_owned())
        .collect()
}

#[tokio::test]
async fn row_index_lookups() {
    let dir = tempfile::tempdir().unwrap();
    let path = write_master(dir.path(), "NFO", NFO_TEXT);
    let cache = RowCache::new();
    let idx = cache.get("NFO", &Exchange::Nfo, &path).await.ok().unwrap();
    assert_eq!(tokens(idx.rows()), ["1", "2", "3", "4", "5", "6", "7", "8"]);
    assert_eq!(tokens(idx.option_rows(" nifty25nov2626000ce")), ["2"]);
    assert_eq!(tokens(idx.future_rows("Nifty", "nfo")), ["1", "4"]);
    assert_eq!(tokens(idx.future_rows("BSXFUT", "NFO")), ["6"]);
    assert!(idx.future_rows("BSXOPT", "NFO").is_empty());
    assert_eq!(
        idx.instrument_row("ACC-EQ").unwrap().get("Token"),
        Some("7")
    );
    assert_eq!(
        idx.instrument_row("nifty25nov26f").unwrap().get("Token"),
        Some("1")
    );
    assert!(idx.instrument_row("MISSING").is_none());
    assert_eq!(tokens(idx.option_series("nifty", "NFO")), ["2", "3"]);
    let mut symbols = idx.option_symbols("nfo");
    symbols.sort();
    assert_eq!(symbols, ["BSXOPT", "NIFTY"]);
    assert!(idx.option_symbols("NSE").is_empty());
    assert!(idx.option_rows("MISSING").is_empty());
}

/// One entry per exchange, keyed by path, modification time and size: an unchanged file is not parsed again, a
/// changed one is, and the old entry is dropped.
#[tokio::test]
async fn the_row_cache_keeps_one_version_per_exchange() {
    let dir = tempfile::tempdir().unwrap();
    let path = write_master(dir.path(), "NFO", NFO_TEXT);
    let cache = RowCache::new();
    let first = cache.get("NFO", &Exchange::Nfo, &path).await.ok().unwrap();
    let again = cache.get("NFO", &Exchange::Nfo, &path).await.ok().unwrap();
    assert!(Arc::ptr_eq(&first, &again));
    assert_eq!(cache.parse_count(), 1);
    let later = SystemTime::now() + Duration::from_secs(3600);
    std::fs::File::options()
        .write(true)
        .open(&path)
        .unwrap()
        .set_modified(later)
        .unwrap();
    let changed = cache.get("NFO", &Exchange::Nfo, &path).await.ok().unwrap();
    assert!(!Arc::ptr_eq(&first, &changed));
    assert_eq!(cache.parse_count(), 2);
    let other = write_master(dir.path(), "BFO", NFO_TEXT);
    cache.get("BFO", &Exchange::Bfo, &other).await.ok().unwrap();
    assert_eq!(cache.len(), 2);
}

/// Where and how cached indexes were freed: (the cache's lock was held, the freeing thread).
type Freed = Arc<Mutex<Vec<(bool, std::thread::ThreadId)>>>;

/// A cache whose parsed indexes report their freeing into the returned list.
fn probed_cache() -> (Arc<RowCache>, Freed) {
    let cache = Arc::new(RowCache::new());
    let freed: Freed = Arc::default();
    let weak = Arc::downgrade(&cache);
    let seen = Arc::clone(&freed);
    cache.probe_drops(Arc::new(move || {
        let locked = weak.upgrade().is_some_and(|c| c.is_locked());
        seen.lock()
            .unwrap()
            .push((locked, std::thread::current().id()));
    }));
    (cache, freed)
}

/// A file replaced on disk: the old index (the cache held its last reference) is freed after the cache's lock is
/// released and on the blocking pool, never on the runtime's thread, where it would hold up the tasks (a stream
/// reader on a `current_thread` runtime) for as long as hundreds of thousands of rows take to free.
#[test]
fn a_replaced_index_is_freed_off_the_lock_and_off_the_runtime_thread() {
    let rt = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .unwrap();
    let dir = tempfile::tempdir().unwrap();
    let path = write_master(dir.path(), "NFO", NFO_TEXT);
    let (cache, freed) = probed_cache();
    let runtime_thread = std::thread::current().id();
    rt.block_on(async {
        // The caller drops its copy: the cache holds the only reference.
        drop(cache.get("NFO", &Exchange::Nfo, &path).await.ok().unwrap());
        let later = SystemTime::now() + Duration::from_secs(3600);
        std::fs::File::options()
            .write(true)
            .open(&path)
            .unwrap()
            .set_modified(later)
            .unwrap();
        let _new = cache.get("NFO", &Exchange::Nfo, &path).await.ok().unwrap();
        let deadline = std::time::Instant::now() + Duration::from_secs(5);
        while freed.lock().unwrap().is_empty() && std::time::Instant::now() < deadline {
            tokio::time::sleep(Duration::from_millis(1)).await;
        }
    });
    let freed = freed.lock().unwrap().clone();
    assert_eq!(freed.len(), 1, "the old index was not freed: {freed:?}");
    assert!(!freed[0].0, "freed while the cache's lock was held");
    assert_ne!(freed[0].1, runtime_thread, "freed on the runtime's thread");
}

/// A caller's reference that outlives the cache's entry (the file was replaced or saved again meanwhile) is the last
/// one: dropping it on a runtime's thread frees the index on the blocking pool, never on that thread (the promise of
/// `rows.rs`, for the derived reads, the sliced orders and the live chain alike).
#[test]
fn a_callers_last_reference_is_freed_off_the_runtime_thread() {
    let rt = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .unwrap();
    let dir = tempfile::tempdir().unwrap();
    let path = write_master(dir.path(), "NFO", NFO_TEXT);
    let (cache, freed) = probed_cache();
    let runtime_thread = std::thread::current().id();
    rt.block_on(async {
        let held = IndexRef::new(cache.get("NFO", &Exchange::Nfo, &path).await.ok().unwrap());
        let other = IndexRef::new(cache.get("NFO", &Exchange::Nfo, &path).await.ok().unwrap());
        // The cache lets go of its entry; the callers' references keep the index alive.
        cache.forget("NFO");
        drop(other);
        assert!(
            freed.lock().unwrap().is_empty(),
            "freed while a caller held it"
        );
        assert!(!held.rows().is_empty());
        drop(held);
        let deadline = std::time::Instant::now() + Duration::from_secs(5);
        while freed.lock().unwrap().is_empty() && std::time::Instant::now() < deadline {
            tokio::time::sleep(Duration::from_millis(1)).await;
        }
    });
    let freed = freed.lock().unwrap().clone();
    assert_eq!(freed.len(), 1, "the index was not freed: {freed:?}");
    assert!(!freed[0].0, "freed while the cache's lock was held");
    assert_ne!(freed[0].1, runtime_thread, "freed on the runtime's thread");
}

/// `forget` (run by a save on the blocking pool) frees the exchange's index after releasing the cache's lock, so a
/// caller of `get` never waits on the lock for the free.
#[tokio::test]
async fn a_forgotten_index_is_freed_off_the_lock() {
    let dir = tempfile::tempdir().unwrap();
    let path = write_master(dir.path(), "NFO", NFO_TEXT);
    let (cache, freed) = probed_cache();
    drop(cache.get("NFO", &Exchange::Nfo, &path).await.ok().unwrap());
    cache.forget("NFO");
    let freed = freed.lock().unwrap().clone();
    assert_eq!(freed.len(), 1, "the index was not freed: {freed:?}");
    assert!(!freed[0].0, "freed while the cache's lock was held");
    assert_eq!(cache.len(), 0);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn concurrent_first_calls_parse_once() {
    let dir = tempfile::tempdir().unwrap();
    let path = write_master(dir.path(), "NFO", &NFO_TEXT.repeat(2000));
    let cache = Arc::new(RowCache::new());
    // The first parse is held until every caller has joined it, so the callers overlap for certain.
    let hold = cache.hold_parses();
    let mut tasks = Vec::new();
    for _ in 0..8 {
        let cache = cache.clone();
        let path = path.clone();
        tasks.push(tokio::spawn(async move {
            cache.get("NFO", &Exchange::Nfo, &path).await.ok().unwrap()
        }));
    }
    let deadline = tokio::time::Instant::now() + Duration::from_secs(10);
    while cache.joined() < 8 {
        assert!(
            tokio::time::Instant::now() < deadline,
            "only {} callers joined",
            cache.joined()
        );
        tokio::time::sleep(Duration::from_millis(5)).await;
    }
    assert_eq!(
        cache.parse_count(),
        1,
        "one parse started for 8 waiting callers"
    );
    assert!(
        tasks.iter().all(|t| !t.is_finished()),
        "a caller finished while the parse was held"
    );
    hold.add_permits(1);
    let mut got = Vec::new();
    for t in tasks {
        got.push(t.await.unwrap());
    }
    assert!(got.iter().all(|idx| Arc::ptr_eq(idx, &got[0])));
    assert_eq!(cache.parse_count(), 1);
}

/// A failed parse reaches its caller and is not kept: the next call parses again.
#[tokio::test]
async fn a_failed_parse_is_not_kept() {
    let dir = tempfile::tempdir().unwrap();
    let path = write_master(dir.path(), "NFO", "A,B\n1,\x002\n");
    let cache = RowCache::new();
    for n in 1..=2 {
        match cache.get("NFO", &Exchange::Nfo, &path).await {
            Err(LoadError::Failed(e)) => assert!(e.is_response_parse(), "{e:?}"),
            other => panic!("{:?}", other.map(|_| ())),
        }
        assert_eq!(cache.parse_count(), n);
        assert_eq!(cache.len(), 0);
    }
    write_master(dir.path(), "NFO", NFO_TEXT);
    assert!(cache.get("NFO", &Exchange::Nfo, &path).await.is_ok());
}

#[tokio::test]
async fn a_missing_file_is_reported_as_missing() {
    let dir = tempfile::tempdir().unwrap();
    let cache = RowCache::new();
    assert!(matches!(
        cache
            .get("NFO", &Exchange::Nfo, &dir.path().join("NFO_symbols.txt"))
            .await,
        Err(LoadError::Missing)
    ));
    assert!(matches!(
        load_script_master(&dir.path().join("NFO_symbols.txt"), &Exchange::Nfo),
        Err(LoadError::Missing)
    ));
}

/// The row cache through the client: one parse per file version, a refreshed file parsed again; each client keeps
/// its own cache.
#[tokio::test]
async fn the_row_cache_through_the_client() {
    let srv = master_server(&http_date(utc_now())).await;
    let env = test_env();
    let folder = env.root().join("masters");
    let config = ClientConfig {
        instruments_dir: Some(folder.clone()),
        ..ClientConfig::default()
    };
    let client = client_in(env, &srv.base, config.clone());
    let first = client.script_index(&Exchange::Nse).await.unwrap();
    let second = client.script_index(&"nse".parse().unwrap()).await.unwrap();
    assert!(first.ptr_eq(&second));
    assert_eq!(
        first.instrument_row(" reliance-eq ").unwrap().get("Token"),
        Some("2885")
    );
    let path = folder.join("NSE_symbols.txt");
    let later = SystemTime::now() + Duration::from_secs(60);
    std::fs::File::options()
        .write(true)
        .open(&path)
        .unwrap()
        .set_modified(later)
        .unwrap();
    let third = client.script_index(&Exchange::Nse).await.unwrap();
    assert!(!first.ptr_eq(&third));
    assert_eq!(srv.count(), 1);

    let other = client_in(test_env(), &srv.base, config);
    let theirs = other.script_index(&Exchange::Nse).await.unwrap();
    assert!(!theirs.ptr_eq(&third), "each client keeps its own cache");
    assert_eq!(client.scripts().rows().parse_count(), 2);
    assert_eq!(other.scripts().rows().parse_count(), 1);
    let err = client
        .script_index(&Exchange::Unknown("X".to_owned()))
        .await
        .unwrap_err();
    assert!(matches!(err, Error::RequestValidation(_)));
}

// ----- close, the blocking-pool failures, the zip entry count -----

/// `close()` ends a download in flight (Go's `TestCloseEndsADownloadInFlight`): the server sends the head and part of
/// the body, then stalls; after `close()` the call returns the closed-client error promptly, the server sees the
/// connection end, nothing is saved (no temporary file either) and no task is left.
#[tokio::test]
async fn close_ends_a_download_in_flight() {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let base = loopback_url(&format!("http://{}", listener.local_addr().unwrap()));
    let (started_tx, started_rx) = tokio::sync::oneshot::channel();
    let (ended_tx, ended_rx) = tokio::sync::oneshot::channel();
    let server = tokio::spawn(async move {
        let (mut sock, _) = listener.accept().await.unwrap();
        let mut head = Vec::new();
        let mut buf = [0u8; 1024];
        while !head.windows(4).any(|w| w == b"\r\n\r\n") {
            let n = sock.read(&mut buf).await.unwrap();
            assert!(n > 0, "the client closed before sending its request");
            head.extend_from_slice(&buf[..n]);
        }
        sock.write_all(b"HTTP/1.1 200 OK\r\nContent-Length: 100000\r\n\r\nPK\x03\x04")
            .await
            .unwrap();
        let _ = started_tx.send(());
        // Stall: read until the client ends the connection.
        loop {
            match sock.read(&mut buf).await {
                Ok(0) | Err(_) => break,
                Ok(_) => {}
            }
        }
        let _ = ended_tx.send(());
    });
    let handle = tokio::runtime::Handle::current();
    let baseline = handle.metrics().num_alive_tasks();
    let env = test_env();
    let folder = env.root().join("masters");
    let client = client_in(
        env,
        &base,
        ClientConfig {
            instruments_dir: Some(folder.clone()),
            ..ClientConfig::default()
        },
    );
    let call = tokio::spawn({
        let client = client.clone();
        async move { client.download_instruments(Exchange::Nse, opts()).await }
    });
    tokio::time::timeout(Duration::from_secs(10), started_rx)
        .await
        .unwrap()
        .unwrap();
    client.close().await;
    let err = tokio::time::timeout(Duration::from_secs(2), call)
        .await
        .expect("the call did not end promptly after close()")
        .unwrap()
        .unwrap_err();
    assert!(err.is_configuration(), "{err:?}");
    assert_eq!(err.to_string(), "client is closed; create a new client");
    tokio::time::timeout(Duration::from_secs(2), ended_rx)
        .await
        .expect("the server never saw the connection end")
        .unwrap();
    server.await.unwrap();
    assert!(names(&folder).is_empty(), "{:?}", names(&folder));
    crate::testsupport::assert_no_task_leak(&handle, baseline).await;
}

/// A fetch that never answers, counting its calls.
struct Stalled(AtomicUsize);

impl super::download::Fetch for Stalled {
    fn fetch(
        &self,
        _: String,
        _: http::HeaderMap,
    ) -> futures_util::future::BoxFuture<
        'static,
        Result<crate::net::transport::RawResponse, crate::net::failure::TransportFailure>,
    > {
        self.0.fetch_add(1, Ordering::SeqCst);
        Box::pin(std::future::pending())
    }
}

/// A call queued on the download gate when `close()` happens sends nothing: only the call holding the gate had sent,
/// and both return the closed-client error.
#[tokio::test]
async fn a_call_waiting_on_the_gate_sends_nothing_after_close() {
    let env = test_env();
    let folder = env.root().join("masters");
    let client = client_in(
        env,
        "http://127.0.0.1:9",
        ClientConfig {
            instruments_dir: Some(folder.clone()),
            ..ClientConfig::default()
        },
    );
    let fetch = Arc::new(Stalled(AtomicUsize::new(0)));
    client.scripts().set_fetch(fetch.clone());
    let first = tokio::spawn({
        let client = client.clone();
        async move { client.download_instruments(Exchange::Nse, opts()).await }
    });
    let deadline = tokio::time::Instant::now() + Duration::from_secs(10);
    while fetch.0.load(Ordering::SeqCst) == 0 {
        assert!(tokio::time::Instant::now() < deadline);
        tokio::time::sleep(Duration::from_millis(5)).await;
    }
    let second = tokio::spawn({
        let client = client.clone();
        async move { client.download_instruments(Exchange::Nse, opts()).await }
    });
    // Wait until the second call holds the gate's handle (the map, the first call and the second): it is past its
    // freshness check and waiting for the gate.
    let target = folder.join("NSE_symbols.txt");
    while client.scripts().gate_users(&target) < 3 {
        assert!(
            tokio::time::Instant::now() < deadline,
            "the second call never reached the gate"
        );
        tokio::time::sleep(Duration::from_millis(1)).await;
    }
    client.close().await;
    for call in [first, second] {
        let err = tokio::time::timeout(Duration::from_secs(2), call)
            .await
            .expect("a call did not end promptly after close()")
            .unwrap()
            .unwrap_err();
        assert_eq!(err.to_string(), "client is closed; create a new client");
    }
    assert_eq!(
        fetch.0.load(Ordering::SeqCst),
        1,
        "the queued call sent after close()"
    );
}

/// A panic in blocking-pool work is reported as an SDK bug, not as a runtime shutting down.
#[tokio::test]
async fn a_panic_on_the_blocking_pool_is_reported_as_a_bug() {
    let err = super::blocking(|| -> usize { panic!("injected") })
        .await
        .unwrap_err();
    assert!(matches!(err, Error::TradeSmart(_)), "{err:?}");
    let text = err.to_string();
    assert!(text.contains("panicked") && text.contains("bug"), "{text}");
    assert!(!text.contains("shutting down"), "{text}");
}

/// Sets the entry counts of a zip's end-of-central-directory record.
fn with_entry_count(mut zip: Vec<u8>, count: u16) -> Vec<u8> {
    let eocd = zip.windows(4).rposition(|w| w == b"PK\x05\x06").unwrap();
    zip[eocd + 8..eocd + 10].copy_from_slice(&count.to_le_bytes());
    zip[eocd + 10..eocd + 12].copy_from_slice(&count.to_le_bytes());
    zip
}

/// A zip of `n` members, the last one the NSE file.
fn zip_with_members(n: usize) -> Vec<u8> {
    let fillers: Vec<String> = (0..n - 1).map(|i| format!("f{i}.md")).collect();
    let mut members: Vec<(&str, &[u8])> = fillers
        .iter()
        .map(|name| (name.as_str(), &b"x"[..]))
        .collect();
    members.push(("NSE_symbols.txt", NSE_TEXT.as_bytes()));
    zip_of(&members)
}

/// Writes `value` (little-endian) at `at` bytes into the last end-of-central-directory record of `zip`.
fn patch_end_record(mut zip: Vec<u8>, at: usize, value: &[u8]) -> Vec<u8> {
    let eocd = zip.windows(4).rposition(|w| w == b"PK\x05\x06").unwrap();
    zip[eocd + at..eocd + at + value.len()].copy_from_slice(value);
    zip
}

/// The central-directory headers of the whole body are counted before the zip is opened, whatever its end records
/// say: more than 256 is refused (a hostile body cannot make the zip reader load millions of directory entries);
/// 256 is accepted. Each disguise below would pass a check of one end record.
#[tokio::test]
async fn a_zip_with_too_many_entries_is_refused_before_it_is_opened() {
    let hostile = zip_with_members(300);
    // A decoy one-member zip after the hostile one: the last end record says 1.
    let mut decoy = hostile.clone();
    decoy.extend_from_slice(&zip_one("NSE_symbols.txt", NSE_TEXT));
    // The end record more than 64 KiB from the end of the body.
    let mut far = hostile.clone();
    far.extend_from_slice(&vec![0u8; 70 * 1024]);
    // This-disk count (offset 8) 300, total (offset 10) 1.
    let split = patch_end_record(hostile.clone(), 10, &1u16.to_le_bytes());
    // Counts 1, but the directory offset 0xFFFFFFFF sends the reader to the Zip64 record.
    let zip64_by_offset = patch_end_record(
        patch_end_record(hostile.clone(), 8, &[1, 0, 1, 0]),
        16,
        &u32::MAX.to_le_bytes(),
    );
    // Declares 60000 entries but holds one: the zip reader refuses it (it never loads more entries than exist).
    let lying = with_entry_count(zip_one("NSE_symbols.txt", NSE_TEXT), 60_000);
    let refused = "script master zip holds more than 256 entries; nothing was saved";
    let not_a_zip = "script master response is not a valid zip file";
    for (name, body, want) in [
        ("256", zip_with_members(256), None),
        ("257", zip_with_members(257), Some(refused)),
        ("decoy", decoy, Some(refused)),
        ("far", far, Some(refused)),
        ("split", split, Some(refused)),
        ("zip64 by offset", zip64_by_offset, Some(refused)),
        ("lying", lying, Some(not_a_zip)),
    ] {
        let reply = body.clone();
        let srv = Server::start(move |_, _| Some(response("200 OK", &[], &reply))).await;
        let env = test_env();
        let folder = env.root().join("masters");
        let client = client_in(
            env,
            &srv.base,
            ClientConfig {
                instruments_dir: Some(folder.clone()),
                ..ClientConfig::default()
            },
        );
        let result = client.download_instruments(Exchange::Nse, opts()).await;
        match want {
            None => assert_eq!(
                std::fs::read_to_string(result.unwrap()).unwrap(),
                NSE_TEXT,
                "{name}"
            ),
            Some(message) => {
                let err = result.unwrap_err();
                let Error::ResponseParse(parse) = &err else {
                    panic!("{name}: {err:?}")
                };
                assert_eq!(parse.message, message, "{name}");
                assert_eq!(parse.http_status, Some(200), "{name}");
                assert!(names(&folder).is_empty(), "{name}");
            }
        }
    }
}

/// The central-directory headers in a body: every `PK\x01\x02` signature, counted up to the first one past
/// `stop_after`.
#[test]
fn central_headers_are_counted_in_the_whole_body() {
    use super::download::central_headers;
    assert_eq!(
        central_headers(&zip_one("NSE_symbols.txt", NSE_TEXT), 256),
        1
    );
    assert_eq!(central_headers(&zip_with_members(300), 1000), 300);
    assert_eq!(
        central_headers(&zip_with_members(300), 256),
        257,
        "stops at the first past the cap"
    );
    assert_eq!(central_headers(b"PK\x01\x02PK\x01\x02xxPK\x01", 10), 2);
    assert_eq!(central_headers(b"PK\x01\x02", 0), 1);
    assert_eq!(central_headers(b"", 10), 0);
    assert_eq!(central_headers(b"PK\x01", 10), 0);
}

/// A save whose final check fails (the client was closed) is abandoned before its rename: the saved copy stays as it
/// was and no temporary file is left.
#[test]
fn a_save_abandoned_before_its_rename_keeps_the_saved_copy() {
    let dir = tempfile::tempdir().unwrap();
    let target = dir.path().join("NSE_symbols.txt");
    std::fs::write(&target, "old\n").unwrap();
    let closed = || {
        Err(Error::configuration(
            "client is closed; create a new client",
        ))
    };
    let err = write_atomic(
        &target,
        |file| {
            use std::io::Write;
            file.write_all(b"new\n").map_err(FillError::Write)
        },
        None,
        Some(&closed),
    )
    .unwrap_err();
    assert_eq!(err.to_string(), "client is closed; create a new client");
    assert_eq!(std::fs::read_to_string(&target).unwrap(), "old\n");
    assert_eq!(names(dir.path()), vec!["NSE_symbols.txt"]);
}
