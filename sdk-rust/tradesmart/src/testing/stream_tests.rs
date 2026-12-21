//! The offline broker's stream server, script master and lifecycle, with the SDK's real streams: order and position
//! updates, ticks, the stream drills, the live option chain, the blocking stream, and the clean-up of `close()`,
//! `Drop` and two brokers side by side (no task, port, folder or order shared or left behind).

use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use chrono::{Days, NaiveDate};
use futures_util::{SinkExt, StreamExt};
use rust_decimal::Decimal;
use tokio::net::TcpStream;
use tokio_tungstenite::tungstenite::Message;

use super::{Instrument, OfflineBroker, PlaceMode};
use crate::time_input::IST;
use crate::{
    AsyncTradeSmart, AsyncTradeSmartStream, Exchange, ModifyOrderParams, OptionChainOptions,
    OrderStatus, OrderType, PlaceOrderParams, Product, ScripKey, StreamMessage, StreamOptions,
    StreamState, TransactionType,
};

/// The token and last price of every row a live chain's `on_update` saw.
type Updates = Arc<Mutex<Vec<(String, Option<Decimal>)>>>;

/// Every wait of these tests is bounded by this (the broker answers in milliseconds).
const WAIT: Duration = Duration::from_secs(5);

fn dec(text: &str) -> Decimal {
    text.parse().unwrap()
}

fn key(text: &str) -> ScripKey {
    text.parse().unwrap()
}

/// Polls `cond` every 5 ms; panics naming `what` when it is not true within 5 s.
async fn wait_until(what: &str, mut cond: impl FnMut() -> bool) {
    let deadline = Instant::now() + WAIT;
    while !cond() {
        assert!(Instant::now() < deadline, "timed out waiting for {what}");
        tokio::time::sleep(Duration::from_millis(5)).await;
    }
}

/// Every message a stream delivered, in order, and every error it reported.
#[derive(Clone, Default)]
struct Recorder {
    messages: Arc<Mutex<Vec<StreamMessage>>>,
    errors: Arc<Mutex<Vec<String>>>,
}

impl Recorder {
    fn options(&self) -> StreamOptions {
        let (messages, errors) = (self.messages.clone(), self.errors.clone());
        StreamOptions::default()
            .on_message(move |m| {
                messages.lock().unwrap().push(m);
                async {}
            })
            .on_error(move |e| {
                errors.lock().unwrap().push(e.to_string());
                async {}
            })
    }

    /// The messages of wire type `t`, in order.
    fn of(&self, t: &str) -> Vec<StreamMessage> {
        let messages = self.messages.lock().unwrap();
        messages
            .iter()
            .filter(|m| m.message_type() == t)
            .cloned()
            .collect()
    }

    fn count(&self, t: &str) -> usize {
        self.of(t).len()
    }

    fn types(&self) -> Vec<String> {
        let messages = self.messages.lock().unwrap();
        messages
            .iter()
            .map(|m| m.message_type().to_owned())
            .collect()
    }

    /// `status/reporttype` of every `om`, in order.
    fn order_updates(&self) -> Vec<String> {
        self.of("om")
            .iter()
            .map(|m| {
                let StreamMessage::OrderUpdate(u) = m else {
                    panic!("not an order update: {m:?}");
                };
                let status = u.status.as_ref().map(|s| s.as_str().to_owned());
                let report = u.reporttype.as_ref().map(|r| r.to_string());
                format!(
                    "{}/{}",
                    status.unwrap_or_default(),
                    report.unwrap_or_default()
                )
            })
            .collect()
    }
}

async fn broker() -> OfflineBroker {
    let broker = OfflineBroker::start(None).await.unwrap();
    broker
        .add_instrument(Instrument::new("NSE", "22", "TESTCO-EQ"))
        .unwrap();
    broker
}

/// A started stream of `broker` recording into `rec`.
async fn started(broker: &OfflineBroker, rec: &Recorder) -> AsyncTradeSmartStream {
    let stream = broker.stream(rec.options()).unwrap();
    stream.start().await.unwrap();
    stream
}

/// A started stream of `broker` recording into `rec` that never gives up reconnecting (the default budget of 20
/// attempts, 1 ms apart, would end a stream of a stopped broker by itself within milliseconds).
async fn started_unlimited(broker: &OfflineBroker, rec: &Recorder) -> AsyncTradeSmartStream {
    let mut config = broker.config();
    config.reconnect_max_attempts = None;
    let stream = broker.stream(rec.options().config(config)).unwrap();
    stream.start().await.unwrap();
    stream
}

/// Returns once the broker has read every frame `stream` sent before it: a position subscription is answered with
/// `pk`, and the broker reads one connection's frames in order (the order subscription has no acknowledgement).
async fn barrier(stream: &AsyncTradeSmartStream, rec: &Recorder) {
    let acks = rec.count("pk");
    stream.subscribe_positions().await.unwrap();
    wait_until("the barrier's pk", || rec.count("pk") == acks + 1).await;
}

fn buy(quantity: i64, price: &str) -> PlaceOrderParams {
    PlaceOrderParams::new(
        Exchange::Nse,
        "TESTCO-EQ",
        quantity,
        TransactionType::Buy,
        Product::Mis,
        OrderType::Limit,
    )
    .price(dec(price))
}

