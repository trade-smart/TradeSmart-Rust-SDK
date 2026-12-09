//! The offline broker through the public API only: real clients against `tradesmart::testing::OfflineBroker`, over
//! loopback (`client()`) and in memory (`memory_client()`).
#![cfg(feature = "testing")]
#![allow(
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::panic,
    clippy::indexing_slicing
)]

use std::time::{Duration, Instant};

use chrono::{DateTime, Duration as ChronoDuration, FixedOffset, NaiveDate, TimeZone, Utc};
use rust_decimal::Decimal;
use tradesmart::testing::{Drill, Instrument, OfflineBroker, PlaceMode};
use tradesmart::{
    AsyncTradeSmart, ClientConfig, Error, Exchange, GttAlertType, GttValidity,
    HistoricalDataOptions, HoldingsOptions, ModifyGttParams, ModifyOcoParams, ModifyOrderParams,
    OcoLeg, OrderStatus, OrderType, Payload, PlaceGttParams, PlaceOcoParams, PlaceOrderParams,
    Product, RateLimitMode, RawValue, RequestOptions, TimeInput, TransactionType, Validity, Value,
};

fn dec(text: &str) -> Decimal {
    text.parse().unwrap()
}

fn now() -> DateTime<Utc> {
    DateTime::<Utc>::from(std::time::SystemTime::now())
}

async fn broker() -> OfflineBroker {
    let broker = OfflineBroker::start(None).await.unwrap();
    broker
        .add_instrument(Instrument::new("NSE", "3045", "SBIN-EQ"))
        .unwrap();
    broker
}

/// A client of `broker` with `change` applied to the broker's configuration.
fn client_with(broker: &OfflineBroker, change: impl FnOnce(&mut ClientConfig)) -> AsyncTradeSmart {
    let mut config = broker.config();
    change(&mut config);
    AsyncTradeSmart::new(broker.client_id(), broker.client_options().config(config)).unwrap()
}

fn limit_buy(quantity: i64, price: &str) -> PlaceOrderParams {
    PlaceOrderParams::new(
        Exchange::Nse,
        "SBIN-EQ",
        quantity,
        TransactionType::Buy,
        Product::Mis,
        OrderType::Limit,
    )
    .price(dec(price))
}

fn order_rejected_text(err: &Error) -> String {
    assert!(err.is_order_rejected(), "{err:?}, want OrderRejected");
    err.as_api().unwrap().emsg.clone().unwrap_or_default()
}

/// The broker's refusal of a bad setter value: the contract's `ValueError`, naming what is wrong.
fn assert_value_error(err: &Error, needle: &str) {
    assert_eq!(err.contract_name(), "ValueError", "{err:?}");
    assert!(err.is_value(), "{err:?}");
    assert!(err.to_string().contains(needle), "{err}");
}

fn first_06_ist_after(t: DateTime<Utc>) -> DateTime<FixedOffset> {
    let ist = FixedOffset::east_opt(5 * 3600 + 1800).unwrap();
    let local = t.with_timezone(&ist);
    let six = ist
        .from_local_datetime(&local.date_naive().and_hms_opt(6, 0, 0).unwrap())
        .unwrap();
    if six > local {
        six
    } else {
        six + ChronoDuration::days(1)
    }
}

fn candle(pairs: &[(&str, &str)]) -> Vec<(String, String)> {
    pairs
        .iter()
        .map(|(k, v)| ((*k).to_owned(), (*v).to_owned()))
        .collect()
}

#[test]
fn the_broker_and_its_records_can_cross_threads() {
    fn send_sync<T: Send + Sync>() {}
    send_sync::<OfflineBroker>();
    send_sync::<tradesmart::testing::OfflineOrder>();
    send_sync::<tradesmart::testing::OfflineRequest>();
}

// ----- login -----

#[tokio::test]
async fn the_client_is_logged_in_for_24_hours_with_the_brokers_account() {
    let broker = OfflineBroker::start(Some("SYNTH01")).await.unwrap();
    assert_eq!(broker.client_id(), "SYNTH01");
    let before = now();
    let client = broker.client().unwrap();
    let token = client.access_token().expect("a synthetic AccessToken");
    let lifetime = token.expires_at().with_timezone(&Utc) - before;
    assert!(
        lifetime >= ChronoDuration::hours(24) - ChronoDuration::seconds(5)
            && lifetime <= ChronoDuration::hours(24) + ChronoDuration::seconds(5),
        "{lifetime:?}"
    );
    let profile = client.profile().await.unwrap();
    assert_eq!(profile.user_id.unwrap().as_str(), "SYNTH01");
    assert_eq!(
        OfflineBroker::start(None).await.unwrap().client_id(),
        "OFFLINE01"
    );
}

#[tokio::test]
async fn a_login_through_gen_acs_tok_expires_at_the_next_0600_ist() {
    let broker = broker().await;
    let client = broker.client().unwrap();
    assert!(
        client
            .login_url()
            .unwrap()
            .starts_with(&broker.config().authorize_url)
    );
    let before = now();
    let token = client.generate_session("synthetic-code").await.unwrap();
    assert_eq!(token.expires_at(), first_06_ist_after(before));
    assert_eq!(client.access_token().unwrap(), token);
    // The new token is used from now on.
    client.margins().await.unwrap();
    let requests = broker.requests();
    let login = requests.iter().find(|r| r.endpoint == "GenAcsTok").unwrap();
    for secret in ["code", "checksum"] {
        assert_eq!(
            login.payload.get(secret),
            Some(&RawValue::String("***".to_owned())),
            "{secret}"
        );
    }
    assert!(!format!("{:?}", broker.requests()).contains("synthetic-code"));
}

