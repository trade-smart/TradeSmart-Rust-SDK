//! `script_master_freshness.json`: `download_instruments(NSE)` with the cached file in a given state, the clock pinned
//! and the download answered in memory (contract §8.2); plus the sidecar stamp, the daily refresh and a check record
//! that cannot be written.

use super::skips;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::SystemTime;

use bytes::Bytes;
use chrono::{DateTime, TimeZone, Utc};
use futures_util::future::BoxFuture;
use http::HeaderMap;
use http::header::{IF_MODIFIED_SINCE, LAST_MODIFIED};

use crate::client::AsyncTradeSmart;
use crate::config::ClientConfig;
use crate::core::retry::FailureKind;
use crate::instruments::DownloadInstrumentsOptions;
use crate::instruments::download::Fetch;
use crate::instruments::freshness::{check_stamp_text, last_refresh, parse_check_stamp};
use crate::models::Exchange;
use crate::net::failure::TransportFailure;
use crate::net::pool::Phase;
use crate::net::transport::RawResponse;
use crate::raw::{RawObject, RawValue};
use crate::testsupport::memory_transport::MemoryTransport;
use crate::testsupport::script_master::{write_cached, zip_of};
use crate::testsupport::{capture_logs, load_vectors, logged, object, test_env};
use crate::{ClientOptions, Error};

/// The string at `key`; `None` when it is null or missing.
fn text<'a>(obj: &'a RawObject, key: &str) -> Option<&'a str> {
    match obj.get(key) {
        Some(RawValue::String(s)) => Some(s),
        _ => None,
    }
}

/// An RFC 3339 time of a vector.
fn instant(text: &str) -> DateTime<Utc> {
    DateTime::parse_from_rfc3339(text)
        .unwrap_or_else(|e| panic!("{text}: {e}"))
        .to_utc()
}

/// A client in an isolated environment whose script-master folder is `dir`.
fn script_client(dir: &Path) -> AsyncTradeSmart {
    let config = ClientConfig {
        instruments_dir: Some(dir.to_path_buf()),
        ..ClientConfig::default()
    };
    AsyncTradeSmart::with_deps(
        "T1",
        ClientOptions::default().config(config).access_token("tok"),
        MemoryTransport::new(),
        Arc::new(test_env()),
    )
    .unwrap()
}

/// Answers downloads with a vector's responses in turn, recording each request's `If-Modified-Since`.
struct VectorFetch {
    target: PathBuf,
    replies: Vec<RawValue>,
    seen: Mutex<Vec<Option<String>>>,
}

impl Fetch for VectorFetch {
    fn fetch(
        &self,
        url: String,
        headers: HeaderMap,
    ) -> BoxFuture<'static, Result<RawResponse, TransportFailure>> {
        assert_eq!(url, "https://v2api.tradesmartonline.in/NSE_symbols.txt.zip");
        let n = {
            let mut seen = self.seen.lock().unwrap();
            seen.push(
                headers
                    .get(IF_MODIFIED_SINCE)
                    .map(|v| v.to_str().unwrap().to_owned()),
            );
            seen.len() - 1
        };
        let reply = object(
            self.replies
                .get(n)
                .unwrap_or_else(|| panic!("request {} has no scripted response", n + 1)),
        )
        .clone();
        if matches!(reply.get("delete_file"), Some(RawValue::Bool(true))) {
            std::fs::remove_file(&self.target).unwrap();
        }
        let result = match text(&reply, "failure") {
            Some("connect_error") => Err(TransportFailure::new(
                FailureKind::ConnectError,
                Phase::Connect,
            )),
            Some("read_timeout") => Err(TransportFailure::new(
                FailureKind::ReadTimeout,
                Phase::AfterHandOff,
            )),
            Some(other) => panic!("failure {other}"),
            None => {
                let Some(RawValue::Number(status)) = reply.get("status") else {
                    panic!("no status")
                };
                let status: u16 = status.as_str().parse().unwrap();
                let mut headers = HeaderMap::new();
                if let Some(lm) = text(&reply, "last_modified") {
                    headers.insert(LAST_MODIFIED, lm.parse().unwrap());
                }
                let body = if status == 200 {
                    Bytes::from(zip_of(&[(
                        "NSE_symbols.txt",
                        b"Exchange,Token\nNSE,downloaded\n",
                    )]))
                } else {
                    Bytes::new()
                };
                Ok(RawResponse {
                    status,
                    headers,
                    body,
                })
            }
        };
        Box::pin(async move { result })
    }
}