#[tokio::test]
async fn order_and_position_updates_follow_every_change() {
    let broker = broker().await;
    let client = broker.client().unwrap();
    let rec = Recorder::default();
    let stream = started(&broker, &rec).await;
    stream.subscribe_orders().await.unwrap();
    stream.subscribe_positions().await.unwrap();
    wait_until("the position subscription's pk", || rec.count("pk") == 1).await;
    // The order subscription has no acknowledgement (documented): pk is the only message so far.
    assert_eq!(rec.types(), ["pk"]);

    broker.set_default_place(PlaceMode::Pending);
    let id = client.place_order(buy(10, "101.50")).await.unwrap();
    wait_until("the NewAck om", || rec.count("om") == 1).await;
    broker.accept(&id).unwrap();
    broker.fill(&id, dec("101.50"), Some(4)).unwrap();
    wait_until("the fill's pm", || rec.count("pm") == 1).await;
    let modify = ModifyOrderParams::new(
        Exchange::Nse,
        "TESTCO-EQ",
        10,
        OrderType::Limit,
        Product::Mis,
    )
    .price(dec("101.00"));
    client.modify_order(&id, modify).await.unwrap();
    client.cancel_order(&id).await.unwrap();
    let want = [
        "PENDING/NewAck",
        "OPEN/New",
        "OPEN/Fill",
        "OPEN/Replaced",
        "CANCELED/Canceled",
    ];
    wait_until("every om", || rec.count("om") == want.len()).await;
    assert_eq!(rec.order_updates(), want);

    let StreamMessage::OrderUpdate(fill) = &rec.of("om")[2] else {
        panic!("not an om");
    };
    assert_eq!(fill.order_id.as_deref(), Some(id.as_str()));
    assert_eq!(fill.flqty, Some(4));
    assert_eq!(fill.flprc, Some(dec("101.50")));
    assert_eq!(fill.filled_quantity, Some(4));
    assert_eq!(fill.average_price, Some(dec("101.50")));
    let StreamMessage::OrderUpdate(cancelled) = &rec.of("om")[4] else {
        panic!("not an om");
    };
    assert_eq!(cancelled.status, Some(OrderStatus::Canceled));
    assert_eq!(cancelled.cancelqty, Some(6));

    let StreamMessage::PositionUpdate(pm) = &rec.of("pm")[0] else {
        panic!("not a pm");
    };
    assert_eq!(pm.tradingsymbol.as_deref(), Some("TESTCO-EQ"));
    assert_eq!(pm.daybuyqty, Some(4));
    assert_eq!(rec.count("pm"), 1, "only a fill moves a position");
    assert!(rec.errors.lock().unwrap().is_empty());
    stream.close().await;
    broker.close().await;
}

#[tokio::test]
async fn order_updates_stop_after_unsubscribe_and_a_rejection_is_one_too() {
    let broker = broker().await;
    let client = broker.client().unwrap();
    let rec = Recorder::default();
    let stream = started(&broker, &rec).await;
    stream.subscribe_orders().await.unwrap();
    // "o" has no acknowledgement: without the barrier the order could reach the broker first.
    barrier(&stream, &rec).await;
    client.place_order(buy(1, "100")).await.unwrap();
    wait_until("the two om", || rec.count("om") == 2).await;
    assert_eq!(rec.order_updates(), ["PENDING/NewAck", "OPEN/New"]);

    broker.set_default_place(PlaceMode::Reject);
    client.place_order(buy(1, "100")).await.unwrap();
    wait_until("the rejection's om", || rec.count("om") == 4).await;
    let StreamMessage::OrderUpdate(rejected) = &rec.of("om")[3] else {
        panic!("not an om");
    };
    assert_eq!(rejected.status, Some(OrderStatus::Rejected));
    assert_eq!(
        rejected.reject_reason.as_deref(),
        Some("RMS:Rejected by OfflineBroker")
    );

    stream.unsubscribe_orders().await.unwrap();
    wait_until("the uok", || rec.count("uok") == 1).await;
    broker.set_default_place(PlaceMode::Open);
    client.place_order(buy(1, "100")).await.unwrap();
    // A touchline subscription afterwards is a sync point: its ack comes after any om the order made.
    stream.subscribe_touchline(&[key("NSE|22")]).await.unwrap();
    wait_until("the tk", || rec.count("tk") == 1).await;
    assert_eq!(rec.count("om"), 4, "none after unsubscribe_orders");
    stream.close().await;
    broker.close().await;
}

#[tokio::test]
async fn a_triggered_gtt_and_the_test_side_transitions_send_their_om() {
    let broker = broker().await;
    let rec = Recorder::default();
    let stream = started(&broker, &rec).await;
    stream.subscribe_orders().await.unwrap();
    barrier(&stream, &rec).await;
    let client = broker.client().unwrap();
    let stop = PlaceOrderParams::new(
        Exchange::Nse,
        "TESTCO-EQ",
        1,
        TransactionType::Buy,
        Product::Mis,
        OrderType::Sl,
    )
    .price(dec("100"))
    .trigger_price(dec("99"));
    let id = client.place_order(stop).await.unwrap();
    broker.trigger(&id).unwrap();
    broker.reject(&id, "RMS:margin").unwrap();
    let second = client.place_order(buy(1, "100")).await.unwrap();
    broker.cancel(&second).unwrap();
    let want = [
        "PENDING/NewAck",
        "TRIGGER_PENDING/New",
        "OPEN/New",
        "REJECTED/Rejected",
        "PENDING/NewAck",
        "OPEN/New",
        "CANCELED/Canceled",
    ];
    wait_until("every om", || rec.count("om") == want.len()).await;
    assert_eq!(rec.order_updates(), want);
    stream.close().await;
    broker.close().await;
}