// ----- orders -----

#[tokio::test]
async fn an_order_goes_from_pending_to_complete_with_its_books_updated() {
    let broker = broker().await;
    broker.set_default_place(PlaceMode::Pending);
    assert_eq!(broker.default_place(), PlaceMode::Pending);
    let client = broker.client().unwrap();
    let id = client.place_order(limit_buy(10, "100.00")).await.unwrap();
    let status = |b: &OfflineBroker| b.orders()[0].status.clone();
    assert_eq!(status(&broker), "PENDING");
    broker.accept(&id).unwrap();
    assert_eq!(status(&broker), "OPEN");
    broker.fill(&id, dec("100"), Some(4)).unwrap();
    let order = &broker.orders()[0];
    assert_eq!((order.status.as_str(), order.filled_quantity), ("OPEN", 4));
    broker.fill(&id, dec("102"), None).unwrap();
    let order = &broker.orders()[0];
    assert_eq!(
        (order.status.as_str(), order.filled_quantity),
        ("COMPLETE", 10)
    );
    assert_eq!(order.average_price, Some(dec("101.2")));
    assert_eq!(order.price, Some(dec("100.00")));
    assert_eq!(order.quantity, 10);

    let book = client.orders().await.unwrap();
    assert_eq!(book.len(), 1);
    assert_eq!(book[0].order_id.as_ref().unwrap().as_str(), id);
    assert_eq!(book[0].status, Some(OrderStatus::Complete));
    assert_eq!(book[0].filled_quantity, Some(10));
    assert_eq!(book[0].average_price, Some(dec("101.20")));

    let history = client.order_history(&id).await.unwrap();
    let statuses: Vec<_> = history.iter().map(|h| h.status.clone().unwrap()).collect();
    assert_eq!(
        statuses,
        [
            OrderStatus::Complete,
            OrderStatus::Open,
            OrderStatus::Open,
            OrderStatus::Pending
        ],
        "newest first"
    );
    assert_eq!(broker.orders()[0].history.len(), 4);

    let trades = client.trades().await.unwrap();
    assert_eq!(trades.len(), 2);
    assert_eq!(
        trades.iter().map(|t| t.flqty.unwrap()).collect::<Vec<_>>(),
        [4, 6]
    );
    assert_eq!(trades[1].flprc, Some(dec("102.00")));

    let positions = client.positions().await.unwrap();
    assert_eq!(positions.len(), 1);
    assert_eq!(positions[0].net_quantity, Some(10));
    assert_eq!(positions[0].netavgprc, Some(dec("101.20")));
    assert_eq!(positions[0].product, Some(Product::Mis));
}

#[tokio::test]
async fn a_stop_order_waits_for_its_trigger_and_can_be_cancelled_or_rejected() {
    let broker = broker().await;
    let client = broker.client().unwrap();
    let stop = PlaceOrderParams::new(
        Exchange::Nse,
        "SBIN-EQ",
        5,
        TransactionType::Sell,
        Product::Mis,
        OrderType::Sl,
    )
    .price(dec("99"))
    .trigger_price(dec("99.5"));
    let id = client.place_order(stop).await.unwrap();
    assert_eq!(broker.orders()[0].status, "TRIGGER_PENDING");
    assert_eq!(broker.orders()[0].trigger_price, Some(dec("99.5")));
    broker.trigger(&id).unwrap();
    assert_eq!(broker.orders()[0].status, "OPEN");
    broker.cancel(&id).unwrap();
    assert_eq!(broker.orders()[0].status, "CANCELED");
    let book = client.orders().await.unwrap();
    assert_eq!(book[0].status, Some(OrderStatus::Canceled));
    assert_eq!(book[0].cancelqty, Some(5));

    let other = client.place_order(limit_buy(1, "100")).await.unwrap();
    broker.reject(&other, "RMS: synthetic reason").unwrap();
    let order = broker.orders().into_iter().find(|o| o.id == other).unwrap();
    assert_eq!(order.status, "REJECTED");
    assert_eq!(
        order.reject_reason.as_deref(),
        Some("RMS: synthetic reason")
    );

    // The test-side transitions refuse an order in the wrong state.
    let err = broker.fill(&id, dec("1"), None).unwrap_err();
    assert_value_error(&err, "cannot fill order");
    assert_value_error(&broker.accept("NOPE").unwrap_err(), "no order with id");
}

#[tokio::test]
async fn the_reject_mode_books_every_new_order_rejected() {
    let broker = broker().await;
    broker.set_default_place(PlaceMode::Reject);
    broker
        .set_default_reject_message("RMS: synthetic margin shortfall")
        .unwrap();
    assert_eq!(
        broker.default_reject_message(),
        "RMS: synthetic margin shortfall"
    );
    assert_value_error(
        &broker.set_default_reject_message("  ").unwrap_err(),
        "must not be blank",
    );
    let client = broker.client().unwrap();
    // The place itself is acknowledged; the book says rejected.
    let id = client.place_order(limit_buy(1, "100")).await.unwrap();
    let book = client.orders().await.unwrap();
    assert_eq!(book[0].order_id.as_ref().unwrap().as_str(), id);
    assert_eq!(book[0].status, Some(OrderStatus::Rejected));
    assert_eq!(
        book[0].reject_reason.as_ref().unwrap().as_str(),
        "RMS: synthetic margin shortfall"
    );
}

