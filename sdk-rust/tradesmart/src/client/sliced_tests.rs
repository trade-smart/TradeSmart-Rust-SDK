//! `place_sliced_order` (contract §5.7) over the in-memory transport, with the script master answered in memory: the
//! script master and `GetSecurityInfo` resolve the contract, then the slices go out one after another as ordinary
//! `PlaceOrder` calls, never retried, and the run stops at the first failure. A dropped call stops
//! further slices and logs the interrupted summary.

use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::Duration;

use bytes::Bytes;
use futures_util::FutureExt;
use futures_util::future::BoxFuture;
use http::HeaderMap;
use tokio::sync::Notify;

use super::{AsyncTradeSmart, ClientOptions, PlaceSlicedOrderParams, SlicedOrderResult};
use crate::config::{ClientConfig, RateLimitMode};
use crate::core::request_names::RateGroup;
use crate::error::Error;
use crate::instruments::download::Fetch;
use crate::models::{Exchange, OrderType, Product, TransactionType};
use crate::net::failure::TransportFailure;
use crate::net::transport::RawResponse;
use crate::price::Price;
use crate::raw::RawValue;
use crate::testsupport::memory_transport::{MemReply, MemoryTransport};
use crate::testsupport::script_master::zip_of;
use crate::testsupport::{capture_logs, logged, object, spec_path, string, test_env};

/// The synthetic NFO script master: a future of lot 65 and an option without a lot size.
const NFO_TEXT: &str = "Exchange,Token,LotSize,Symbol,TradingSymbol,Instrument,TickSize,\n\
                        NFO,35001,65,TESTIDX,TESTIDX26DECFUT,FUTIDX,0.10,\n\
                        NFO,35002,,TESTIDX,TESTIDX26DEC100CE,OPTIDX,0.05,\n";

const ORDERS: &str = "tradesmart.orders";

/// Answers every script-master download with the synthetic NFO zip, counting the downloads.
struct ZipFetch(AtomicUsize);

impl Fetch for ZipFetch {
    fn fetch(
        &self,
        _: String,
        _: HeaderMap,
    ) -> BoxFuture<'static, Result<RawResponse, TransportFailure>> {
        self.0.fetch_add(1, Ordering::SeqCst);
        let body = zip_of(&[("NFO_symbols.txt", NFO_TEXT.as_bytes())]);
        Box::pin(async move {
            Ok(RawResponse {
                status: 200,
                headers: HeaderMap::new(),
                body: Bytes::from(body),
            })
        })
    }
}

/// A `GetSecurityInfo` answer with the raw JSON values `ls` and `frzqty` (for example `"65"`, `""` or `"abc"`).
fn info(ls: &str, frzqty: &str) -> String {
    format!(
        r#"{{"stat":"Ok","exch":"NFO","tsym":"TESTIDX26DECFUT","token":"35001","ls":{ls},"frzqty":{frzqty}}}"#
    )
}