#[tokio::test]
async fn tick_pushes_touchline_and_depth_to_the_subscribed_streams() {
    let broker = broker().await;
    broker
        .add_instrument(Instrument::new("NSE", "23", "OTHER-EQ"))
        .unwrap();
    broker
        .set_quote("NSE", "22", &[("last_price", "101.50")])
        .unwrap();
    let rec = Recorder::default();
    let stream = started(&broker, &rec).await;
    stream.subscribe_touchline(&[key("NSE|22")]).await.unwrap();
    stream.subscribe_depth(&[key("NSE|22")]).await.unwrap();
    wait_until("tk and dk", || rec.count("tk") == 1 && rec.count("dk") == 1).await;
    let StreamMessage::TouchlineAck(ack) = &rec.of("tk")[0] else {
        panic!("not a tk");
    };
    assert_eq!(ack.last_price, Some(dec("101.50")));
    assert_eq!(ack.tradingsymbol.as_deref(), Some("TESTCO-EQ"));
    let StreamMessage::DepthAck(depth) = &rec.of("dk")[0] else {
        panic!("not a dk");
    };
    assert_eq!(depth.last_price, Some(dec("101.50")));

    broker.tick("NSE", "23", &[("last_price", "55")]).unwrap(); // nobody subscribed
    broker
        .tick("NSE", "22", &[("last_price", "102.25"), ("bid", "102.20")])
        .unwrap();
    wait_until("tf and df", || rec.count("tf") == 1 && rec.count("df") == 1).await;
    let StreamMessage::TouchlineFeed(feed) = &rec.of("tf")[0] else {
        panic!("not a tf");
    };
    assert_eq!(feed.token.as_deref(), Some("22"));
    assert_eq!(feed.last_price, Some(dec("102.25")));
    let StreamMessage::DepthFeed(depth) = &rec.of("df")[0] else {
        panic!("not a df");
    };
    assert_eq!(depth.last_price, Some(dec("102.25")));
    let snapshot = stream.snapshot(&key("NSE|22")).unwrap().unwrap();
    assert!(
        snapshot.iter().any(|(k, v)| k == "lp" && v == "102.25"),
        "{snapshot:?}"
    );
    // The tick also changed the quote REST serves.
    let client = broker.client().unwrap();
    let quote = client.quote(Exchange::Nse, "22").await.unwrap();
    assert_eq!(quote.last_price, Some(dec("102.25")));

    stream
        .unsubscribe_touchline(&[key("NSE|22")])
        .await
        .unwrap();
    wait_until("the uk", || rec.count("uk") == 1).await;
    broker.tick("NSE", "22", &[("last_price", "103")]).unwrap();
    wait_until("the second df", || rec.count("df") == 2).await;
    assert_eq!(rec.count("tf"), 1, "none after unsubscribe_touchline");
    stream.close().await;
    broker.close().await;
}

#[tokio::test]
async fn tick_refuses_unknown_fields_and_values_that_are_not_numbers() {
    let broker = broker().await;
    broker
        .set_quote("NSE", "22", &[("last_price", "1")])
        .unwrap();
    for fields in [[("last_prize", "2")], [("last_price", "abc")]] {
        let err = broker.tick("NSE", "22", &fields).unwrap_err();
        assert_eq!(err.contract_name(), "ValueError", "{err:?}");
        assert!(!err.to_string().contains("abc"), "{err}");
    }
    let client = broker.client().unwrap();
    let quote = client.quote(Exchange::Nse, "22").await.unwrap();
    assert_eq!(quote.last_price, Some(dec("1")), "nothing changed");
    broker.close().await;
}

#[tokio::test]
async fn drop_stream_makes_the_client_reconnect_and_resubscribe() {
    let broker = broker().await;
    broker
        .set_quote("NSE", "22", &[("last_price", "101.50")])
        .unwrap();
    let rec = Recorder::default();
    let stream = started(&broker, &rec).await;
    stream.subscribe_touchline(&[key("NSE|22")]).await.unwrap();
    wait_until("the tk", || rec.count("tk") == 1).await;
    broker.drop_stream();
    wait_until("the reconnect", || stream.reconnect_count() == 1).await;
    wait_until("the resubscription's tk", || rec.count("tk") == 2).await;
    wait_until("CONNECTED", || stream.state() == StreamState::Connected).await;
    stream.close().await;
    broker.close().await;
}

#[tokio::test]
async fn a_refused_stream_login_is_the_contracts_authentication_error() {
    let broker = broker().await;
    broker.refuse_stream_login();
    let stream = broker.stream(StreamOptions::default()).unwrap();
    let err = stream.start().await.unwrap_err();
    assert!(err.is_authentication(), "{err:?}");
    assert_eq!(err.contract_name(), "AuthenticationError");
    assert!(err.to_string().contains("s=Not_Ok"), "{err}");
    assert_eq!(stream.state(), StreamState::Closed);
    // Only the next connect is refused.
    let next = started(&broker, &Recorder::default()).await;
    assert_eq!(next.state(), StreamState::Connected);
    next.close().await;
    broker.close().await;
}