#[tokio::test]
async fn modify_cancel_and_exit_apply_to_the_book_or_answer_the_documented_refusals() {
    let broker = broker().await;
    let client = broker.client().unwrap();
    let id = client.place_order(limit_buy(10, "100")).await.unwrap();
    let modify = || {
        ModifyOrderParams::new(Exchange::Nse, "SBIN-EQ", 12, OrderType::Limit, Product::Mis)
            .price(dec("100.5"))
    };
    assert_eq!(client.modify_order(&id, modify()).await.unwrap(), id);
    let order = &broker.orders()[0];
    assert_eq!((order.quantity, order.price), (12, Some(dec("100.5"))));

    let err = client.modify_order("NOPE", modify()).await.unwrap_err();
    assert_eq!(order_rejected_text(&err), "Order not found to Modify");
    let err = client.exit_order(&id, Product::Co).await.unwrap_err();
    assert_eq!(
        order_rejected_text(&err),
        "order is not a cover or bracket order"
    );
    let err = client.exit_order("NOPE", Product::Co).await.unwrap_err();
    assert_eq!(order_rejected_text(&err), "Order not found to Exit");

    assert_eq!(client.cancel_order(&id).await.unwrap(), id);
    assert_eq!(broker.orders()[0].status, "CANCELED");
    let err = client.cancel_order(&id).await.unwrap_err();
    assert_eq!(order_rejected_text(&err), "order is not open to cancel");
    let err = client.modify_order(&id, modify()).await.unwrap_err();
    assert_eq!(order_rejected_text(&err), "order is not open to modify");
    let err = client.cancel_order("NOPE").await.unwrap_err();
    assert_eq!(order_rejected_text(&err), "Order not found to Cancel");

    // A cover order exits whole.
    let cover = PlaceOrderParams::new(
        Exchange::Nse,
        "SBIN-EQ",
        3,
        TransactionType::Buy,
        Product::Co,
        OrderType::Limit,
    )
    .price(dec("100"))
    .book_loss_price(dec("2"));
    let cover_id = client.place_order(cover).await.unwrap();
    client.exit_order(&cover_id, Product::Co).await.unwrap();
    let exited = broker
        .orders()
        .into_iter()
        .find(|o| o.id == cover_id)
        .unwrap();
    assert_eq!(exited.status, "CANCELED");
    let err = client.exit_order(&cover_id, Product::Co).await.unwrap_err();
    assert_eq!(order_rejected_text(&err), "order is not open to exit");
}

// ----- GTT and OCO -----

fn gtt(trigger: &str) -> PlaceGttParams {
    PlaceGttParams::new(
        Exchange::Nse,
        "SBIN-EQ",
        GttAlertType::LtpBelow,
        5,
        TransactionType::Buy,
        Product::Cnc,
        OrderType::Limit,
    )
    .trigger_value(dec(trigger))
    .price(dec("95"))
    .tag("synthetic-gtt")
}

#[tokio::test]
async fn gtts_are_placed_modified_triggered_and_cancelled() {
    let broker = broker().await;
    let client = broker.client().unwrap();
    assert_eq!(client.gtt_alert_types().await.unwrap(), ["ATP", "LTP"]);
    assert!(client.pending_gtts().await.unwrap().is_empty());
    let first = client.place_gtt(gtt("96")).await.unwrap();
    let second = client.place_gtt(gtt("90")).await.unwrap();
    assert_ne!(first, second);
    let pending = client.pending_gtts().await.unwrap();
    assert_eq!(pending.len(), 2);
    assert!(!pending[0].is_oco());
    assert_eq!(pending[0].alert_id.as_ref().unwrap().as_str(), first);
    assert_eq!(pending[0].quantity, Some(5));
    assert_eq!(pending[0].trigger_value, Some(dec("96.00")));

    let changed = ModifyGttParams::new(
        Exchange::Nse,
        "SBIN-EQ",
        GttAlertType::LtpBelow,
        7,
        TransactionType::Buy,
        Product::Cnc,
        OrderType::Limit,
    )
    .trigger_value(dec("97"))
    .price(dec("95"))
    .tag("synthetic-gtt")
    .validity(Validity::Day)
    .alert_validity(GttValidity::Gtt);
    assert_eq!(client.modify_gtt(&first, changed).await.unwrap(), first);
    assert_eq!(client.pending_gtts().await.unwrap()[0].quantity, Some(7));
    let other_type = ModifyGttParams::new(
        Exchange::Nse,
        "SBIN-EQ",
        GttAlertType::LtpAbove,
        7,
        TransactionType::Buy,
        Product::Cnc,
        OrderType::Limit,
    )
    .trigger_value(dec("97"))
    .price(dec("95"))
    .tag("synthetic-gtt")
    .validity(Validity::Day)
    .alert_validity(GttValidity::Gtt);
    let err = client.modify_gtt(&first, other_type).await.unwrap_err();
    assert_eq!(order_rejected_text(&err), "ai_t cannot be modified");

    let order_id = broker.trigger_gtt(&first).unwrap();
    let order = broker
        .orders()
        .into_iter()
        .find(|o| o.id == order_id)
        .unwrap();
    assert_eq!((order.status.as_str(), order.quantity), ("OPEN", 7));
    let book = client.orders().await.unwrap();
    assert_eq!(
        book[0].raw().get("add_ord_id"),
        Some(&RawValue::String(first.clone()))
    );
    let triggered = client.triggered_gtts().await.unwrap();
    assert_eq!(triggered.len(), 1);
    assert_eq!(triggered[0].alert_id.as_ref().unwrap().as_str(), first);
    assert!(triggered[0].norentm.is_some());
    assert_eq!(client.pending_gtts().await.unwrap().len(), 1);

    let err = client.cancel_gtt(&first).await.unwrap_err();
    assert_eq!(order_rejected_text(&err), "GTT not found to Cancel");
    assert_eq!(client.cancel_gtt(&second).await.unwrap(), second);
    assert!(client.pending_gtts().await.unwrap().is_empty());
    assert_value_error(&broker.trigger_gtt(&second).unwrap_err(), "no pending GTT");
}