#[tokio::test]
async fn every_case() {
    let file = load_vectors("script_master_freshness.json");
    assert_eq!(file.cases.len(), 22, "the vector file's case count");
    let mut ran = 0;
    for case in &file.cases {
        skips::ran("script_master_freshness.json", &case.name);
        let input = object(&case.input);
        let expected = object(&case.expected);
        let dir = tempfile::tempdir().unwrap();
        let target = dir.path().join("NSE_symbols.txt");
        if let Some(mtime) = text(input, "file_mtime") {
            write_cached(
                &target,
                "Exchange,Token\nNSE,cached\n",
                SystemTime::from(instant(mtime)),
            );
        }
        if let Some(checked) = text(input, "checked") {
            std::fs::write(dir.path().join("NSE_symbols.txt.checked"), checked).unwrap();
        }
        let client = script_client(dir.path());
        let Some(RawValue::Array(replies)) = input.get("responses") else {
            panic!("{}: no responses", case.name)
        };
        let fetch = Arc::new(VectorFetch {
            target: target.clone(),
            replies: replies.clone(),
            seen: Mutex::new(Vec::new()),
        });
        client.scripts().set_fetch(fetch.clone());
        let now = instant(text(input, "now").unwrap());
        client.scripts().set_clock(Arc::new(move || now));
        let force = matches!(input.get("force"), Some(RawValue::Bool(true)));

        let (logs, guard) = capture_logs();
        let result = client
            .download_instruments(
                Exchange::Nse,
                DownloadInstrumentsOptions::default().force(force),
            )
            .await;
        drop(guard);

        let Some(RawValue::Array(want_requests)) = expected.get("requests") else {
            panic!("{}: no requests", case.name)
        };
        let want: Vec<Option<String>> = want_requests
            .iter()
            .map(|r| text(object(r), "if_modified_since").map(str::to_owned))
            .collect();
        assert_eq!(*fetch.seen.lock().unwrap(), want, "{}: requests", case.name);

        if let Some(want_error) = text(expected, "error") {
            let err: Error = result
                .err()
                .unwrap_or_else(|| panic!("{}: no error", case.name));
            assert_eq!(err.contract_name(), want_error, "{}: {err}", case.name);
        } else {
            let path = result.unwrap_or_else(|e| panic!("{}: {e}", case.name));
            assert_eq!(path, target, "{}", case.name);
            let content = std::fs::read_to_string(&target).unwrap();
            let want_content = match text(expected, "file") {
                Some("downloaded") => "Exchange,Token\nNSE,downloaded\n",
                _ => "Exchange,Token\nNSE,cached\n",
            };
            assert_eq!(content, want_content, "{}", case.name);
            let mtime =
                DateTime::<Utc>::from(std::fs::metadata(&target).unwrap().modified().unwrap());
            assert_eq!(
                mtime,
                instant(text(expected, "file_mtime").unwrap()),
                "{}: file time",
                case.name
            );
        }
        let sidecar = std::fs::read_to_string(dir.path().join("NSE_symbols.txt.checked")).ok();
        match text(expected, "checked") {
            Some(want) => assert_eq!(sidecar.as_deref(), Some(want), "{}: sidecar", case.name),
            None => assert_eq!(
                sidecar.as_deref(),
                text(input, "checked"),
                "{}: no sidecar is written",
                case.name
            ),
        }
        let Some(RawValue::Number(warnings)) = expected.get("warnings") else {
            panic!("{}: no warnings", case.name)
        };
        let text_logs = logs.text();
        let got = logged(&text_logs, "WARN", "tradesmart.instruments");
        assert_eq!(
            got.len(),
            warnings.as_str().parse::<usize>().unwrap(),
            "{}: warnings {got:?}",
            case.name
        );
        for line in got {
            assert!(
                line.starts_with("using the cached script master; re-check failed: "),
                "{}: {line}",
                case.name
            );
        }
        assert_eq!(
            text_logs.matches(" WARN ").count(),
            warnings.as_str().parse::<usize>().unwrap(),
            "{}: no WARNING elsewhere",
            case.name
        );
        ran += 1;
    }
    assert_eq!(ran, 22);
    skips::finish("script_master_freshness.json");
}

