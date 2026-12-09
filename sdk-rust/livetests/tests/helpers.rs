//! Offline tests of the live suite's own helpers (the opt-in, the lock, the recorder, the contract selection and the
//! tick counters). They need no network, no login and no credential; the gates run them with `cargo test -p livetests
//! --locked --test helpers`; the live cases themselves are in `live.rs` (its own main) and only run behind
//! `TRADESMART_LIVE_TESTS=1`.
#![allow(
    dead_code,
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::panic,
    clippy::indexing_slicing,
    clippy::print_stdout,
    clippy::print_stderr
)]

mod lock;
mod recorder;
mod support;

use std::collections::HashMap;

use chrono::{DateTime, FixedOffset, NaiveDate};
use serde_json::{Map, Value, json};
use tradesmart::{Error, Exchange, ScripMatch};

use support::{Contract, Ist};

fn env_of<'a>(pairs: &'a [(&'a str, &'a str)]) -> impl Fn(&str) -> Option<String> + 'a {
    move |key| {
        pairs
            .iter()
            .find(|(k, _)| *k == key)
            .map(|(_, v)| (*v).to_owned())
    }
}

// ---- the opt-in ----

#[test]
fn the_suite_refuses_to_run_without_the_opt_in() {
    assert!(support::opt_in_refusal(env_of(&[])).is_some());
    assert!(support::opt_in_refusal(env_of(&[("TRADESMART_LIVE_TESTS", "")])).is_some());
    assert!(support::opt_in_refusal(env_of(&[("TRADESMART_LIVE_TESTS", "0")])).is_some());
    // Exactly 1: "true" or " 1" is not the owner's opt-in.
    assert!(support::opt_in_refusal(env_of(&[("TRADESMART_LIVE_TESTS", "true")])).is_some());
    assert!(support::opt_in_refusal(env_of(&[("TRADESMART_LIVE_TESTS", " 1")])).is_some());
    assert_eq!(
        support::opt_in_refusal(env_of(&[("TRADESMART_LIVE_TESTS", "1")])),
        None
    );
    let why = support::opt_in_refusal(env_of(&[])).unwrap();
    assert!(why.contains("TRADESMART_LIVE_TESTS"), "{why}");
}

#[test]
fn the_order_opt_ins_do_not_open_the_read_only_suite() {
    let env = env_of(&[
        ("TRADESMART_LIVE_ORDER_TESTS", "1"),
        ("TRADESMART_LIVE_ORDER_FUNDED", "1"),
    ]);
    assert!(support::opt_in_refusal(env).is_some());
}

// ---- the lock ----

#[test]
fn a_second_live_run_is_refused_while_the_first_holds_the_lock() {
    let dir = tempfile::tempdir().unwrap();
    let first = lock::take(dir.path()).unwrap();
    let refused = lock::take(dir.path()).unwrap_err();
    assert!(refused.contains("another live run"), "{refused}");
    assert!(refused.contains(lock::LOCK_FILE_NAME), "{refused}");
    drop(first);
    // Released: the next run can take it, and it removes the file again.
    let again = lock::take(dir.path()).unwrap();
    drop(again);
    assert!(!dir.path().join(lock::LOCK_FILE_NAME).exists());
}

#[test]
fn a_lock_in_a_missing_folder_is_an_error_not_a_panic() {
    let dir = tempfile::tempdir().unwrap();
    let missing = dir.path().join("nope");
    assert!(lock::take(&missing).is_err());
}

// ---- the recorder ----

#[test]
fn account_id_keys_are_found_in_any_case_with_or_without_underscores() {
    for key in [
        "client_id",
        "clientId",
        "CLIENTID",
        "user_id",
        "userId",
        "account_id",
        "accountId",
        "uid",
        "UID",
        "actid",
        "Actid",
    ] {
        assert!(recorder::is_id_key(key), "{key}");
    }
    for key in [
        "token",
        "uname",
        "ms",
        "client",
        "id",
        "account",
        "user_name",
    ] {
        assert!(!recorder::is_id_key(key), "{key}");
    }
}

fn raw_of(wire: &str) -> tradesmart::RawObject {
    ScripMatch::from_wire(wire).unwrap().raw().clone()
}