fn oco_legs() -> (OcoLeg, OcoLeg) {
    (
        OcoLeg::new()
            .trigger_value(dec("95"))
            .price(dec("94.5"))
            .order_type(OrderType::Limit),
        OcoLeg::new()
            .trigger_value(dec("110"))
            .price(dec("110"))
            .order_type(OrderType::Limit),
    )
}

#[tokio::test]
async fn ocos_are_placed_modified_and_cancelled_but_never_triggered() {
    let broker = broker().await;
    let client = broker.client().unwrap();
    let (stop, target) = oco_legs();
    let place = PlaceOcoParams::new(
        Exchange::Nse,
        "SBIN-EQ",
        TransactionType::Sell,
        4,
        Product::Cnc,
        stop,
        target,
    )
    .tag("synthetic-oco");
    let id = client.place_oco(place).await.unwrap();
    let pending = client.pending_gtts().await.unwrap();
    assert_eq!(pending.len(), 1);
    assert!(pending[0].is_oco());
    let stop_side = pending[0].stop_loss().unwrap();
    let target_side = pending[0].target().unwrap();
    assert_eq!(stop_side.trigger_value, dec("95.00"));
    assert_eq!(stop_side.leg.price, Some(dec("94.50")));
    assert_eq!(target_side.trigger_value, dec("110.00"));
    assert_eq!(target_side.leg.quantity, Some(4));

    let (stop, target) = oco_legs();
    let modify = || {
        ModifyOcoParams::new(
            Exchange::Nse,
            "SBIN-EQ",
            TransactionType::Sell,
            6,
            Product::Cnc,
            stop.clone(),
            target.clone(),
        )
        .alert_validity(GttValidity::Gtt)
        .validity(Validity::Day)
    };
    assert_eq!(client.modify_oco(&id, modify()).await.unwrap(), id);
    let row = &client.pending_gtts().await.unwrap()[0];
    assert_eq!(row.stop_loss().unwrap().leg.quantity, Some(6));

    let err = broker.trigger_gtt(&id).unwrap_err();
    assert_value_error(&err, "OCO alerts are never triggered");

    assert_eq!(client.cancel_oco(&id).await.unwrap(), id);
    assert!(client.pending_gtts().await.unwrap().is_empty());
    let triggered = client.triggered_gtts().await.unwrap();
    assert_eq!(triggered.len(), 1);
    assert_eq!(triggered[0].stat.as_ref().unwrap().as_str(), "CANCELLED");
    assert!(triggered[0].is_oco());
    assert_eq!(triggered[0].target().unwrap().trigger_value, dec("110.00"));

    for err in [
        client.cancel_oco(&id).await.unwrap_err(),
        client.modify_oco(&id, modify()).await.unwrap_err(),
        client.cancel_oco("99999").await.unwrap_err(),
    ] {
        assert!(err.is_order_rejected(), "{err:?}");
        let raw = err.as_api().unwrap().raw.clone().unwrap();
        assert_eq!(
            raw.get("stat"),
            Some(&RawValue::String("Invalid Oi".to_owned()))
        );
        assert!(
            raw.get("al_id").is_some() && raw.get("emsg").is_none(),
            "{raw:?}"
        );
    }
}

// ----- market data -----

#[tokio::test]
async fn instruments_serve_search_security_info_quotes_and_chains() {
    let broker = broker().await;
    let expiry = NaiveDate::from_ymd_opt(2026, 12, 31).unwrap();
    for (token, strike, kind) in [
        ("50001", "24000", "CE"),
        ("50002", "24000", "PE"),
        ("50003", "24100", "CE"),
        ("50004", "24100", "PE"),
        ("50005", "24200", "CE"),
    ] {
        broker
            .add_instrument(
                Instrument::new("NFO", token, format!("NIFTY31DEC26{kind}{strike}"))
                    .kind("OPTIDX")
                    .lot_size(75)
                    .expiry(expiry)
                    .strike(dec(strike))
                    .option_type(kind)
                    .underlying("NIFTY")
                    .wire_extra("frzqty", "1800"),
            )
            .unwrap();
    }
    let client = broker.client().unwrap();
    let found = client.search_instruments("sbin").await.unwrap();
    assert_eq!(found.len(), 1);
    assert_eq!(found[0].token.as_ref().unwrap().as_str(), "3045");
    // No match is HTTP 404, which the client reads as an empty list.
    assert!(
        client
            .search_instruments("nothing")
            .await
            .unwrap()
            .is_empty()
    );

    let info = client.security_info(Exchange::Nfo, "50001").await.unwrap();
    assert_eq!(info.strprc, Some(dec("24000.00")));
    assert_eq!(
        info.raw().get("frzqty"),
        Some(&RawValue::String("1800".to_owned()))
    );

    broker
        .set_quote(
            "NSE",
            "3045",
            &[("last_price", "101.10"), ("volume", "1200")],
        )
        .unwrap();
    let quote = client.quote(Exchange::Nse, "3045").await.unwrap();
    assert_eq!(quote.last_price, Some(dec("101.10")));
    assert_eq!(quote.tradingsymbol.as_ref().unwrap().as_str(), "SBIN-EQ");
    assert_eq!(
        quote.raw().get("o"),
        Some(&RawValue::String("0.00".to_owned()))
    );

    let chain = client
        .option_chain(Exchange::Nfo, "NIFTY31DEC26CE24100", dec("24100"), 1)
        .await
        .unwrap();
    let strikes: Vec<_> = chain
        .iter()
        .map(|c| {
            (
                c.strike_price.unwrap(),
                c.option_type.as_ref().unwrap().as_str().to_owned(),
            )
        })
        .collect();
    assert_eq!(
        strikes,
        [
            (dec("24000.00"), "CE".to_owned()),
            (dec("24000.00"), "PE".to_owned()),
            (dec("24100.00"), "CE".to_owned()),
            (dec("24100.00"), "PE".to_owned()),
        ]
    );
}