fn good_info() -> String {
    info(r#""65""#, r#""1801""#)
}

fn place_ok(id: &str) -> MemReply {
    MemReply::ok(&format!(r#"{{"stat":"Ok","norenordno":"{id}"}}"#))
}

struct Setup {
    client: AsyncTradeSmart,
    transport: Arc<MemoryTransport>,
    fetch: Arc<ZipFetch>,
}

/// A client whose `GetSecurityInfo` answers `info` and whose `PlaceOrder`s answer `places` in turn.
fn setup(info: &str, change: impl FnOnce(&mut ClientConfig), places: Vec<MemReply>) -> Setup {
    let mut config = ClientConfig {
        base_url: "http://127.0.0.1:1/api".to_owned(),
        ..ClientConfig::default()
    };
    change(&mut config);
    let transport = MemoryTransport::new();
    transport.script([MemReply::ok(info)]);
    transport.script(places);
    let options = ClientOptions::default()
        .config(config)
        .access_token("synthetic-token-0001");
    let client =
        AsyncTradeSmart::with_deps("SYNTH01", options, transport.clone(), Arc::new(test_env()))
            .unwrap();
    let fetch = Arc::new(ZipFetch(AtomicUsize::new(0)));
    client.scripts().set_fetch(fetch.clone());
    Setup {
        client,
        transport,
        fetch,
    }
}

/// A valid sliced LIMIT buy of `quantity` units of the synthetic future (the symbol in another case, padded).
fn buy(quantity: i64) -> PlaceSlicedOrderParams {
    PlaceSlicedOrderParams::new(
        Exchange::Nfo,
        "testidx26decfut ",
        quantity,
        TransactionType::Buy,
        Product::Nrml,
        OrderType::Limit,
    )
    .price(Price::text("20000.10"))
    .tag("sliced-test-1")
}

/// The `"key":"value"` text of `key` in a `jData=` body.
fn field<'a>(body: &'a str, key: &str) -> Option<&'a str> {
    let marker = format!(r#""{key}":""#);
    let start = body.find(&marker)? + marker.len();
    let len = body[start..].find('"')?;
    Some(&body[start..start + len])
}

/// Every request as `<Endpoint>` (`GetSecurityInfo <token>`, `PlaceOrder <qty>`).
fn requests(t: &MemoryTransport) -> Vec<String> {
    t.requests()
        .iter()
        .map(|r| {
            let endpoint = r.url.rsplit('/').next().unwrap().to_owned();
            let detail = match endpoint.as_str() {
                "PlaceOrder" => field(&r.body, "qty"),
                "GetSecurityInfo" => field(&r.body, "token"),
                _ => None,
            };
            match detail {
                Some(d) => format!("{endpoint} {d}"),
                None => endpoint,
            }
        })
        .collect()
}

fn places(t: &MemoryTransport) -> usize {
    requests(t)
        .iter()
        .filter(|r| r.starts_with("PlaceOrder"))
        .count()
}

/// Checks every field of `r` but `error`.
fn want_result(r: &SlicedOrderResult, requested: i64, plan: &[i64], ids: &[&str], complete: bool) {
    let placed: i64 = plan.iter().take(ids.len()).sum();
    assert_eq!(r.requested_quantity, requested, "{r:?}");
    assert_eq!(r.slice_quantities, plan, "{r:?}");
    assert_eq!(r.order_ids, ids, "{r:?}");
    assert_eq!(r.placed_quantity, placed, "{r:?}");
    assert_eq!(r.unsent_quantity, requested - placed, "{r:?}");
    assert_eq!(r.complete, complete, "{r:?}");
}

/// Notified at the `n`-th hand-off (the first is `GetSecurityInfo`).
fn at_hand_off(t: &MemoryTransport, n: usize) -> Arc<Notify> {
    let notify = Arc::new(Notify::new());
    let fire = notify.clone();
    let seen = AtomicUsize::new(0);
    t.on_hand_off(move || {
        if seen.fetch_add(1, Ordering::SeqCst) + 1 == n {
            fire.notify_one();
        }
    });
    notify
}

#[tokio::test]
async fn three_slices_go_out_in_order() {
    let (logs, _guard) = capture_logs();
    let s = setup(
        &good_info(),
        |_| {},
        vec![place_ok("1001"), place_ok("1002"), place_ok("1003")],
    );
    let r = s.client.place_sliced_order(buy(3965)).await.unwrap();
    want_result(
        &r,
        3965,
        &[1755, 1755, 455],
        &["1001", "1002", "1003"],
        true,
    );
    assert!(r.error.is_none());
    assert_eq!(
        requests(&s.transport),
        [
            "GetSecurityInfo 35001",
            "PlaceOrder 1755",
            "PlaceOrder 1755",
            "PlaceOrder 455"
        ]
    );
    assert_eq!(s.fetch.0.load(Ordering::SeqCst), 1);
    let text = logs.text();
    let info = logged(&text, "INFO", ORDERS);
    assert_eq!(info.len(), 4, "{info:?}");
    assert!(info[0].starts_with("PlaceOrder accepted order_id=1001 in "));
    assert_eq!(
        info[3],
        "place_sliced_order complete: 3/3 slices placed, quantity 3965 placed, 0 unsent"
    );
    assert!(logged(&text, "WARN", ORDERS).is_empty());
}

/// Every `place_order` argument but the quantity goes out unchanged on every slice.
#[tokio::test]
async fn every_slice_sends_the_same_arguments() {
    let s = setup(&good_info(), |_| {}, vec![place_ok("1"), place_ok("2")]);
    let params = buy(1820).disclosed_quantity(65).algo_id("algo-7");
    let r = s.client.place_sliced_order(params).await.unwrap();
    want_result(&r, 1820, &[1755, 65], &["1", "2"], true);
    let bodies: Vec<String> = s
        .transport
        .requests()
        .into_iter()
        .filter(|r| r.url.ends_with("/PlaceOrder"))
        .map(|r| r.body)
        .collect();
    assert_eq!(bodies.len(), 2);
    for (body, qty) in bodies.iter().zip(["1755", "65"]) {
        assert_eq!(field(body, "qty"), Some(qty));
        assert_eq!(field(body, "tsym"), Some("testidx26decfut "));
        assert_eq!(field(body, "prc"), Some("20000.10"));
        assert_eq!(field(body, "dscqty"), Some("65"));
        assert_eq!(field(body, "remarks"), Some("sliced-test-1"));
        assert_eq!(field(body, "algo_id"), Some("algo-7"));
        assert_eq!(field(body, "exch"), Some("NFO"));
    }
    let same = |b: &str| b.replacen(r#""qty":"1755""#, r#""qty":"65""#, 1);
    assert_eq!(same(&bodies[0]), bodies[1]);
}

/// A rejected second slice stops the run: one placed, one rejected, one never sent; the rejection is in the result.
#[tokio::test]
async fn a_rejected_slice_stops_the_run() {
    let (logs, _guard) = capture_logs();
    let s = setup(
        &good_info(),
        |_| {},
        vec![
            place_ok("1001"),
            MemReply::ok(r#"{"stat":"Not_Ok","emsg":"RMS: margin exceeds"}"#),
            place_ok("1003"),
        ],
    );
    let r = s.client.place_sliced_order(buy(3965)).await.unwrap();
    want_result(&r, 3965, &[1755, 1755, 455], &["1001"], false);
    let err = r.error.as_ref().unwrap();
    assert_eq!(err.contract_name(), "OrderRejectedError", "{err:?}");
    assert_eq!(
        requests(&s.transport),
        [
            "GetSecurityInfo 35001",
            "PlaceOrder 1755",
            "PlaceOrder 1755"
        ]
    );
    assert_eq!(
        logged(&logs.text(), "WARN", ORDERS),
        [
            "place_sliced_order stopped (OrderRejectedError): 1/3 slices placed, quantity 1755 placed, 2210 unsent"
        ]
    );
}

/// A price-band refusal of a slice is a `PriceBand` error (also an order rejection) in the result.
#[tokio::test]
async fn a_price_band_refusal_is_recorded() {
    let s = setup(
        &good_info(),
        |_| {},
        vec![
            place_ok("1001"),
            MemReply::ok(r#"{"stat":"Not_Ok","emsg":"Order price is outside the LPP RANGE"}"#),
        ],
    );
    let r = s.client.place_sliced_order(buy(3965)).await.unwrap();
    want_result(&r, 3965, &[1755, 1755, 455], &["1001"], false);
    let err = r.error.as_ref().unwrap();
    assert!(err.is_price_band() && err.is_order_rejected(), "{err:?}");
    assert_eq!(places(&s.transport), 2);
}

/// An unknown outcome on a slice stops the run and returns the `OrderStatusUnknown` error with the partial result;
/// the slice is never resent.
#[tokio::test]
async fn an_unknown_slice_carries_the_partial_result() {
    let (logs, _guard) = capture_logs();
    let s = setup(
        &good_info(),
        |_| {},
        vec![
            place_ok("1001"),
            MemReply::status(503, "<html>unavailable</html>"),
            place_ok("1003"),
        ],
    );
    let err = s.client.place_sliced_order(buy(3965)).await.unwrap_err();
    let Error::OrderStatusUnknown(unknown) = &err else {
        panic!("{err:?}, want OrderStatusUnknown");
    };
    assert_eq!(unknown.endpoint, "PlaceOrder");
    assert_eq!(unknown.http_status, Some(503));
    let partial = unknown.sliced_result.as_ref().expect("the partial result");
    want_result(partial, 3965, &[1755, 1755, 455], &["1001"], false);
    assert!(partial.error.is_none());
    let text = err.to_string();
    for want in [
        "slice 2 of 3 has an unknown outcome",
        "1 slice(s) placed",
        "check orders()",
    ] {
        assert!(text.contains(want), "{text:?} does not say {want:?}");
    }
    assert_eq!(
        requests(&s.transport),
        [
            "GetSecurityInfo 35001",
            "PlaceOrder 1755",
            "PlaceOrder 1755"
        ]
    );
    let warnings = logged(&logs.text(), "WARN", ORDERS);
    assert!(
        warnings.contains(
            &"place_sliced_order unknown: 1/3 slices placed, quantity 1755 placed, 2210 unsent"
                .to_owned()
        ),
        "{warnings:?}"
    );
}

/// Dropped between slices (slice 2 waits in the rate limiter: one order a second): no further slice is sent, nothing
/// is unknown, and the interrupted summary is logged with the slices placed so far.
#[tokio::test]
async fn a_drop_between_slices_stops_further_slices() {
    let (logs, _guard) = capture_logs();
    let s = setup(
        &good_info(),
        |c| c.order_rate_limit_per_second = 1,
        vec![place_ok("1001"), place_ok("1002"), place_ok("1003")],
    );
    let first_sent = at_hand_off(&s.transport, 2);
    tokio::select! {
        r = s.client.place_sliced_order(buy(3965)) => panic!("the call finished: {r:?}"),
        () = first_sent.notified() => {}
    }
    // The call future is dropped: it was waiting for the rate limiter after the first slice was accepted.
    tokio::time::sleep(Duration::from_millis(1200)).await;
    assert_eq!(
        requests(&s.transport),
        ["GetSecurityInfo 35001", "PlaceOrder 1755"]
    );
    let text = logs.text();
    let info = logged(&text, "INFO", ORDERS);
    assert_eq!(info.len(), 1, "{info:?}");
    assert!(info[0].starts_with("PlaceOrder accepted order_id=1001 in "));
    assert_eq!(
        logged(&text, "WARN", ORDERS),
        [
            "place_sliced_order interrupted (dropped): 1/3 slices placed, quantity 1755 placed, 2210 unsent"
        ]
    );
}

/// Dropped while a slice is at the server: that slice's outcome is unknown (logged by the order call), the summary
/// says the call was interrupted, and nothing more is sent.
#[tokio::test]
async fn a_drop_while_a_slice_is_at_the_server() {
    let (logs, _guard) = capture_logs();
    let s = setup(
        &good_info(),
        |_| {},
        vec![place_ok("1001"), MemReply::Hold, place_ok("1003")],
    );
    let second_sent = at_hand_off(&s.transport, 3);
    tokio::select! {
        r = s.client.place_sliced_order(buy(3965)) => panic!("the call finished: {r:?}"),
        () = second_sent.notified() => {}
    }
    assert_eq!(places(&s.transport), 2);
    let text = logs.text();
    let warnings = logged(&text, "WARN", ORDERS);
    assert!(
        warnings
            .iter()
            .any(|w| w.starts_with("PlaceOrder: outcome unknown - check orders()")),
        "{warnings:?}"
    );
    assert!(
        warnings.contains(
            &"place_sliced_order interrupted (dropped): 1/3 slices placed, quantity 1755 placed, 2210 unsent"
                .to_owned()
        ),
        "{warnings:?}"
    );
}

/// `close()` between slices: the next slice is refused with the closed-client error, a definite failure returned in
/// the result; nothing more is sent.
#[tokio::test]
async fn close_between_slices_stops_the_run() {
    let (logs, _guard) = capture_logs();
    let s = setup(
        &good_info(),
        |_| {},
        vec![place_ok("1001"), place_ok("1002"), place_ok("1003")],
    );
    let client = s.client.clone();
    let seen = AtomicUsize::new(0);
    s.transport.on_hand_off(move || {
        if seen.fetch_add(1, Ordering::SeqCst) + 1 == 2 {
            client
                .close()
                .now_or_never()
                .expect("close() does not wait");
        }
    });
    let r = s.client.place_sliced_order(buy(3965)).await.unwrap();
    s.transport.on_hand_off(|| {});
    want_result(&r, 3965, &[1755, 1755, 455], &["1001"], false);
    assert!(r.error.as_ref().unwrap().is_configuration(), "{r:?}");
    assert_eq!(places(&s.transport), 1);
    assert_eq!(
        logged(&logs.text(), "WARN", ORDERS),
        [
            "place_sliced_order stopped (ConfigurationError): 1/3 slices placed, quantity 1755 placed, 2210 unsent"
        ]
    );
}

/// A closed client refuses before anything is read.
#[tokio::test]
async fn a_closed_client_refuses_before_anything_is_read() {
    let s = setup(&good_info(), |_| {}, vec![place_ok("1")]);
    s.client.close().await;
    let err = s.client.place_sliced_order(buy(65)).await.unwrap_err();
    assert!(err.is_configuration(), "{err:?}");
    assert_eq!(s.transport.count(), 0);
    assert_eq!(s.fetch.0.load(Ordering::SeqCst), 0);
}

/// One refusal of contract §5.7: the configuration change, the parameters, the check and the `GetSecurityInfo` reads
/// expected.
struct Refusal {
    name: &'static str,
    info: String,
    change: fn(&mut ClientConfig),
    params: PlaceSlicedOrderParams,
    want: fn(&Error) -> bool,
    reads: usize,
}

/// Every refusal of contract §5.7 comes before any order is sent, and logs no order line.
#[tokio::test]
async fn every_refusal_sends_no_order() {
    let good = good_info();
    let none: fn(&mut ClientConfig) = |_| {};
    let invalid: fn(&Error) -> bool = Error::is_request_validation;
    let config: fn(&Error) -> bool = Error::is_configuration;
    let eleven = || buy(11 * 65).max_slice_quantity(65);
    let cases = vec![
        Refusal {
            name: "unknown exchange",
            info: good.clone(),
            change: none,
            params: PlaceSlicedOrderParams::new(
                Exchange::Unknown("XYZ".to_owned()),
                "TESTIDX26DECFUT",
                65,
                TransactionType::Buy,
                Product::Nrml,
                OrderType::Limit,
            )
            .price(Price::text("1")),
            want: invalid,
            reads: 0,
        },
        Refusal {
            name: "blank trading symbol",
            info: good.clone(),
            change: none,
            params: PlaceSlicedOrderParams::new(
                Exchange::Nfo,
                "  ",
                65,
                TransactionType::Buy,
                Product::Nrml,
                OrderType::Limit,
            )
            .price(Price::text("1")),
            want: invalid,
            reads: 0,
        },
        Refusal {
            name: "quantity zero",
            info: good.clone(),
            change: none,
            params: buy(0),
            want: invalid,
            reads: 0,
        },
        Refusal {
            name: "quantity negative",
            info: good.clone(),
            change: none,
            params: buy(-65),
            want: invalid,
            reads: 0,
        },
        Refusal {
            name: "max slices zero",
            info: good.clone(),
            change: none,
            params: buy(65).max_slices(0),
            want: invalid,
            reads: 0,
        },
        Refusal {
            name: "max slice quantity zero",
            info: good.clone(),
            change: none,
            params: buy(65).max_slice_quantity(0),
            want: invalid,
            reads: 0,
        },
        Refusal {
            name: "no script master row",
            info: good.clone(),
            change: none,
            params: PlaceSlicedOrderParams::new(
                Exchange::Nfo,
                "NOSUCH",
                65,
                TransactionType::Buy,
                Product::Nrml,
                OrderType::Limit,
            )
            .price(Price::text("1")),
            want: invalid,
            reads: 0,
        },
        Refusal {
            name: "no lot size in the script master",
            info: good.clone(),
            change: none,
            params: PlaceSlicedOrderParams::new(
                Exchange::Nfo,
                "TESTIDX26DEC100CE",
                65,
                TransactionType::Buy,
                Product::Nrml,
                OrderType::Limit,
            )
            .price(Price::text("1")),
            want: invalid,
            reads: 0,
        },
        Refusal {
            name: "lot size differs",
            info: info(r#""75""#, r#""1801""#),
            change: none,
            params: buy(65),
            want: invalid,
            reads: 1,
        },
        Refusal {
            name: "freeze unknown without max slice quantity",
            info: info(r#""65""#, r#""""#),
            change: none,
            params: buy(65),
            want: invalid,
            reads: 1,
        },
        Refusal {
            name: "freeze quantity not an integer",
            info: info(r#""65""#, r#""abc""#),
            change: none,
            params: buy(65).max_slice_quantity(130),
            want: Error::is_response_parse,
            reads: 1,
        },
        Refusal {
            name: "not a whole number of lots",
            info: good.clone(),
            change: none,
            params: buy(100),
            want: invalid,
            reads: 1,
        },
        Refusal {
            name: "max slice quantity not a whole number of lots",
            info: good.clone(),
            change: none,
            params: buy(130).max_slice_quantity(100),
            want: invalid,
            reads: 1,
        },
        Refusal {
            name: "more slices than the default 25",
            info: good.clone(),
            change: none,
            params: buy(45630),
            want: invalid,
            reads: 1,
        },
        Refusal {
            name: "more slices than max_slices",
            info: good.clone(),
            change: none,
            params: buy(3965).max_slices(2),
            want: invalid,
            reads: 1,
        },
        Refusal {
            name: "disclosed quantity above the smallest slice",
            info: good.clone(),
            change: none,
            params: buy(3965).disclosed_quantity(520),
            want: invalid,
            reads: 1,
        },
        Refusal {
            name: "place order's own check (a LIMIT order without a price)",
            info: good.clone(),
            change: none,
            params: PlaceSlicedOrderParams::new(
                Exchange::Nfo,
                "TESTIDX26DECFUT",
                65,
                TransactionType::Buy,
                Product::Nrml,
                OrderType::Limit,
            ),
            want: invalid,
            reads: 1,
        },
        Refusal {
            name: "raise mode with more slices than per second",
            info: good.clone(),
            change: |c| c.rate_limit_mode = RateLimitMode::Raise,
            params: eleven(),
            want: config,
            reads: 1,
        },
        Refusal {
            name: "max wait below one second with more slices than per second",
            info: good.clone(),
            change: |c| c.order_rate_limit_max_wait = Duration::from_millis(999),
            params: eleven(),
            want: config,
            reads: 1,
        },
        Refusal {
            name: "more slices than per minute",
            info: good.clone(),
            change: |c| {
                c.order_rate_limit_per_second = 2;
                c.order_rate_limit_per_minute = 2;
            },
            params: buy(3 * 65).max_slice_quantity(65),
            want: config,
            reads: 1,
        },
    ];
    for case in cases {
        let (logs, _guard) = capture_logs();
        let s = setup(&case.info, case.change, vec![place_ok("1")]);
        let got = s.client.place_sliced_order(case.params).await;
        let err = match got {
            Ok(r) => panic!("{}: placed {r:?}", case.name),
            Err(e) => e,
        };
        assert!((case.want)(&err), "{}: {err:?}", case.name);
        assert_eq!(places(&s.transport), 0, "{}", case.name);
        let reads = requests(&s.transport)
            .iter()
            .filter(|r| r.starts_with("GetSecurityInfo"))
            .count();
        assert_eq!(reads, case.reads, "{}: GetSecurityInfo reads", case.name);
        let text = logs.text();
        assert!(logged(&text, "INFO", ORDERS).is_empty(), "{}", case.name);
        assert!(logged(&text, "WARN", ORDERS).is_empty(), "{}", case.name);
    }
}

/// Other order calls this minute leave too little room for every slice: a `RateLimit` error for `PlaceOrder` (no HTTP
/// status, `retry_after` until the whole order fits) naming the minute window, and nothing is sent.
#[tokio::test]
async fn no_room_in_the_minute_refuses_up_front() {
    let s = setup(
        &good_info(),
        |c| c.order_rate_limit_per_minute = 12,
        vec![place_ok("1")],
    );
    for _ in 0..10 {
        s.client
            .inner
            .limiter
            .acquire(RateGroup::Orders, "CancelOrder")
            .await
            .unwrap();
    }
    let err = s
        .client
        .place_sliced_order(buy(3 * 65).max_slice_quantity(65))
        .await
        .unwrap_err();
    let Error::RateLimit(limited) = &err else {
        panic!("{err:?}, want RateLimit");
    };
    assert_eq!(limited.api.endpoint, "PlaceOrder");
    assert_eq!(limited.api.http_status, None);
    let wait = limited.retry_after.unwrap();
    assert!(
        wait > Duration::from_secs(50) && wait <= Duration::from_secs(60),
        "{wait:?}"
    );
    assert_eq!(
        err.to_string(),
        "client-side rate limit for orders (12 per minute)"
    );
    assert_eq!(places(&s.transport), 0);
}

/// Exactly enough room in the minute: the order goes ahead.
#[tokio::test]
async fn exactly_enough_room_in_the_minute_goes_ahead() {
    let s = setup(
        &good_info(),
        |c| c.order_rate_limit_per_minute = 12,
        vec![place_ok("1"), place_ok("2")],
    );
    for _ in 0..10 {
        s.client
            .inner
            .limiter
            .acquire(RateGroup::Orders, "ModifyOrder")
            .await
            .unwrap();
    }
    tokio::time::sleep(Duration::from_millis(1001)).await; // the second window is free again
    let r = s
        .client
        .place_sliced_order(buy(2 * 65).max_slice_quantity(65))
        .await
        .unwrap();
    want_result(&r, 130, &[65, 65], &["1", "2"], true);
}

/// A blank freeze quantity with `max_slice_quantity` slices by `max_slice_quantity`.
#[tokio::test]
async fn an_unknown_freeze_quantity_slices_by_max_slice_quantity() {
    let s = setup(
        &info(r#""""#, r#""""#),
        |_| {},
        vec![place_ok("1"), place_ok("2")],
    );
    let r = s
        .client
        .place_sliced_order(buy(260).max_slice_quantity(130))
        .await
        .unwrap();
    want_result(&r, 260, &[130, 130], &["1", "2"], true);
    assert_eq!(
        requests(&s.transport),
        ["GetSecurityInfo 35001", "PlaceOrder 130", "PlaceOrder 130"]
    );
}

/// `SlicedOrderResult`'s fields are those of `models.json`'s record `SlicedOrderResult`, in order, with their types.
#[test]
fn sliced_order_result_matches_its_record_in_models_json() {
    let path = spec_path("models.json");
    let root = crate::core::json::parse_json(&std::fs::read(&path).unwrap()).unwrap();
    let RawValue::Array(records) = object(&root).get("records").unwrap() else {
        panic!("records is not a list");
    };
    let record = records
        .iter()
        .map(object)
        .find(|r| string(r.get("name").unwrap()) == "SlicedOrderResult")
        .expect("no SlicedOrderResult record");
    let RawValue::Array(fields) = record.get("fields").unwrap() else {
        panic!("fields is not a list");
    };
    let got: Vec<(String, String, bool)> = fields
        .iter()
        .map(object)
        .map(|f| {
            (
                string(f.get("name").unwrap()).to_owned(),
                string(f.get("type").unwrap()).to_owned(),
                matches!(f.get("nullable"), Some(RawValue::Bool(true))),
            )
        })
        .collect();
    // The Rust fields, with the contract type each stands for: `int` is i64, `list[...]` a Vec, `TradeSmartError`
    // the SDK's Error (nullable: an Option).
    let rust = [
        ("requested_quantity", "int", false),
        ("slice_quantities", "list[int]", false),
        ("order_ids", "list[str]", false),
        ("placed_quantity", "int", false),
        ("unsent_quantity", "int", false),
        ("complete", "bool", false),
        ("error", "TradeSmartError", true),
    ]
    .map(|(n, t, null)| (n.to_owned(), t.to_owned(), null));
    assert_eq!(got, rust);
    // A compile-time check that the fields exist with these types.
    let _ = |r: SlicedOrderResult| -> (i64, Vec<i64>, Vec<String>, i64, i64, bool, Option<Error>) {
        (
            r.requested_quantity,
            r.slice_quantities,
            r.order_ids,
            r.placed_quantity,
            r.unsent_quantity,
            r.complete,
            r.error,
        )
    };
}

/// The order ids are server text: `Debug` shows them redacted and cleaned.
#[tokio::test]
async fn the_debug_of_a_result_redacts_the_order_ids() {
    let s = setup(
        &good_info(),
        |_| {},
        vec![place_ok("Bearer abcdef0123456789")],
    );
    let r = s.client.place_sliced_order(buy(65)).await.unwrap();
    assert_eq!(r.order_ids, ["Bearer abcdef0123456789"]);
    let shown = format!("{r:?}");
    assert!(!shown.contains("abcdef0123456789"), "{shown}");
    assert!(shown.contains("Bearer ***"), "{shown}");
    assert!(shown.contains("requested_quantity: 65"), "{shown}");
}

/// The result and the params are `Send + Sync` and owned; the call's future is `Send`.
#[test]
fn the_result_params_and_future_are_send() {
    fn send_sync<T: Send + Sync + 'static>() {}
    fn send<T: Send>(_: &T) {}
    send_sync::<SlicedOrderResult>();
    send_sync::<PlaceSlicedOrderParams>();
    let s = setup(&good_info(), |_| {}, vec![]);
    let call = s.client.place_sliced_order(buy(65));
    send(&call);
}