#[test]
fn a_shape_has_types_and_lengths_never_values() {
    let raw = raw_of(
        r#"{"exch":"NSE","token":"22","lots":5,"flag":true,"none":null,"list":[{"a":"x"},{"a":"y"}],"empty":[],"nested":{"k":"v"}}"#,
    );
    let shape = recorder::shape_of_object(&raw, &[]);
    assert_eq!(shape["exch"], json!("string"));
    assert_eq!(shape["lots"], json!("number"));
    assert_eq!(shape["flag"], json!("boolean"));
    assert_eq!(shape["none"], json!("null"));
    assert_eq!(shape["list"], json!(["length 2", {"a": "string"}]));
    assert_eq!(shape["empty"], json!(["empty"]));
    assert_eq!(shape["nested"], json!({"k": "string"}));
    let text = shape.to_string();
    for value in ["NSE", "\"22\"", "\"x\"", "\"v\""] {
        assert!(!text.contains(value), "a value leaked into {text}");
    }
}

#[test]
fn account_ids_in_a_shape_become_matches_of_the_runs_own_ids() {
    let raw = raw_of(r#"{"uid":"OWN1","actid":"OTHER","client_id":"own1","name":"n"}"#);
    let own = vec!["OWN1".to_owned()];
    let shape = recorder::shape_of_object(&raw, &own);
    assert_eq!(shape["uid_matches"], json!(true));
    assert_eq!(shape["client_id_matches"], json!(true), "case ignored");
    assert_eq!(shape["actid_matches"], json!(false));
    assert!(shape.get("uid").is_none() && shape.get("actid").is_none());
    assert!(!shape.to_string().contains("OWN1") && !shape.to_string().contains("OTHER"));
}

#[test]
fn a_deep_shape_stops_instead_of_recursing_forever() {
    let mut wire = String::from("1");
    for _ in 0..40 {
        wire = format!("{{\"k\":{wire}}}");
    }
    let shape = recorder::shape_of_object(&raw_of(&wire), &[]);
    assert!(shape.to_string().contains("<too deep>"));
}

#[test]
fn a_record_line_reduces_account_ids_and_keeps_the_rest() {
    let mut data = Map::new();
    data.insert("ms".into(), json!(12));
    data.insert("account_id".into(), json!("OWN1"));
    data.insert("uid".into(), json!("someone-else"));
    data.insert("test".into(), json!("overridden"));
    data.insert("at_ms".into(), json!("overridden"));
    let own = vec!["own1".to_owned()];
    let line = recorder::record_line(1_700_000_000_123, "profile", &data, &own);
    assert_eq!(line["test"], json!("profile"));
    assert_eq!(line["at_ms"], json!(1_700_000_000_123_u64));
    assert_eq!(line["ms"], json!(12));
    assert_eq!(line["account_id_matches"], json!(true));
    assert_eq!(line["uid_matches"], json!(false));
    let text = line.to_string();
    assert!(
        !text.contains("own1") && !text.contains("someone-else"),
        "{text}"
    );
}

#[test]
fn records_are_appended_as_json_lines_in_a_created_folder() {
    let dir = tempfile::tempdir().unwrap();
    let folder = dir.path().join("deeper").join(".live-results");
    recorder::append_record(&folder, &json!({"test": "a", "ms": 1})).unwrap();
    recorder::append_record(&folder, &json!({"test": "b", "ms": 2})).unwrap();
    let text = std::fs::read_to_string(folder.join(recorder::RESULTS_FILE_NAME)).unwrap();
    let lines: Vec<Value> = text
        .lines()
        .map(|l| serde_json::from_str(l).unwrap())
        .collect();
    assert_eq!(lines.len(), 2);
    assert_eq!(lines[1]["test"], json!("b"));
}

#[test]
fn results_go_to_the_workspaces_live_results_folder() {
    let folder = recorder::results_folder();
    assert_eq!(folder.file_name().unwrap(), ".live-results");
    assert!(folder.parent().unwrap().join("Cargo.toml").is_file());
}

// ---- error kinds ----

/// A client with no token: its first call fails with the SDK's own "No access token" configuration error, before
/// anything is sent.
fn tokenless_client() -> tradesmart::TradeSmart {
    tradesmart::TradeSmart::new("U1", tradesmart::ClientOptions::default()).unwrap()
}

#[test]
fn a_missing_token_counts_as_no_login() {
    let err: Error = tokenless_client().profile().unwrap_err();
    assert!(support::is_no_login(&err), "{err}");
}

#[test]
fn another_error_is_not_a_missing_login() {
    // Refused input is not a missing login: an attended run with a broken setup must fail, not skip. A count outside
    // 1 to 50 is refused before anything is sent, so this test never reaches the network (an empty order id would be
    // sent: reads pass ids through, contract §2.3).
    let client = tradesmart::TradeSmart::new(
        "U1",
        tradesmart::ClientOptions::default().access_token("synthetic-token"),
    )
    .unwrap();
    let err = client
        .option_chain(tradesmart::Exchange::Nfo, "NIFTY", 25_000, 51)
        .unwrap_err();
    assert!(err.is_request_validation(), "{err}");
    assert!(!support::is_no_login(&err), "{err}");
}

#[test]
fn only_the_chains_no_contract_refusal_counts_as_no_contract() {
    let err = tokenless_client().profile().unwrap_err();
    assert!(!support::is_no_contract(&err), "{err}");
    let refusal =
        "no option contracts for symbol \"NIFTY\" on NFO expiring the nearest unexpired expiry";
    // The text alone is not enough: the SDK raises it as a request validation error.
    assert!(support::is_no_contract_kind(true, refusal));
    assert!(!support::is_no_contract_kind(false, refusal));
    assert!(!support::is_no_contract_kind(true, "order rejected"));
}

#[test]
fn market_hours_are_weekdays_from_0915_to_1530_ist() {
    // 2026-12-08 is a Tuesday; the 11th a Friday, the 12th a Saturday, the 13th a Sunday.
    assert!(support::in_market_hours(at(2026, 12, 8, 9, 15)));
    assert!(!support::in_market_hours(at(2026, 12, 8, 9, 14)));
    assert!(support::in_market_hours(at(2026, 12, 8, 15, 29)));
    assert!(!support::in_market_hours(at(2026, 12, 8, 15, 30)));
    assert!(support::in_market_hours(at(2026, 12, 11, 10, 0)));
    assert!(!support::in_market_hours(at(2026, 12, 12, 10, 0)));
    assert!(!support::in_market_hours(at(2026, 12, 13, 10, 0)));
}

#[test]
fn a_strike_is_read_from_strike_price_or_strike() {
    let nfo = Contract::from_columns(|name| (name == "StrikePrice").then(|| "24000".to_owned()));
    assert_eq!(nfo.strike, "24000");
    let bfo = Contract::from_columns(|name| (name == "Strike").then(|| " 81000 ".to_owned()));
    assert_eq!(bfo.strike, "81000");
    let both = Contract::from_columns(|name| match name {
        "StrikePrice" => Some("1".to_owned()),
        "Strike" => Some("2".to_owned()),
        _ => None,
    });
    assert_eq!(both.strike, "1", "StrikePrice wins, as in the SDK");
    let blank = Contract::from_columns(|name| match name {
        "StrikePrice" => Some("  ".to_owned()),
        "Strike" => Some("3".to_owned()),
        _ => None,
    });
    assert_eq!(blank.strike, "3");
}

#[test]
fn market_hours_skips_are_counted_apart_and_the_verdict_needs_a_pass() {
    let mut summary = support::Summary::default();
    summary.pass();
    summary.skip();
    summary.market_skip();
    assert_eq!(
        summary.line(),
        "live suite: 1 passed, 1 skipped, 1 skipped in market hours (no tick), 0 failed"
    );
    assert_eq!(summary.verdict(), Ok(()));

    let mut failed = support::Summary::default();
    failed.pass();
    failed.fail();
    assert!(failed.verdict().unwrap_err().contains("1 failed"));

    // Nothing passed with the opt-in on: skips alone are not a clean run.
    let mut only_skips = support::Summary::default();
    only_skips.skip();
    only_skips.market_skip();
    assert!(only_skips.verdict().unwrap_err().contains("nothing passed"));
    assert!(support::Summary::default().verdict().is_err());
}

// ---- the contract selection ----

fn contract(
    instrument: &str,
    symbol: &str,
    expiry: &str,
    strike: &str,
    kind: &str,
    ts: &str,
) -> Contract {
    Contract {
        instrument: instrument.into(),
        symbol: symbol.into(),
        token: format!("tk-{ts}"),
        expiry: expiry.into(),
        strike: strike.into(),
        option_type: kind.into(),
        tradingsymbol: ts.into(),
    }
}

fn at(y: i32, m: u32, d: u32, h: i64, min: i64) -> Ist {
    Ist {
        date: NaiveDate::from_ymd_opt(y, m, d).unwrap(),
        seconds: h * 3600 + min * 60,
    }
}

#[test]
fn the_ist_clock_is_utc_plus_five_thirty() {
    assert_eq!(Ist::from_epoch(0), at(1970, 1, 1, 5, 30));
    // 2026-12-04 18:30:00 UTC is 2026-12-05 00:00 IST.
    let utc = NaiveDate::from_ymd_opt(2026, 12, 4)
        .unwrap()
        .and_hms_opt(18, 30, 0)
        .unwrap()
        .and_utc()
        .timestamp();
    assert_eq!(Ist::from_epoch(utc), at(2026, 12, 5, 0, 0));
}

#[test]
fn a_contract_trades_until_its_expiry_days_close() {
    let expiry = NaiveDate::from_ymd_opt(2026, 12, 8).unwrap();
    assert!(support::trading(
        &Exchange::Nfo,
        expiry,
        at(2026, 12, 8, 15, 29)
    ));
    assert!(!support::trading(
        &Exchange::Nfo,
        expiry,
        at(2026, 12, 8, 15, 30)
    ));
    assert!(support::trading(
        &Exchange::Nfo,
        expiry,
        at(2026, 12, 7, 23, 0)
    ));
    assert!(!support::trading(
        &Exchange::Nfo,
        expiry,
        at(2026, 12, 9, 0, 1)
    ));
    assert!(support::trading(
        &Exchange::Mcx,
        expiry,
        at(2026, 12, 8, 23, 0)
    ));
    assert!(support::trading(
        &Exchange::Cds,
        expiry,
        at(2026, 12, 8, 12, 0)
    ));
    assert!(!support::trading(
        &Exchange::Cds,
        expiry,
        at(2026, 12, 8, 13, 0)
    ));
    // An exchange without a known close has no contract that counts.
    assert!(!support::trading(
        &Exchange::Nse,
        expiry,
        at(2026, 12, 1, 9, 0)
    ));
}

#[test]
fn the_nearest_nifty_future_is_the_unexpired_one_with_the_earliest_expiry() {
    let contracts = vec![
        contract("FUTIDX", "NIFTY", "25-Dec-2026", "", "", "NIFTY25DECFUT"),
        contract("FUTIDX", "NIFTY", "29-Dec-2026", "", "", "NIFTY29DECFUT"),
        contract("FUTIDX", "NIFTY", "01-Dec-2026", "", "", "NIFTY01DECFUT"),
        contract(
            "FUTIDX",
            "BANKNIFTY",
            "10-Dec-2026",
            "",
            "",
            "BANKNIFTY10DECFUT",
        ),
        contract(
            "OPTIDX",
            "NIFTY",
            "10-Dec-2026",
            "24000",
            "CE",
            "NIFTY10DEC24000CE",
        ),
    ];
    let now = at(2026, 12, 8, 10, 0);
    let picked = support::nearest_future(&contracts, &Exchange::Nfo, "nifty", now).unwrap();
    assert_eq!(picked.contract.tradingsymbol, "NIFTY25DECFUT");
    assert_eq!(
        picked.expiry,
        NaiveDate::from_ymd_opt(2026, 12, 25).unwrap()
    );
    assert!(support::nearest_future(&contracts, &Exchange::Nfo, "FINNIFTY", now).is_none());
}

#[test]
fn the_option_is_a_call_of_the_nearest_expiry_at_the_middle_strike() {
    let contracts = vec![
        contract("OPTIDX", "NIFTY", "10-Dec-2026", "24000", "CE", "A24000CE"),
        contract("OPTIDX", "NIFTY", "10-Dec-2026", "24000", "PE", "A24000PE"),
        contract("OPTIDX", "NIFTY", "10-Dec-2026", "24100", "CE", "A24100CE"),
        contract("OPTIDX", "NIFTY", "10-Dec-2026", "24200", "CE", "A24200CE"),
        contract("OPTIDX", "NIFTY", "17-Dec-2026", "25000", "CE", "B25000CE"),
        contract(
            "OPTIDX",
            "NIFTY",
            "03-Dec-2026",
            "23000",
            "CE",
            "OLD23000CE",
        ),
        contract("OPTIDX", "NIFTY", "10-Dec-2026", "x", "CE", "BADSTRIKE"),
    ];
    let now = at(2026, 12, 8, 10, 0);
    let picked = support::nearest_option(&contracts, &Exchange::Nfo, "NIFTY", now).unwrap();
    assert_eq!(picked.contract.tradingsymbol, "A24100CE");
    assert_eq!(picked.strike.unwrap().to_string(), "24100");
    // An even count takes the upper middle.
    let even = &contracts[..4];
    let picked = support::nearest_option(
        &[
            even[0].clone(),
            even[2].clone(),
            even[3].clone(),
            contracts[4].clone(),
        ],
        &Exchange::Nfo,
        "NIFTY",
        now,
    )
    .unwrap();
    assert_eq!(picked.contract.tradingsymbol, "A24100CE");
}

#[test]
fn a_contract_without_a_token_or_a_readable_expiry_is_never_picked() {
    let mut no_token = contract("FUTIDX", "NIFTY", "25-Dec-2026", "", "", "T1");
    no_token.token = String::new();
    let bad_date = contract("FUTIDX", "NIFTY", "soon", "", "", "T2");
    let now = at(2026, 12, 8, 10, 0);
    assert!(support::nearest_future(&[no_token, bad_date], &Exchange::Nfo, "NIFTY", now).is_none());
}

#[test]
fn the_expiry_month_is_read_in_any_letter_case() {
    let upper = contract("FUTIDX", "NIFTY", "25-DEC-2026", "", "", "UP");
    let now = at(2026, 12, 8, 10, 0);
    assert!(support::nearest_future(&[upper], &Exchange::Nfo, "NIFTY", now).is_some());
}

// ---- equity lookup ----

#[test]
fn the_nse_equity_is_the_eq_series_match_with_a_token() {
    let matches: Vec<ScripMatch> = [
        r#"{"exch":"BSE","tsym":"INFY-EQ","token":"1"}"#,
        r#"{"exch":"NSE","tsym":"INFY-BE","token":"2"}"#,
        r#"{"exch":"NSE","tsym":"INFY-EQ"}"#,
        r#"{"exch":"NSE","tsym":"INFY-EQ","token":"1594"}"#,
    ]
    .iter()
    .map(|w| ScripMatch::from_wire(w).unwrap())
    .collect();
    let found = support::nse_equity(&matches, "INFY");
    assert_eq!(found, Some(("INFY-EQ".to_owned(), "1594".to_owned())));
    assert_eq!(support::nse_equity(&matches, "RELIANCE"), None);
}

// ---- tick counters ----

#[test]
fn touchline_ticks_count_only_feeds_of_the_watched_keys() {
    let ticks = support::TouchlineTicks::new(vec!["NSE|1594".to_owned()]);
    assert!(!ticks.observe_parts(Some("NSE"), Some("999")));
    assert!(!ticks.observe_parts(None, Some("1594")));
    assert!(!ticks.observe_parts(Some("NSE"), None));
    assert_eq!(ticks.ticks(), 0);
    assert!(ticks.observe_parts(Some("NSE"), Some("1594")));
    assert!(ticks.observe_parts(Some("NSE"), Some("1594")));
    assert_eq!(ticks.ticks(), 2);
}

fn ts(sec: i32) -> Option<DateTime<FixedOffset>> {
    Some(DateTime::parse_from_rfc3339(&format!("2026-12-08T10:00:{sec:02}+05:30")).unwrap())
}

#[test]
fn the_first_price_of_a_contract_is_its_acknowledgement_not_a_tick() {
    let ticks = support::ChainTicks::default();
    // No price: nothing. First priced row: the subscription acknowledgement.
    assert!(!ticks.observe_parts("1", false, ts(1)));
    assert!(!ticks.observe_parts("1", true, ts(1)));
    // The same time again is a repeat; a later time is a live tick.
    assert!(!ticks.observe_parts("1", true, ts(1)));
    assert!(ticks.observe_parts("1", true, ts(2)));
    // Another contract has its own acknowledgement.
    assert!(!ticks.observe_parts("2", true, ts(2)));
    assert!(ticks.observe_parts("2", true, None));
    assert_eq!(ticks.ticks(), 2);
}

#[test]
fn a_summary_counts_passes_skips_and_failures() {
    let mut summary = support::Summary::default();
    summary.pass();
    summary.skip();
    summary.skip();
    summary.fail();
    assert_eq!(
        summary.line(),
        "live suite: 1 passed, 2 skipped, 0 skipped in market hours (no tick), 1 failed"
    );
    assert!(!summary.ok());
    let mut clean = support::Summary::default();
    clean.skip();
    assert!(clean.ok());
}

#[test]
fn rows_are_read_by_column_name_into_contracts() {
    let columns: HashMap<&str, &str> = HashMap::from([
        ("Instrument", "OPTIDX"),
        ("Symbol", "NIFTY"),
        ("Token", "77"),
        ("Expiry", "10-Dec-2026"),
        ("StrikePrice", "24000"),
        ("OptionType", "CE"),
        ("TradingSymbol", "NIFTY10DEC24000CE"),
    ]);
    let built = Contract::from_columns(|name| columns.get(name).map(|v| (*v).to_owned()));
    assert_eq!(built.tradingsymbol, "NIFTY10DEC24000CE");
    assert_eq!(built.token, "77");
    // A missing column is empty, and a padded cell is trimmed.
    let sparse = Contract::from_columns(|name| (name == "Symbol").then(|| " NIFTY ".to_owned()));
    assert_eq!(sparse.symbol, "NIFTY");
    assert_eq!(sparse.token, "");
}

// ---- the derived reads' checks ----

fn dec(text: &str) -> rust_decimal::Decimal {
    text.parse().unwrap()
}

#[test]
fn greeks_read_live_must_have_a_known_status_and_finite_values() {
    let fine = [("price", Some(12.5)), ("iv", None), ("delta", Some(-0.4))];
    for status in [
        "ok",
        "near_expiry",
        "expired",
        "price_at_or_below_intrinsic",
        "no_price",
    ] {
        assert!(
            support::greeks_problems(status, &fine, 0.02).is_empty(),
            "{status}"
        );
    }
    let problems = support::greeks_problems("odd", &fine, 0.02);
    assert_eq!(
        problems,
        vec!["status odd is not one of the known statuses"]
    );
    let problems = support::greeks_problems(
        "ok",
        &[("delta", Some(f64::NAN)), ("vega", Some(f64::INFINITY))],
        f64::NEG_INFINITY,
    );
    assert_eq!(
        problems,
        vec![
            "delta is not finite",
            "vega is not finite",
            "years_to_expiry is not finite"
        ]
    );
    // An expired option has zero or negative years: still finite, still fine.
    assert!(support::greeks_problems("expired", &fine, -0.001).is_empty());
}

#[test]
fn greeks_of_an_mcx_option_must_be_black_76_on_the_future_itself() {
    // Options on futures: Black-76, the forward is the underlying future's price (no carry).
    assert!(support::mcx_greeks_problems("black76", Some(6000.0), Some(6000.0)).is_empty());
    assert!(support::mcx_greeks_problems("black76", Some(6000.0), Some(6_000.000_001)).is_empty());
    assert!(support::mcx_greeks_problems("black76", None, Some(6000.0)).is_empty());
    assert!(support::mcx_greeks_problems("black76", Some(6000.0), None).is_empty());
    assert_eq!(
        support::mcx_greeks_problems("black_scholes", Some(6000.0), Some(6000.0)),
        vec!["model black_scholes on MCX, not black76"]
    );
    assert_eq!(
        support::mcx_greeks_problems("black76", Some(6010.0), Some(6000.0)),
        vec!["the forward differs from the underlying price on MCX"]
    );
    // A value that is not finite is reported by `greeks_problems`, not here.
    assert!(support::mcx_greeks_problems("black76", Some(f64::NAN), Some(6000.0)).is_empty());
}

/// The MCX buildup case's future: the nearest unexpired `FUTCOM` row of the symbol (an MCX contract trades until
/// 23:30 IST on its expiry day).
#[test]
fn the_nearest_mcx_future_is_the_unexpired_futcom_row() {
    let contracts = vec![
        contract(
            "FUTCOM",
            "CRUDEOIL",
            "16-Dec-2026",
            "",
            "",
            "CRUDEOIL16DECFUT",
        ),
        contract(
            "FUTCOM",
            "CRUDEOIL",
            "19-Jan-2027",
            "",
            "",
            "CRUDEOIL19JANFUT",
        ),
        contract(
            "FUTCOM",
            "CRUDEOIL",
            "08-Dec-2026",
            "",
            "",
            "CRUDEOIL08DECFUT",
        ),
        contract(
            "OPTFUT",
            "CRUDEOIL",
            "15-Dec-2026",
            "6000",
            "CE",
            "CRUDEOIL15DEC6000CE",
        ),
    ];
    let at_night = at(2026, 12, 8, 23, 0);
    let picked = support::nearest_future(&contracts, &Exchange::Mcx, "CRUDEOIL", at_night).unwrap();
    assert_eq!(picked.contract.tradingsymbol, "CRUDEOIL08DECFUT");
    let after_close = at(2026, 12, 8, 23, 45);
    let picked =
        support::nearest_future(&contracts, &Exchange::Mcx, "CRUDEOIL", after_close).unwrap();
    assert_eq!(picked.contract.tradingsymbol, "CRUDEOIL16DECFUT");
    assert!(support::nearest_future(&contracts, &Exchange::Mcx, "GOLD", at_night).is_none());
}

#[test]
fn a_put_is_never_the_chosen_option() {
    // With the puts counted the middle row would be the put at 200.
    let contracts = vec![
        contract("OPTFUT", "CRUDEOIL", "16-Dec-2026", "100", "CE", "C100CE"),
        contract("OPTFUT", "CRUDEOIL", "16-Dec-2026", "200", "PE", "C200PE"),
        contract("OPTFUT", "CRUDEOIL", "16-Dec-2026", "300", "PE", "C300PE"),
    ];
    let picked = support::nearest_option(
        &contracts,
        &Exchange::Mcx,
        "CRUDEOIL",
        at(2026, 12, 8, 10, 0),
    )
    .unwrap();
    assert_eq!(picked.contract.tradingsymbol, "C100CE");
    assert_eq!(picked.contract.option_type, "CE");
}

#[test]
fn a_snapshot_read_live_must_list_something_in_order_with_sane_analytics() {
    let rows = [
        (dec("100"), "CE"),
        (dec("100"), "PE"),
        (dec("150"), "CE"),
        (dec("150"), "PE"),
    ];
    assert!(
        support::snapshot_problems(&rows, 0, &[Some(dec("0.8")), None], Some(dec("150")))
            .is_empty()
    );
    // Contracts still without values are not a failure: they are listed as missing.
    assert!(support::snapshot_problems(&[], 3, &[None, None], None).is_empty());
    assert_eq!(
        support::snapshot_problems(&[], 0, &[None, None], None),
        vec!["the chain listed no contract at all"]
    );
    let unsorted = [(dec("100"), "PE"), (dec("100"), "CE"), (dec("90"), "CE")];
    assert_eq!(
        support::snapshot_problems(&unsorted, 0, &[], None),
        vec!["rows are not sorted by strike, CE before PE"]
    );
    assert_eq!(
        support::snapshot_problems(&rows, 0, &[Some(dec("-0.1"))], Some(dec("125"))),
        vec![
            "a put-call ratio is negative",
            "the max-pain strike is not among the rows"
        ]
    );
}