#[tokio::test]
async fn setters_refuse_unknown_fields_and_values_that_are_not_numbers() {
    let broker = broker().await;
    assert_value_error(
        &broker
            .set_quote("NSE", "3045", &[("last_prise", "1")])
            .unwrap_err(),
        "unknown quote field",
    );
    assert_value_error(
        &broker
            .set_quote("NSE", "3045", &[("last_price", "abc")])
            .unwrap_err(),
        "must be a number",
    );
    let err = broker
        .set_candles("NSE", "3045", vec![candle(&[("opne", "1")])])
        .unwrap_err();
    assert_value_error(&err, "unknown candle field");
    let err = broker
        .set_candles("NSE", "3045", vec![candle(&[("close", "x")])])
        .unwrap_err();
    assert_value_error(&err, "must be a number");
    assert_value_error(
        &broker
            .add_instrument(Instrument::new("NSE", "", "X"))
            .unwrap_err(),
        "needs an exchange, a token and a symbol",
    );
    assert_value_error(
        &broker
            .add_instrument(Instrument::new("NSE", "1", "X").tick_size(Decimal::ZERO))
            .unwrap_err(),
        "tick size must be a positive number",
    );
    let err = broker
        .set_positions(vec![
            Payload::new()
                .with("exch", "NSE")
                .with("tsym", "SBIN-EQ")
                .with("prd", "MIS")
                .with("netqty", "1.5"),
        ])
        .unwrap_err();
    assert_value_error(&err, "must be a whole number");
    assert_value_error(
        &broker.set_reply("Holdings", "\"text\"").unwrap_err(),
        "JSON object or array",
    );
    assert_value_error(
        &broker.set_reply(" ", "{}").unwrap_err(),
        "must not be empty",
    );
    let err = broker
        .fail_next(
            "GetQuotes",
            Drill::ServerError {
                status: 404,
                json: false,
            },
        )
        .unwrap_err();
    assert_value_error(&err, "500 to 599");
    // Nothing was set by a refused call: the quote is still unknown.
    let client = broker.client().unwrap();
    let err = client.quote(Exchange::Nse, "3045").await.unwrap_err();
    assert!(err.is_api(), "{err:?}");
}

#[tokio::test]
async fn account_state_is_served_as_the_test_set_it() {
    let broker = broker().await;
    broker.set_funds(&[("cash", "250000.50")]).unwrap();
    broker
        .set_user(&[
            ("uname", "Synthetic Trader"),
            ("email", "synthetic@example.invalid"),
        ])
        .unwrap();
    broker
        .set_holdings(vec![Payload::new().with("holdqty", 7).with(
            "exch_tsym",
            vec![Value::from(
                    Payload::new()
                        .with("exch", "NSE")
                        .with("tsym", "SBIN-EQ")
                        .with("token", "3045"),
                )],
        )])
        .unwrap();
    broker
        .set_positions(vec![
            Payload::new()
                .with("exch", "NSE")
                .with("tsym", "SBIN-EQ")
                .with("prd", "MIS")
                .with("netqty", "-3")
                .with("netavgprc", "100"),
        ])
        .unwrap();
    let client = broker.client().unwrap();
    assert_eq!(client.margins().await.unwrap().cash, Some(dec("250000.50")));
    let profile = client.profile().await.unwrap();
    assert_eq!(profile.uname.unwrap().as_str(), "Synthetic Trader");
    let holdings = client.holdings(HoldingsOptions::default()).await.unwrap();
    assert_eq!(holdings[0].holdqty, Some(7));
    assert_eq!(holdings[0].instruments.len(), 1);
    let positions = client.positions().await.unwrap();
    assert_eq!(positions[0].net_quantity, Some(-3));
    assert_eq!(positions[0].cfsellqty, Some(3));
    assert_eq!(positions[0].product, Some(Product::Mis));
    // A buy fill against the carried short position.
    let id = client.place_order(limit_buy(3, "90")).await.unwrap();
    broker.fill(&id, dec("90"), None).unwrap();
    let positions = client.positions().await.unwrap();
    assert_eq!(positions[0].net_quantity, Some(0));
    assert_eq!(positions[0].realized_pnl, Some(dec("30.00")));
}