#[tokio::test]
async fn a_silenced_stream_is_found_then_resume_recovers_it() {
    let broker = broker().await;
    broker.silence_stream();
    let stream = started(&broker, &Recorder::default()).await;
    let begun = Instant::now();
    wait_until("the silence to be found", || stream.reconnect_count() >= 1).await;
    // Twice the 0.5 s heartbeat, with slack.
    assert!(
        begun.elapsed() < Duration::from_secs(4),
        "{:?}",
        begun.elapsed()
    );
    assert_eq!(
        stream.heartbeat_acks(),
        0,
        "no heartbeat answered while silenced"
    );
    broker.resume_stream();
    wait_until("a heartbeat ack", || stream.heartbeat_acks() >= 1).await;
    wait_until("CONNECTED", || stream.state() == StreamState::Connected).await;
    stream.close().await;
    broker.close().await;
}

/// Four SENSEX strikes, filed under `BSXOPT` as on BFO; returns their expiry.
fn add_sensex(broker: &OfflineBroker) -> NaiveDate {
    let expiry: NaiveDate = crate::client::utc_now()
        .with_timezone(&IST)
        .date_naive()
        .checked_add_days(Days::new(30))
        .unwrap();
    let date = expiry.format("%y%b").to_string().to_uppercase();
    for strike in [84000, 84100, 84200, 84300] {
        for (kind, suffix) in [("CE", "1"), ("PE", "2")] {
            broker
                .add_instrument(
                    Instrument::new(
                        "BFO",
                        format!("{strike}{suffix}"),
                        format!("SENSEX{date}{strike}{kind}"),
                    )
                    .kind("OPTIDX")
                    .expiry(expiry)
                    .strike(Decimal::from(strike))
                    .option_type(kind)
                    .underlying("BSXOPT")
                    .lot_size(20),
                )
                .unwrap();
        }
    }
    expiry
}