/// The sidecar stamp keeps microseconds as Python's `isoformat` does; reading it accepts the ISO 8601 forms with a
/// zone only.
#[test]
fn check_stamp() {
    let at = Utc.with_ymd_and_hms(2026, 11, 10, 4, 30, 0).unwrap()
        + chrono::TimeDelta::nanoseconds(123_456_789);
    assert_eq!(check_stamp_text(at), "2026-11-10T04:30:00.123456+00:00");
    let whole = Utc.with_ymd_and_hms(2026, 11, 10, 4, 30, 0).unwrap();
    assert_eq!(check_stamp_text(whole), "2026-11-10T04:30:00+00:00");
    for good in [
        "2026-11-10T04:30:00+00:00",
        "2026-11-10T04:30:00Z",
        "2026-11-10 10:00:00+05:30",
        "2026-11-10T10:00+05:30",
        " 2026-11-10T04:30:00.000+00:00\n",
        "2026-11-10T10:00:00+0530",
        "2026-11-09T23:00:00-05:30",
        "2026-11-10T04:30:00z",
        "2026-11-10T04:30:00+00",
    ] {
        assert_eq!(parse_check_stamp(good.as_bytes()), Some(whole), "{good:?}");
    }
    assert_eq!(
        parse_check_stamp(b"2026-11-10T04:30:00.5+00:00"),
        Some(whole + chrono::TimeDelta::milliseconds(500))
    );
    for bad in [
        "",
        "yesterday",
        "2026-11-10T04:25:00",
        "2026-13-10T04:30:00+00:00",
        "2026-02-30T04:30:00+00:00",
        "2026-11-10T24:00:00+00:00",
        "2026-11-10T04:30:00+24:00",
        "2026-11-10T04:30:00+00:60",
        "2026-11-10T04:30:00+00:00 x",
        "2026-11-10T04:30:00\u{e9}+00:00",
        "2026-11-10T04:30:00.+00:00",
        "2026-11-10T04:30:00.1234567890+00:00",
        "2026-11-10X04:30:00+00:00",
    ] {
        assert_eq!(parse_check_stamp(bad.as_bytes()), None, "{bad:?}");
    }
}

/// The last daily refresh: today's refresh time in IST, or yesterday's before it.
#[test]
fn last_daily_refresh() {
    for (now, want) in [
        ("2026-11-10T10:00:00+05:30", "2026-11-10T07:00:00+05:30"),
        ("2026-11-10T07:00:00+05:30", "2026-11-10T07:00:00+05:30"),
        ("2026-11-10T06:59:59+05:30", "2026-11-09T07:00:00+05:30"),
        ("2026-11-10T00:30:00Z", "2026-11-09T07:00:00+05:30"),
        ("2026-11-09T20:00:00Z", "2026-11-09T07:00:00+05:30"),
    ] {
        assert_eq!(last_refresh(instant(now), "07:00"), instant(want), "{now}");
    }
    assert_eq!(
        last_refresh(instant("2026-11-10T23:59:00+05:30"), "23:30"),
        instant("2026-11-10T23:30:00+05:30")
    );
}

/// A failure to record the check never fails the call (one DEBUG line, after the not-modified one): the sidecar's
/// path is a folder.
#[tokio::test]
async fn a_check_that_cannot_be_recorded_is_debug_only() {
    struct NotModified;
    impl Fetch for NotModified {
        fn fetch(
            &self,
            _: String,
            _: HeaderMap,
        ) -> BoxFuture<'static, Result<RawResponse, TransportFailure>> {
            Box::pin(async {
                Ok(RawResponse {
                    status: 304,
                    headers: HeaderMap::new(),
                    body: Bytes::new(),
                })
            })
        }
    }
    let dir = tempfile::tempdir().unwrap();
    let target = dir.path().join("NSE_symbols.txt");
    write_cached(
        &target,
        "Exchange,Token\nNSE,cached\n",
        SystemTime::now() - std::time::Duration::from_secs(72 * 3600),
    );
    std::fs::create_dir(dir.path().join("NSE_symbols.txt.checked")).unwrap();
    let client = script_client(dir.path());
    client.scripts().set_fetch(Arc::new(NotModified));
    let (logs, guard) = capture_logs();
    let path = client
        .download_instruments(Exchange::Nse, DownloadInstrumentsOptions::default())
        .await
        .unwrap();
    drop(guard);
    assert_eq!(path, target);
    let debug = logged(&logs.text(), "DEBUG", "tradesmart.instruments");
    assert_eq!(
        debug,
        vec![
            "script master NSE_symbols.txt not modified; the saved file is kept".to_owned(),
            "Could not record the check time of NSE_symbols.txt".to_owned()
        ]
    );
}