#[tokio::test]
async fn candles_are_newest_first_and_filtered_to_the_range() {
    let broker = broker().await;
    broker
        .set_candles(
            "NSE",
            "3045",
            vec![
                candle(&[
                    ("time", "2026-12-01T09:15:00+05:30"),
                    ("close", "100"),
                    ("volume", "10"),
                ]),
                candle(&[("time", "2026-12-01T09:16:00+05:30"), ("close", "101")]),
                candle(&[("time", "2026-12-01T09:17:00+05:30"), ("close", "102")]),
                candle(&[("close", "99")]),
            ],
        )
        .unwrap();
    let client = broker.client().unwrap();
    let all = client
        .historical_data(Exchange::Nse, "3045", HistoricalDataOptions::default())
        .await
        .unwrap();
    let closes: Vec<_> = all.iter().map(|c| c.intc.unwrap()).collect();
    assert_eq!(closes, [dec("102"), dec("101"), dec("100"), dec("99")]);
    assert_eq!(all[2].volume, Some(dec("10")));

    let start = DateTime::parse_from_rfc3339("2026-12-01T09:16:00+05:30").unwrap();
    let ranged = client
        .historical_data(
            Exchange::Nse,
            "3045",
            HistoricalDataOptions::default()
                .from(start)
                .to(TimeInput::epoch(start.timestamp())),
        )
        .await
        .unwrap();
    let closes: Vec<_> = ranged.iter().map(|c| c.intc.unwrap()).collect();
    assert_eq!(
        closes,
        [dec("101"), dec("99")],
        "the range, then the untimed candle"
    );

    broker
        .set_candles(
            "NSE",
            "3045",
            vec![
                candle(&[("time", "2026-11-27"), ("close", "98")]),
                candle(&[("time", "2026-11-30"), ("close", "100")]),
                candle(&[("time", "2026-12-01"), ("close", "101")]),
            ],
        )
        .unwrap();
    let days = client
        .daily_history(
            Exchange::Nse,
            "SBIN-EQ",
            NaiveDate::from_ymd_opt(2026, 11, 28).unwrap(),
            NaiveDate::from_ymd_opt(2026, 12, 1).unwrap(),
        )
        .await
        .unwrap();
    let closes: Vec<_> = days.iter().map(|c| c.intc.unwrap()).collect();
    assert_eq!(closes, [dec("101"), dec("100")]);
    // An unknown symbol: no data is an empty list.
    let none = client
        .daily_history(
            Exchange::Nse,
            "NOPE-EQ",
            NaiveDate::from_ymd_opt(2026, 11, 28).unwrap(),
            NaiveDate::from_ymd_opt(2026, 12, 1).unwrap(),
        )
        .await
        .unwrap();
    assert!(none.is_empty());
}