#[tokio::test]
async fn a_bfo_live_chain_opens_by_its_common_name_and_recentres() {
    let broker = broker().await;
    let expiry = add_sensex(&broker);
    let stream = started(&broker, &Recorder::default()).await;
    let options = OptionChainOptions::default()
        .expiry(expiry)
        .strike(84000)
        .count(1);
    let chain = stream
        .option_chain(Exchange::Bfo, " sensex ", options)
        .await
        .unwrap();
    // As passed, trimmed: never the code found for it.
    assert_eq!(chain.symbol(), "sensex");
    assert_eq!(chain.strikes(), [dec("84000"), dec("84100")]);
    chain.recenter(84200).await.unwrap();
    assert_eq!(chain.strikes(), [dec("84200"), dec("84300")]);
    assert_eq!(chain.snapshot().tradingsymbol, "sensex");
    chain.close().await;
    stream.close().await;
    broker.close().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_blocking_bfo_live_chain_opens_by_its_common_name_and_recentres() {
    let broker = broker().await;
    let expiry = add_sensex(&broker);
    let (id, options) = (broker.client_id().to_owned(), broker.client_options());
    let (symbol, strikes, moved) = tokio::task::spawn_blocking(move || {
        let client = crate::TradeSmart::new(id, options).unwrap();
        let options = crate::blocking::StreamOptions::default();
        let stream = crate::TradeSmartStream::from_client(&client, options).unwrap();
        stream.start().unwrap();
        let options = crate::blocking::OptionChainOptions::default()
            .expiry(expiry)
            .strike(84000)
            .count(1);
        let chain = stream
            .option_chain(Exchange::Bfo, "Sensex", options)
            .unwrap();
        let strikes = chain.strikes();
        chain.recenter(84200).unwrap();
        let seen = (chain.symbol().to_owned(), strikes, chain.strikes());
        chain.close();
        stream.close();
        seen
    })
    .await
    .unwrap();
    assert_eq!(symbol, "Sensex");
    assert_eq!(strikes, [dec("84000"), dec("84100")]);
    assert_eq!(moved, [dec("84200"), dec("84300")]);
    broker.close().await;
}

#[tokio::test]
async fn a_live_option_chain_over_the_broker_gets_rows_and_ticks() {
    let broker = broker().await;
    let expiry: NaiveDate = crate::client::utc_now()
        .with_timezone(&IST)
        .date_naive()
        .checked_add_days(Days::new(30))
        .unwrap();
    for strike in [24900, 24950, 25000, 25050, 25100] {
        for (kind, suffix) in [("CE", "1"), ("PE", "2")] {
            broker
                .add_instrument(
                    Instrument::new(
                        "NFO",
                        format!("{strike}{suffix}"),
                        format!("NIFTY{strike}{kind}"),
                    )
                    .kind("OPTIDX")
                    .expiry(expiry)
                    .strike(Decimal::from(strike))
                    .option_type(kind)
                    .underlying("NIFTY")
                    .lot_size(75),
                )
                .unwrap();
        }
    }
    broker
        .add_instrument(Instrument::new("NSE", "26000", "Nifty 50").kind("INDEX"))
        .unwrap();
    broker
        .set_quote("NFO", "250001", &[("last_price", "120.5")])
        .unwrap();
    let updates: Updates = Arc::default();
    let seen = updates.clone();
    let stream = started(&broker, &Recorder::default()).await;
    let options = OptionChainOptions::default()
        .expiry(expiry)
        .strike(25000)
        .count(2)
        .underlying("NSE|26000")
        .on_update(move |_chain, row| {
            seen.lock()
                .unwrap()
                .push((row.token.clone(), row.last_price));
            async {}
        });
    let chain = stream
        .option_chain(Exchange::Nfo, "NIFTY", options)
        .await
        .unwrap();
    // Count 2: the contract window of 4 strikes, as in Python.
    assert_eq!(chain.strikes().len(), 4, "{:?}", chain.strikes());
    assert_eq!(chain.rows().len(), 8);
    let ce_at = |chain: &crate::LiveOptionChain, strike: &str| {
        chain
            .rows()
            .into_iter()
            .find(|r| r.option_type == "CE" && r.strike == dec(strike))
    };
    wait_until("the subscription ack's price", || {
        ce_at(&chain, "25000").and_then(|r| r.last_price) == Some(dec("120.5"))
    })
    .await;
    broker
        .tick("NFO", "250001", &[("last_price", "125.75"), ("oi", "1500")])
        .unwrap();
    wait_until("the tick in the chain", || {
        ce_at(&chain, "25000").and_then(|r| r.last_price) == Some(dec("125.75"))
    })
    .await;
    wait_until("on_update to see the tick", || {
        updates
            .lock()
            .unwrap()
            .iter()
            .any(|(token, lp)| token == "250001" && *lp == Some(dec("125.75")))
    })
    .await;
    // A live chain sends no REST request (contract §16): the script master is a download, not a call.
    assert!(broker.requests().is_empty(), "{:?}", broker.requests());
    chain.close().await;
    stream.close().await;
    broker.close().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn the_blocking_stream_works_over_the_broker() {
    let broker = broker().await;
    let (id, options) = (broker.client_id().to_owned(), broker.client_options());
    let rec = Arc::new(Mutex::new(Vec::<String>::new()));
    let seen = rec.clone();
    let statuses = tokio::task::spawn_blocking(move || {
        let client = crate::TradeSmart::new(id, options).unwrap();
        let stream = crate::TradeSmartStream::from_client(
            &client,
            crate::blocking::StreamOptions::default().on_message(move |m| {
                seen.lock().unwrap().push(m.message_type().to_owned());
            }),
        )
        .unwrap();
        stream.start().unwrap();
        stream.subscribe_orders().unwrap();
        stream.subscribe_positions().unwrap();
        let has = |t: &str| rec.lock().unwrap().iter().filter(|m| *m == t).count();
        let deadline = Instant::now() + WAIT;
        while has("pk") == 0 {
            assert!(Instant::now() < deadline, "no pk");
            std::thread::sleep(Duration::from_millis(5));
        }
        client.place_order(buy(1, "100")).unwrap();
        while has("om") < 2 {
            assert!(Instant::now() < deadline, "no om");
            std::thread::sleep(Duration::from_millis(5));
        }
        let state = stream.state();
        stream.close();
        (state, stream.state())
    })
    .await
    .unwrap();
    assert_eq!(statuses, (StreamState::Connected, StreamState::Closed));
    broker.close().await;
}

#[tokio::test]
async fn the_script_master_is_served_from_the_instruments_and_refreshed_when_one_is_added() {
    let broker = broker().await;
    let client = broker.client().unwrap();
    let rows = client
        .instruments(Exchange::Nse, crate::InstrumentsOptions::default())
        .await
        .unwrap();
    assert_eq!(rows.len(), 1);
    assert_eq!(rows[0].get("TradingSymbol"), Some("TESTCO-EQ"));
    assert_eq!(rows[0].get("Token"), Some("22"));
    assert!(broker.instruments_dir().join("NSE_symbols.txt").exists());

    broker
        .add_instrument(Instrument::new("NSE", "23", "OTHER-EQ"))
        .unwrap();
    assert!(
        !broker.instruments_dir().join("NSE_symbols.txt").exists(),
        "the cached file of the exchange is dropped"
    );
    let rows = client
        .instruments(Exchange::Nse, crate::InstrumentsOptions::default())
        .await
        .unwrap();
    assert_eq!(rows.len(), 2);

    broker
        .add_instrument(
            Instrument::new("BFO", "8", "BSXOPT-CE")
                .kind("OPTIDX")
                .strike(dec("80000"))
                .option_type("CE"),
        )
        .unwrap();
    let rows = client
        .instruments(Exchange::Bfo, crate::InstrumentsOptions::default())
        .await
        .unwrap();
    // Production BFO names the strike column `Strike`.
    assert_eq!(rows[0].get("Strike"), Some("80000.00"));
    assert_eq!(rows[0].get("StrikePrice"), None);
    let empty = client
        .instruments(Exchange::Mcx, crate::InstrumentsOptions::default())
        .await
        .unwrap();
    assert!(empty.is_empty());
    broker.close().await;
}

/// One HTTP/1.1 exchange over a raw socket: the status line of the answer to `request`.
async fn raw_status(broker: &OfflineBroker, request: &str) -> String {
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    let mut socket = TcpStream::connect(broker.address()).await.unwrap();
    socket.write_all(request.as_bytes()).await.unwrap();
    let mut answer = Vec::new();
    let _ = tokio::time::timeout(WAIT, socket.read_to_end(&mut answer)).await;
    let text = String::from_utf8_lossy(&answer).into_owned();
    text.lines().next().unwrap_or_default().to_owned()
}

#[tokio::test]
async fn a_plain_get_of_the_stream_path_is_not_found_like_any_other_path() {
    let broker = broker().await;
    let request = "GET /NorenWSAPI/ HTTP/1.1\r\nHost: x\r\nConnection: close\r\n\r\n";
    assert_eq!(raw_status(&broker, request).await, "HTTP/1.1 404 Not Found");
    broker.close().await;
}

#[tokio::test]
async fn a_connection_that_never_finishes_its_request_line_is_dropped_within_about_a_second() {
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    let broker = broker().await;
    let mut socket = TcpStream::connect(broker.address()).await.unwrap();
    // Matches the start of a stream request, then the client sends nothing more.
    socket.write_all(b"GET /Noren").await.unwrap();
    socket.shutdown().await.unwrap();
    let begun = Instant::now();
    let mut answer = Vec::new();
    let ended = tokio::time::timeout(Duration::from_secs(3), socket.read_to_end(&mut answer)).await;
    assert!(ended.is_ok(), "the connection was still open after 3 s");
    assert!(
        begun.elapsed() < Duration::from_millis(2500),
        "{:?}",
        begun.elapsed()
    );
    assert!(answer.is_empty(), "{answer:?}");
    broker.close().await;
}

#[tokio::test]
async fn other_paths_are_not_found() {
    let broker = broker().await;
    for path in [
        "/XYZ_symbols.txt.zip",
        "/_symbols.txt.zip",
        "/NorenWSAPX/",
        "/",
    ] {
        let request = format!("GET {path} HTTP/1.1\r\nHost: x\r\nConnection: close\r\n\r\n");
        assert_eq!(
            raw_status(&broker, &request).await,
            "HTTP/1.1 404 Not Found",
            "{path}"
        );
    }
    broker.close().await;
}

/// The next text frame from the broker, as JSON.
async fn next(ws: &mut tokio_tungstenite::WebSocketStream<TcpStream>) -> crate::raw::RawValue {
    loop {
        match tokio::time::timeout(WAIT, ws.next()).await.unwrap() {
            Some(Ok(Message::Text(t))) => {
                return crate::core::json::parse_json(t.as_bytes()).unwrap();
            }
            Some(Ok(_)) => {}
            other => panic!("the connection ended: {other:?}"),
        }
    }
}

/// The stream protocol from a raw WebSocket client: the frame text the broker answers with.
#[tokio::test]
async fn the_stream_protocol_answers_each_client_message_as_documented() {
    let broker = broker().await;
    broker.set_quote("NSE", "22", &[("bid_qty", "7")]).unwrap();
    let url = format!("ws://{}/NorenWSAPI/", broker.address());
    let socket = TcpStream::connect(broker.address()).await.unwrap();
    let (mut ws, _) = tokio_tungstenite::client_async(url.as_str(), socket)
        .await
        .unwrap();
    let field = |v: &crate::raw::RawValue, k: &str| {
        let crate::raw::RawValue::Object(o) = v else {
            panic!("not an object: {v:?}");
        };
        super::replies::field(o, k)
    };
    for ignored in [
        "not json",
        "[1]",
        r#"{"t":"zz"}"#,
        r#"{"t":"o","actid":"X"}"#,
    ] {
        ws.send(Message::text(ignored)).await.unwrap();
    }
    ws.send(Message::text(r#"{"t":"a","uid":"SYNTH1"}"#))
        .await
        .unwrap();
    let ack = next(&mut ws).await;
    assert_eq!(
        (field(&ack, "t"), field(&ack, "uid"), field(&ack, "s")),
        ("ak".into(), "SYNTH1".into(), "OK".into())
    );
    ws.send(Message::text(r#"{"t":"h"}"#)).await.unwrap();
    assert_eq!(field(&next(&mut ws).await, "t"), "hk");
    ws.send(Message::text(r#"{"t":"d","k":"NSE|22#NSE|99"}"#))
        .await
        .unwrap();
    let dk = next(&mut ws).await;
    assert_eq!(
        (field(&dk, "t"), field(&dk, "tk"), field(&dk, "ts")),
        ("dk".into(), "22".into(), "TESTCO-EQ".into())
    );
    assert_eq!(
        (field(&dk, "bq1"), field(&dk, "sp5"), field(&dk, "52h")),
        ("7".into(), "0.00".into(), "0.00".into())
    );
    let unknown = next(&mut ws).await;
    assert_eq!(
        (field(&unknown, "tk"), field(&unknown, "ts")),
        ("99".into(), String::new())
    );
    for (sent, t) in [
        (r#"{"t":"ud","k":"NSE|22"}"#, "udk"),
        (r#"{"t":"u","k":"NSE|22"}"#, "uk"),
        (r#"{"t":"uo"}"#, "uok"),
        (r#"{"t":"p","uid":"SYNTH1"}"#, "pk"),
        (r#"{"t":"up"}"#, "upk"),
    ] {
        ws.send(Message::text(sent)).await.unwrap();
        let answer = next(&mut ws).await;
        assert_eq!(field(&answer, "t"), t, "{sent}");
        if t == "uk" {
            assert_eq!(field(&answer, "k"), "NSE|22");
        }
    }
    ws.close(None).await.unwrap();
    broker.close().await;
}

#[tokio::test]
async fn a_stream_refuses_a_configuration_with_other_urls_and_takes_other_settings() {
    let broker = broker().await;
    let mut config = broker.config();
    config.ws_url = "ws://127.0.0.1:1/NorenWSAPI/".to_owned();
    let err = broker
        .stream(StreamOptions::default().config(config))
        .unwrap_err();
    assert_eq!(err.contract_name(), "ValueError", "{err:?}");
    let mut config = broker.config();
    config.heartbeat_interval = Duration::from_secs(1);
    let stream = broker
        .stream(StreamOptions::default().config(config))
        .unwrap();
    stream.start().await.unwrap();
    stream.close().await;
    broker.close().await;
}

// ----- the lifecycle: close, Drop, two brokers -----

fn alive(handle: &tokio::runtime::Handle) -> usize {
    handle.metrics().num_alive_tasks()
}

#[tokio::test]
async fn close_with_a_connected_stream_stops_everything_within_5_seconds() {
    let handle = tokio::runtime::Handle::current();
    let baseline = alive(&handle);
    let broker = broker().await;
    let folder = broker.instruments_dir().to_path_buf();
    assert!(folder.is_dir());
    assert_eq!(
        broker.config().instruments_dir.as_deref(),
        Some(folder.as_path())
    );
    assert!(
        folder
            .file_name()
            .unwrap()
            .to_string_lossy()
            .starts_with("tradesmart-offline-")
    );
    let client = broker.client().unwrap();
    client
        .instruments(Exchange::Nse, crate::InstrumentsOptions::default())
        .await
        .unwrap(); // fills the folder
    let rec = Recorder::default();
    let stream = started_unlimited(&broker, &rec).await;
    stream.subscribe_touchline(&[key("NSE|22")]).await.unwrap();
    wait_until("the tk", || rec.count("tk") == 1).await;

    let begun = Instant::now();
    broker.close().await;
    assert!(begun.elapsed() < WAIT, "close took {:?}", begun.elapsed());
    assert_eq!(stream.state(), StreamState::Closed);
    assert!(!folder.exists(), "the private folder is removed");
    broker.close().await; // again: nothing to do
    let err = broker.stream(StreamOptions::default()).unwrap_err();
    assert_eq!(err.contract_name(), "ValueError");
    // Nobody to tell, and the drills do nothing, after close.
    broker.tick("NSE", "22", &[("last_price", "1")]).unwrap();
    broker.drop_stream();
    broker.refuse_stream_login();
    broker.silence_stream();
    broker.resume_stream();
    drop((client, stream));
    crate::testsupport::assert_no_task_leak(&handle, baseline).await;
}

/// A `close()` cancelled half-way (a short timeout, here while a stream's handler is parked at an `.await`) does not
/// interrupt the clean-up: the next `close()` returns only once the streams are closed, the server has stopped and
/// the folder is gone, and no task of the broker or its streams remains.
#[tokio::test]
async fn a_close_cancelled_half_way_still_finishes_and_the_next_close_waits_for_it() {
    let handle = tokio::runtime::Handle::current();
    let baseline = alive(&handle);
    let broker = broker().await;
    let folder = broker.instruments_dir().to_path_buf();
    let address = broker.address();
    let entered = Arc::new(std::sync::atomic::AtomicBool::new(false));
    let seen = Arc::clone(&entered);
    let mut config = broker.config();
    config.reconnect_max_attempts = None;
    let options = StreamOptions::default()
        .config(config)
        .on_message(move |m| {
            let seen = Arc::clone(&seen);
            async move {
                if m.message_type() == "tk" {
                    seen.store(true, std::sync::atomic::Ordering::SeqCst);
                    tokio::time::sleep(Duration::from_secs(30)).await;
                }
            }
        });
    let stream = broker.stream(options).unwrap();
    stream.start().await.unwrap();
    stream.subscribe_touchline(&[key("NSE|22")]).await.unwrap();
    wait_until("the handler to park", || {
        entered.load(std::sync::atomic::Ordering::SeqCst)
    })
    .await;

    let cancelled = tokio::time::timeout(Duration::from_millis(10), broker.close()).await;
    assert!(
        cancelled.is_err(),
        "the first close() was meant to be cut short"
    );
    let begun = Instant::now();
    broker.close().await;
    assert!(begun.elapsed() < WAIT, "close took {:?}", begun.elapsed());
    assert_eq!(stream.state(), StreamState::Closed);
    assert!(!folder.exists(), "the private folder is removed");
    assert!(
        std::net::TcpStream::connect(address).is_err(),
        "the server still listens"
    );
    // The stream is still held here: a closed stream keeps no task, and the broker's clean-up has ended.
    crate::testsupport::assert_no_task_leak(&handle, baseline).await;
    drop(stream);
}

#[tokio::test]
async fn a_broker_dropped_without_close_cleans_up_the_same_way() {
    let handle = tokio::runtime::Handle::current();
    let baseline = alive(&handle);
    let broker = broker().await;
    let folder = broker.instruments_dir().to_path_buf();
    let rec = Recorder::default();
    let stream = started_unlimited(&broker, &rec).await;
    stream.subscribe_orders().await.unwrap();
    barrier(&stream, &rec).await;
    drop(broker);
    // Drop never waits: it signals, and the clean-up finishes in the background within 5 s.
    let deadline = Instant::now() + WAIT;
    loop {
        let done =
            stream.state() == StreamState::Closed && !folder.exists() && alive(&handle) <= baseline;
        if done {
            break;
        }
        assert!(
            Instant::now() < deadline,
            "after 5 s: state {}, folder {}, {} tasks (baseline {baseline})",
            stream.state(),
            folder.exists(),
            alive(&handle)
        );
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn two_brokers_side_by_side_share_no_order_port_or_folder() {
    async fn run(tag: &'static str) -> (std::net::SocketAddr, std::path::PathBuf, Vec<String>) {
        let broker = broker().await;
        let client = broker.client().unwrap();
        let rec = Recorder::default();
        let stream = started(&broker, &rec).await;
        stream.subscribe_orders().await.unwrap();
        barrier(&stream, &rec).await;
        let places = (0..5).map(|_| client.place_order(buy(1, "100").tag(tag)));
        for id in futures_util::future::join_all(places).await {
            id.unwrap();
        }
        wait_until("ten om", || rec.count("om") == 10).await;
        let tags = broker
            .orders()
            .iter()
            .map(|o| super::replies::field(&o.payload, "remarks"))
            .collect();
        let (address, folder) = (broker.address(), broker.instruments_dir().to_path_buf());
        broker.close().await;
        (address, folder, tags)
    }
    let (a, b) = tokio::join!(tokio::spawn(run("broker-a")), tokio::spawn(run("broker-b")));
    let ((addr_a, dir_a, tags_a), (addr_b, dir_b, tags_b)) = (a.unwrap(), b.unwrap());
    assert_eq!(tags_a, vec!["broker-a"; 5]);
    assert_eq!(tags_b, vec!["broker-b"; 5]);
    assert_ne!(addr_a.port(), addr_b.port());
    assert_ne!(dir_a, dir_b);
    assert!(!dir_a.exists() && !dir_b.exists());
}

#[tokio::test]
async fn the_streams_a_broker_built_are_closed_by_it_and_others_are_not_kept_alive() {
    let broker = broker().await;
    let kept = started_unlimited(&broker, &Recorder::default()).await;
    // A stream the test dropped is not kept alive by the broker.
    let dropped = started(&broker, &Recorder::default()).await;
    drop(dropped);
    let other = AsyncTradeSmartStream::from_client(
        &AsyncTradeSmart::new(broker.client_id(), broker.client_options()).unwrap(),
        StreamOptions::default(),
    )
    .unwrap();
    other.start().await.unwrap();
    broker.close().await;
    assert_eq!(kept.state(), StreamState::Closed);
    // A stream built some other way is not the broker's to close; it loses its connection and is closed here.
    wait_until("the other stream to lose its connection", || {
        other.state() != StreamState::Connected
    })
    .await;
    other.close().await;
}

#[test]
fn a_broker_dropped_outside_its_runtime_closes_its_streams_on_that_runtime() {
    let runtime = tokio::runtime::Builder::new_multi_thread()
        .worker_threads(2)
        .enable_all()
        .build()
        .unwrap();
    let baseline = runtime.metrics().num_alive_tasks();
    let (broker, stream) = runtime.block_on(async {
        let broker = broker().await;
        let rec = Recorder::default();
        let stream = started_unlimited(&broker, &rec).await;
        stream.subscribe_orders().await.unwrap();
        barrier(&stream, &rec).await;
        (broker, stream)
    });
    let folder = broker.instruments_dir().to_path_buf();
    // Dropped on a plain thread: no runtime there.
    std::thread::spawn(move || drop(broker)).join().unwrap();
    let deadline = Instant::now() + WAIT;
    loop {
        let alive = runtime.metrics().num_alive_tasks();
        if stream.state() == StreamState::Closed && !folder.exists() && alive <= baseline {
            break;
        }
        assert!(
            Instant::now() < deadline,
            "after 5 s: state {}, folder {}, {alive} tasks (baseline {baseline})",
            stream.state(),
            folder.exists()
        );
        std::thread::sleep(Duration::from_millis(10));
    }
}

#[tokio::test]
async fn a_late_write_into_the_folder_after_drop_is_removed_once_the_server_has_stopped() {
    let broker = broker().await;
    let folder = broker.instruments_dir().to_path_buf();
    drop(broker);
    assert!(!folder.exists(), "Drop removes the folder at once");
    // A script master saved late (the save recreates the folder): on this single-threaded runtime nothing of the
    // broker's background stop has run yet.
    std::fs::create_dir_all(&folder).unwrap();
    std::fs::write(folder.join("NSE_symbols.txt"), "late").unwrap();
    wait_until("the folder to be removed again", || !folder.exists()).await;
}

#[tokio::test]
async fn a_second_concurrent_close_returns_only_after_the_server_has_stopped() {
    let broker = Arc::new(broker().await);
    let address = broker.address();
    let close_then_probe = |broker: Arc<OfflineBroker>| async move {
        broker.close().await;
        // The listener is gone once the server has stopped. A blocking connect, so that nothing else on this
        // single-threaded runtime runs between the return of close and the probe.
        std::net::TcpStream::connect(address).is_err()
    };
    let (first, second) = tokio::join!(
        close_then_probe(broker.clone()),
        close_then_probe(broker.clone())
    );
    assert!(
        first && second,
        "server still listening after close: {first} {second}"
    );
}