#[tokio::test]
async fn endpoints_without_a_route_say_so_until_a_reply_is_set() {
    let broker = broker().await;
    let client = broker.client().unwrap();
    let err = client
        .request("GetOrderMargin", Payload::new(), RequestOptions::read())
        .await
        .unwrap_err();
    assert!(err.is_api(), "{err:?}");
    let emsg = err.as_api().unwrap().emsg.clone().unwrap();
    assert!(emsg.contains("does not model GetOrderMargin"), "{emsg}");
    assert!(emsg.contains("set a reply"), "{emsg}");
    let err = client
        .request("PlaceMultiOrder", Payload::new(), RequestOptions::write())
        .await
        .unwrap_err();
    assert!(err.is_order_rejected(), "{err:?}");

    broker
        .set_reply("GetOrderMargin", r#"{"stat":"Ok","remarks":"synthetic"}"#)
        .unwrap();
    let reply = client
        .request("GetOrderMargin", Payload::new(), RequestOptions::read())
        .await
        .unwrap();
    let RawValue::Object(o) = reply else {
        panic!("{reply:?}")
    };
    assert_eq!(
        o.get("remarks"),
        Some(&RawValue::String("synthetic".to_owned()))
    );
}

// ----- drills -----

#[tokio::test]
async fn reject_and_session_expired_drills_fire_once() {
    let broker = broker().await;
    let client = broker.client().unwrap();
    broker
        .fail_next(
            "PlaceOrder",
            Drill::Reject("RMS: synthetic block".to_owned()),
        )
        .unwrap();
    let err = client.place_order(limit_buy(1, "100")).await.unwrap_err();
    assert_eq!(order_rejected_text(&err), "RMS: synthetic block");
    assert!(
        broker.orders().is_empty(),
        "a rejected call takes no effect"
    );
    client.place_order(limit_buy(1, "100")).await.unwrap();

    broker.fail_next("Limits", Drill::SessionExpired).unwrap();
    let err = client.margins().await.unwrap_err();
    assert!(err.is_authentication(), "{err:?}");
    client.margins().await.unwrap();
}

#[tokio::test]
async fn timeout_after_send_takes_effect_and_leaves_the_outcome_unknown() {
    let broker = broker().await;
    let client = client_with(&broker, |c| c.read_timeout = Duration::from_millis(200));
    broker
        .fail_next("PlaceOrder", Drill::TimeoutAfterSend)
        .unwrap();
    let err = client.place_order(limit_buy(1, "100")).await.unwrap_err();
    assert!(err.is_order_status_unknown(), "{err:?}");
    assert_eq!(broker.orders().len(), 1, "the order exists");
    assert_eq!(
        broker
            .requests()
            .iter()
            .filter(|r| r.endpoint == "PlaceOrder")
            .count(),
        1,
        "never resent"
    );
}

#[tokio::test]
async fn server_error_drills_by_body_shape() {
    let broker = broker().await;
    let client = broker.client().unwrap();
    let drill = || Drill::ServerError {
        status: 503,
        json: false,
    };
    broker.fail_next("PlaceOrder", drill()).unwrap();
    let err = client.place_order(limit_buy(1, "100")).await.unwrap_err();
    assert!(err.is_order_status_unknown(), "{err:?}");

    broker
        .fail_next(
            "PlaceOrder",
            Drill::ServerError {
                status: 500,
                json: true,
            },
        )
        .unwrap();
    let err = client.place_order(limit_buy(1, "100")).await.unwrap_err();
    assert!(err.is_order_rejected(), "{err:?}");

    // A read is retried: it fails only when every attempt fails.
    let retries = broker.config().max_retries;
    for _ in 0..=retries {
        broker.fail_next("Limits", drill()).unwrap();
    }
    let err = client.margins().await.unwrap_err();
    assert!(err.is_server(), "{err:?}");
    let sent = broker
        .requests()
        .iter()
        .filter(|r| r.endpoint == "Limits")
        .count();
    assert_eq!(sent, retries as usize + 1);
    broker.fail_next("Limits", drill()).unwrap();
    client.margins().await.unwrap();
}

#[tokio::test]
async fn rate_limit_bad_body_and_connect_error_drills() {
    let broker = broker().await;
    let client = client_with(&broker, |c| c.max_retries = 0);
    broker
        .fail_next("PlaceOrder", Drill::RateLimit(Some(Duration::from_secs(2))))
        .unwrap();
    let err = client.place_order(limit_buy(1, "100")).await.unwrap_err();
    let Error::RateLimit(limit) = &err else {
        panic!("{err:?}, want RateLimit")
    };
    assert_eq!(limit.retry_after, Some(Duration::from_secs(2)));
    assert_eq!(limit.api.http_status, Some(429));

    broker.fail_next("Holdings", Drill::BadBody).unwrap();
    let err = client
        .holdings(HoldingsOptions::default())
        .await
        .unwrap_err();
    assert!(err.is_response_parse(), "{err:?}");

    // The connection is reset once the request head arrives: the SDK has written the request, so a read is a
    // network error and a write's outcome is unknown; nothing reached the broker's state or call log.
    let before = broker.requests().len();
    broker.fail_next("Limits", Drill::ConnectError).unwrap();
    let err = client.margins().await.unwrap_err();
    assert!(err.is_network(), "{err:?}");
    broker.fail_next("PlaceOrder", Drill::ConnectError).unwrap();
    let err = client.place_order(limit_buy(1, "100")).await.unwrap_err();
    assert!(err.is_order_status_unknown(), "{err:?}");
    assert_eq!(broker.requests().len(), before);
    assert!(broker.orders().is_empty());
    client.margins().await.unwrap();
}

#[tokio::test]
async fn the_memory_client_maps_the_transport_drills_as_a_real_connection_would() {
    let broker = broker().await;
    let client = broker.memory_client().unwrap();
    // Nothing is sent on a connect error: a definite network error, even for an order.
    broker.fail_next("PlaceOrder", Drill::ConnectError).unwrap();
    let err = client.place_order(limit_buy(1, "100")).await.unwrap_err();
    assert!(err.is_network(), "{err:?}");
    assert!(broker.orders().is_empty());
    broker
        .fail_next("PlaceOrder", Drill::TimeoutAfterSend)
        .unwrap();
    let err = client.place_order(limit_buy(1, "100")).await.unwrap_err();
    assert!(err.is_order_status_unknown(), "{err:?}");
    assert_eq!(broker.orders().len(), 1);
}

#[tokio::test]
async fn requests_are_listed_with_secrets_masked() {
    let broker = broker().await;
    let client = broker.client().unwrap();
    client
        .request(
            "GetOrderMargin",
            Payload::new()
                .with("password", "synthetic-pass")
                .with("note", "Bearer synthetic-bearer"),
            RequestOptions::read(),
        )
        .await
        .unwrap_err();
    let requests = broker.requests();
    let last = requests.last().unwrap();
    assert_eq!(last.endpoint, "GetOrderMargin");
    assert_eq!(
        last.payload.get("password"),
        Some(&RawValue::String("***".to_owned()))
    );
    assert_eq!(
        last.payload.get("note"),
        Some(&RawValue::String("Bearer ***".to_owned()))
    );
    assert_eq!(
        last.payload.get("uid"),
        Some(&RawValue::String("OFFLINE01".to_owned()))
    );
    assert!(!format!("{requests:?}").contains("synthetic-pass"));
}

// ----- the client's own order rate limit -----

#[tokio::test]
async fn the_eleventh_order_in_one_second_waits_or_raises() {
    let broker = broker().await;
    let client = broker.client().unwrap();
    let started = Instant::now();
    for _ in 0..11 {
        client.place_order(limit_buy(1, "100")).await.unwrap();
    }
    assert!(
        started.elapsed() >= Duration::from_millis(500),
        "{:?}",
        started.elapsed()
    );
    assert_eq!(broker.orders().len(), 11);

    let broker = OfflineBroker::start(None).await.unwrap();
    let client = client_with(&broker, |c| c.rate_limit_mode = RateLimitMode::Raise);
    let mut errors = Vec::new();
    for _ in 0..11 {
        if let Err(e) = client.place_order(limit_buy(1, "100")).await {
            errors.push(e);
        }
    }
    assert_eq!(errors.len(), 1);
    assert!(errors[0].is_rate_limit(), "{:?}", errors[0]);
    let sent = broker
        .requests()
        .iter()
        .filter(|r| r.endpoint == "PlaceOrder")
        .count();
    assert_eq!(sent, 10);
}

// ----- the in-memory form -----

async fn flow(broker: &OfflineBroker, client: &AsyncTradeSmart) -> Vec<String> {
    broker
        .set_quote("NSE", "3045", &[("last_price", "101.10")])
        .unwrap();
    let quote = client.quote(Exchange::Nse, "3045").await.unwrap();
    let id = client.place_order(limit_buy(2, "100")).await.unwrap();
    broker.fill(&id, dec("100"), None).unwrap();
    let order = client.orders().await.unwrap().remove(0);
    vec![
        quote.last_price.unwrap().to_string(),
        quote.tradingsymbol.unwrap().as_str().to_owned(),
        format!("{:?}", order.status),
        format!("{:?}", order.filled_quantity),
        format!("{:?}", order.average_price),
    ]
}

#[tokio::test]
async fn the_memory_client_and_the_loopback_client_give_equal_results() {
    let one = broker().await;
    let loopback = flow(&one, &one.client().unwrap()).await;
    let two = broker().await;
    let memory = flow(&two, &two.memory_client().unwrap()).await;
    assert_eq!(loopback, memory);
    assert_eq!(
        loopback,
        [
            "101.10",
            "SBIN-EQ",
            "Some(Complete)",
            "Some(2)",
            "Some(100.00)"
        ]
    );
}

#[cfg(feature = "blocking")]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_blocking_client_is_built_from_the_client_options() {
    let broker = broker().await;
    let (id, options) = (broker.client_id().to_owned(), broker.client_options());
    let order_id = tokio::task::spawn_blocking(move || {
        let client = tradesmart::TradeSmart::new(id, options).unwrap();
        client.place_order(limit_buy(1, "100")).unwrap()
    })
    .await
    .unwrap();
    assert_eq!(broker.orders()[0].id, order_id);
}

#[tokio::test]
async fn close_makes_existing_memory_clients_fail_and_books_nothing() {
    let broker = broker().await;
    let client = broker.memory_client().unwrap();
    client.margins().await.unwrap();
    broker.close().await;
    let err = client.place_order(limit_buy(1, "100")).await.unwrap_err();
    assert!(err.is_configuration(), "{err:?}");
    assert!(err.to_string().contains("closed"), "{err}");
    assert!(broker.orders().is_empty());
}

#[tokio::test]
async fn a_close_dropped_mid_await_still_removes_the_folder_on_drop() {
    let broker = broker().await;
    let folder = broker.config().instruments_dir.unwrap();
    {
        // Exactly one poll on this single-threaded runtime: the server task cannot run in between, so close() is
        // still waiting for it when its future is dropped.
        let mut close = std::pin::pin!(broker.close());
        let first = std::future::poll_fn(|cx| {
            std::task::Poll::Ready(std::future::Future::poll(close.as_mut(), cx))
        })
        .await;
        assert!(first.is_pending(), "close() finished in one poll");
    }
    assert!(folder.is_dir(), "the cancelled close() removed nothing yet");
    drop(broker);
    assert!(!folder.exists(), "Drop removes the folder");
}

#[tokio::test]
async fn close_is_idempotent_and_refuses_new_clients() {
    let broker = broker().await;
    let folder = broker.config().instruments_dir.unwrap();
    assert!(folder.is_dir());
    broker.close().await;
    broker.close().await;
    assert!(!folder.exists());
    assert!(broker.client().is_err());
    assert!(broker.memory_client().is_err());
}

#[tokio::test]
async fn a_stream_of_the_broker_gets_ticks_and_order_updates_until_close() {
    let broker = broker().await;
    assert_eq!(
        broker.config().instruments_dir.as_deref(),
        Some(broker.instruments_dir())
    );
    let seen = std::sync::Arc::new(std::sync::Mutex::new(Vec::<String>::new()));
    let record = seen.clone();
    let options =
        tradesmart::StreamOptions::default().on_message(move |m: tradesmart::StreamMessage| {
            record.lock().unwrap().push(m.message_type().to_owned());
            async {}
        });
    let stream = broker.stream(options).unwrap();
    stream.start().await.unwrap();
    // The order subscription has no acknowledgement; the touchline's `tk` after it shows the broker has it.
    stream.subscribe_orders().await.unwrap();
    stream
        .subscribe_touchline(&["NSE|3045".parse().unwrap()])
        .await
        .unwrap();
    let count = |t: &str| seen.lock().unwrap().iter().filter(|m| *m == t).count();
    let deadline = Instant::now() + Duration::from_secs(5);
    while count("tk") == 0 {
        assert!(Instant::now() < deadline, "no tk");
        tokio::time::sleep(Duration::from_millis(5)).await;
    }
    broker
        .tick("NSE", "3045", &[("last_price", "101")])
        .unwrap();
    broker
        .client()
        .unwrap()
        .place_order(limit_buy(1, "100"))
        .await
        .unwrap();
    while count("tf") == 0 || count("om") < 2 {
        assert!(
            Instant::now() < deadline,
            "no tf or om: {:?}",
            seen.lock().unwrap()
        );
        tokio::time::sleep(Duration::from_millis(5)).await;
    }
    assert_value_error(
        &broker
            .tick("NSE", "3045", &[("last_prize", "1")])
            .unwrap_err(),
        "last_prize",
    );
    let folder = broker.instruments_dir().to_path_buf();
    broker.close().await;
    assert_eq!(stream.state(), tradesmart::StreamState::Closed);
    assert!(!folder.exists());
    assert_value_error(
        &broker
            .stream(tradesmart::StreamOptions::default())
            .unwrap_err(),
        "closed",
    );
}
