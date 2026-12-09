//! The broker's REST routes: one `jData` call in, one reply out. Sans-IO: the loopback server and the in-memory
//! transport both answer through [`handle`].

use chrono::{DateTime, Days, TimeZone, Utc};
use rust_decimal::Decimal;

use super::drills::Drill;
use super::replies::{
    candle_row, enabled_gtts, eod_record, exit_ack, field, gtt_ack, gtt_row, holding_row,
    limits_reply, login_reply, not_ok, number, option_chain_row, order_ack, order_book_row,
    place_ack, quote_reply, retry_after_seconds, security_info, string, text, triggered_gtt_row,
    user_details,
};
use super::state::{Alert, Book, Outcome, State};
use crate::core::decimal::parse_decimal_text;
use crate::core::jdata::decode_jdata;
use crate::raw::{RawObject, RawValue};
use crate::time_input::IST;

/// The path of the REST base URL: every endpoint is a `POST` to this path, `/` and the endpoint.
pub(crate) const REST_PATH: &str = "/NorenWClientAPIv2";

const NO_DATA: &str = "Error Occurred : 5 \"no data\"";
/// The documented text (two spaces).
const SESSION_EXPIRED: &str = "Session Expired :  Invalid Session Key";

/// What becomes of a call after its reply is built.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Action {
    /// Send the reply.
    Answer,
    /// Never answer: hold the request until the client gives up or the broker closes, then reset the connection.
    Hold,
    /// Reset the connection without an answer.
    Cut,
}

/// One HTTP answer.
#[derive(Debug)]
pub(crate) struct Reply {
    pub(crate) status: u16,
    pub(crate) content_type: &'static str,
    pub(crate) body: Vec<u8>,
    /// The `Retry-After` header, when there is one.
    pub(crate) retry_after: Option<String>,
    pub(crate) action: Action,
}

impl Reply {
    /// `body` as JSON with `status`.
    fn json(body: &RawObject, status: u16) -> Self {
        Self::json_value(&RawValue::Object(body.clone()), status)
    }

    fn json_value(body: &RawValue, status: u16) -> Self {
        Self {
            status,
            content_type: "application/json",
            body: body.to_json_string().into_bytes(),
            retry_after: None,
            action: Action::Answer,
        }
    }

    /// `body` as JSON with HTTP 200.
    fn ok(body: &RawObject) -> Self {
        Self::json(body, 200)
    }

    /// A `Not_Ok` with this status.
    fn not_ok(message: &str, now: DateTime<Utc>, status: u16) -> Self {
        Self::json(&not_ok(message, now), status)
    }

    /// The `Not_Ok` of an unusable request.
    fn invalid(message: &str, now: DateTime<Utc>) -> Self {
        Self::not_ok(&format!("Invalid Input : {message}"), now, 200)
    }

    /// A book reply: the rows, or the documented "no data" `Not_Ok` when there are none.
    fn rows(rows: Vec<RawObject>, now: DateTime<Utc>) -> Self {
        if rows.is_empty() {
            return Self::not_ok(NO_DATA, now, 200);
        }
        Self::json_value(
            &RawValue::Array(rows.into_iter().map(RawValue::Object).collect()),
            200,
        )
    }

    /// An HTML error page, as a gateway or proxy sends it (not JSON).
    fn gateway_page(status: u16, title: &str) -> Self {
        Self {
            status,
            content_type: "text/html",
            body: format!("<html><body><h1>{title}</h1></body></html>").into_bytes(),
            retry_after: None,
            action: Action::Answer,
        }
    }

    /// A plain-text answer (an unknown path).
    pub(crate) fn plain(status: u16, body: &str) -> Self {
        Self {
            status,
            content_type: "text/plain",
            body: body.as_bytes().to_vec(),
            retry_after: None,
            action: Action::Answer,
        }
    }

    fn with_action(action: Action) -> Self {
        Self {
            action,
            ..Self::plain(200, "")
        }
    }
}

/// The first 06:00 IST strictly after `t`: the normal expiry of a login (contract §6.3).
pub(crate) fn next_expiry(t: DateTime<Utc>) -> DateTime<Utc> {
    let local = t.with_timezone(&IST);
    let six = local
        .date_naive()
        .and_hms_opt(6, 0, 0)
        .and_then(|d| IST.from_local_datetime(&d).single());
    let Some(six) = six else {
        return t;
    };
    let expiry = if six > local {
        Some(six)
    } else {
        six.checked_add_days(Days::new(1))
    };
    expiry.map_or(t, |e| e.with_timezone(&Utc))
}

/// `n` random bytes as lower-case hex (synthetic tokens; never a real secret).
pub(crate) fn random_hex(n: usize) -> String {
    use ring::rand::SecureRandom as _;
    let mut bytes = vec![0_u8; n];
    // A failing system generator leaves zeros: the value is only ever a synthetic, broker-local token.
    let _ = ring::rand::SystemRandom::new().fill(&mut bytes);
    bytes.iter().map(|b| format!("{b:02x}")).collect()
}

/// Answers one REST call to `endpoint` with request body `body`: the drill armed for it, else its route. A connect
/// error drill is taken before this, by the caller, because it acts before the body is read.
pub(crate) fn handle(state: &State, endpoint: &str, body: &[u8], now: DateTime<Utc>) -> Reply {
    let Some(payload) = decode_jdata(body) else {
        // The SDK never sends this; a drill armed for the endpoint stays armed.
        state.lock().record(endpoint, &RawObject::new());
        return Reply::invalid("jData is not a JSON object", now);
    };
    let drill = {
        let mut book = state.lock();
        let drill = book.take_drill(endpoint);
        book.record(endpoint, &payload);
        drill
    };
    let Some(drill) = drill else {
        return dispatch(state, endpoint, &payload, now);
    };
    match drill {
        Drill::TimeoutAfterSend => {
            // The call takes effect; the reply never comes.
            dispatch(state, endpoint, &payload, now);
            Reply::with_action(Action::Hold)
        }
        Drill::Reject(message) => {
            let message = if message.is_empty() {
                "Rejected by OfflineBroker"
            } else {
                message.as_str()
            };
            Reply::not_ok(message, now, 200)
        }
        Drill::RateLimit(after) => {
            let mut reply = Reply::not_ok("Too many requests", now, 429);
            reply.retry_after = after.map(retry_after_seconds);
            reply
        }
        Drill::ServerError { status, json } => {
            if json {
                return Reply::not_ok("Internal Server Error", now, status);
            }
            let reason = http::StatusCode::from_u16(status)
                .ok()
                .and_then(|s| s.canonical_reason())
                .unwrap_or("");
            Reply::gateway_page(status, format!("{status} {reason}").trim())
        }
        Drill::BadBody => Reply::gateway_page(200, "502 Bad Gateway"),
        Drill::SessionExpired => Reply::not_ok(SESSION_EXPIRED, now, 401),
        // A connect error queued behind another drill: it fires now, after the request was read.
        Drill::ConnectError => Reply::with_action(Action::Cut),
    }
}

/// Answers a call by the reply the test set for its endpoint, else its route.
fn dispatch(state: &State, endpoint: &str, payload: &RawObject, now: DateTime<Utc>) -> Reply {
    let mut book = state.lock();
    if let Some(fixed) = book.replies.get(endpoint) {
        return Reply {
            status: 200,
            content_type: "application/json",
            body: fixed.clone(),
            retry_after: None,
            action: Action::Answer,
        };
    }
    let b = &mut *book;
    match endpoint {
        "GenAcsTok" => gen_acs_tok(b, now),
        "UserDetails" => Reply::ok(&user_details(&b.client_id, &b.user, now)),
        "Limits" => Reply::ok(&limits_reply(&b.funds, now)),
        "Holdings" => {
            // Empty is `[]` (observed live), not "no data".
            let rows = b.holdings.iter().map(|r| RawValue::Object(holding_row(r)));
            Reply::json_value(&RawValue::Array(rows.collect()), 200)
        }
        "PositionBook" => Reply::rows(b.positions.clone(), now),
        "OrderBook" => Reply::rows(b.orders.iter().rev().map(order_book_row).collect(), now),
        "SingleOrdHist" => {
            let history = b
                .find(&field(payload, "norenordno"))
                .map(|o| o.history.clone())
                .unwrap_or_default();
            Reply::rows(history, now)
        }
        "TradeBook" => Reply::rows(b.trades.clone(), now),
        "PlaceOrder" => match b.place(payload, now) {
            Ok(id) => Reply::ok(&place_ack(&id, now)),
            Err(e) => Reply::invalid(&e, now),
        },
        "ModifyOrder" => match b.modify(payload, now) {
            Ok(outcome) => outcome_reply(outcome, now, order_ack),
            Err(e) => Reply::invalid(&e, now),
        },
        "CancelOrder" => outcome_reply(
            b.close_order(&field(payload, "norenordno"), false, now),
            now,
            order_ack,
        ),
        "ExitSNOOrder" => outcome_reply(
            b.close_order(&field(payload, "norenordno"), true, now),
            now,
            |_, now| exit_ack(now),
        ),
        "PlaceGTTOrder" => match b.place_gtt(payload, now) {
            Ok(id) => Reply::ok(&gtt_ack("Oi created", &id, now)),
            Err(e) => Reply::invalid(&e, now),
        },
        "ModifyGTTOrder" => match b.modify_gtt(payload) {
            Ok(outcome) => outcome_reply(outcome, now, |id, now| gtt_ack("Oi replaced", id, now)),
            Err(e) => Reply::invalid(&e, now),
        },
        // The cancel word of the test environment.
        "CancelGTTOrder" => {
            outcome_reply(b.cancel_gtt(&field(payload, "al_id")), now, |id, now| {
                gtt_ack("OI deleted", id, now)
            })
        }
        "PlaceOCOOrder" => match b.place_oco(payload, now) {
            Ok(id) => Reply::ok(&gtt_ack("OI created", &id, now)),
            Err(e) => Reply::invalid(&e, now),
        },
        "ModifyOCOOrder" => match b.modify_oco(payload, now) {
            // The observed answer to an unknown alert: `Invalid Oi` with an `al_id` and no `emsg`.
            Ok(done) => Reply::ok(&gtt_ack(
                if done { "OI replaced" } else { "Invalid Oi" },
                &field(payload, "al_id"),
                now,
            )),
            Err(e) => Reply::invalid(&e, now),
        },
        "CancelOCOOrder" => {
            let alert_id = field(payload, "al_id");
            let word = if b.cancel_oco(&alert_id) {
                "OI deleted"
            } else {
                "Invalid Oi"
            };
            Reply::ok(&gtt_ack(word, &alert_id, now))
        }
        "GetPendingGTTOrder" => Reply::rows(alert_rows(b, &b.pending, gtt_row), now),
        "GetTrgOi" => Reply::rows(alert_rows(b, &b.triggered, triggered_gtt_row), now),
        "GetEnabledGTTs" => Reply::ok(&enabled_gtts(now)),
        "GetQuotes" => quote(b, payload, now),
        "SearchScrip" => search(b, payload, now),
        "GetSecurityInfo" => {
            let key = (field(payload, "exch"), field(payload, "token"));
            match b.instrument(&key) {
                Some(row) => Reply::ok(&security_info(row, now)),
                None => Reply::not_ok("Invalid Input :  Invalid Scrip token/exch", now, 400),
            }
        }
        "GetOptionChain" => option_chain(b, payload, now),
        "TPSeries" => tp_series(b, payload, now),
        "EODChartData" => eod(b, payload, now),
        _ => Reply::not_ok(
            &format!(
                "OfflineBroker does not model {endpoint}; set a reply with OfflineBroker::set_reply(...)"
            ),
            now,
            200,
        ),
    }
}

/// The reply of a strategy change: the acknowledgement `ack` builds, or the `Not_Ok` refusal.
fn outcome_reply(
    outcome: Outcome,
    now: DateTime<Utc>,
    ack: impl FnOnce(&str, DateTime<Utc>) -> RawObject,
) -> Reply {
    match outcome {
        Outcome::Done(id) => Reply::ok(&ack(&id, now)),
        Outcome::Refused(message) => Reply::not_ok(&message, now, 200),
    }
}

/// A synthetic login with the normal 06:00 IST expiry.
fn gen_acs_tok(b: &Book, now: DateTime<Utc>) -> Reply {
    let uname = match b.user.get("uname") {
        Some(v) => text(Some(v)),
        None => "Offline User".to_owned(),
    };
    let token = format!("offline-token-{}", random_hex(16));
    let refresh = format!("offline-refresh-{}", random_hex(16));
    Reply::ok(&login_reply(
        &b.client_id,
        &uname,
        &token,
        &refresh,
        next_expiry(now),
        now,
    ))
}

/// The rows of `alerts`, built with `build`.
fn alert_rows(
    b: &Book,
    alerts: &[Alert],
    build: fn(&Alert, &str, Option<&RawObject>) -> RawObject,
) -> Vec<RawObject> {
    alerts
        .iter()
        .map(|a| {
            let instrument =
                b.find_instrument(&field(&a.fields, "exch"), &field(&a.fields, "tsym"));
            build(a, &b.client_id, instrument)
        })
        .collect()
}

fn quote(b: &Book, payload: &RawObject, now: DateTime<Utc>) -> Reply {
    let key = (field(payload, "exch"), field(payload, "token"));
    match b.quotes.get(&key) {
        Some(fields) => Reply::ok(&quote_reply(
            &key.0,
            &key.1,
            b.instrument(&key),
            fields,
            now,
        )),
        None => Reply::not_ok(NO_DATA, now, 200),
    }
}

fn search(b: &Book, payload: &RawObject, now: DateTime<Utc>) -> Reply {
    let needle = field(payload, "stext").to_lowercase();
    let matches: Vec<RawValue> = b
        .instruments
        .iter()
        .filter(|(_, row)| field(row, "tsym").to_lowercase().contains(&needle))
        .map(|(_, row)| RawValue::Object(row.clone()))
        .collect();
    if matches.is_empty() {
        // Documented: no match is HTTP 404.
        return Reply::not_ok("No Data :   ", now, 404);
    }
    let mut reply = RawObject::new();
    reply.insert("stat".to_owned(), string("Ok"));
    reply.insert("values".to_owned(), RawValue::Array(matches));
    Reply::ok(&reply)
}

/// `cnt` strikes below the middle strike and `cnt` at or above it, CE and PE, of the underlying and expiry of `tsym`.
fn option_chain(b: &Book, payload: &RawObject, now: DateTime<Utc>) -> Reply {
    let exchange = field(payload, "exch");
    let middle = parse_decimal_text(field(payload, "strprc").trim());
    let count = field(payload, "cnt").trim().parse::<usize>().ok();
    let (Some(middle), Some(count)) = (middle, count) else {
        return Reply::invalid("strprc and cnt must be numbers", now);
    };
    let Some(anchor) = b.find_instrument(&exchange, &field(payload, "tsym")) else {
        return Reply::not_ok(NO_DATA, now, 200);
    };
    let mut options: Vec<(Decimal, &RawObject)> = b
        .instruments
        .iter()
        .filter(|((e, _), row)| {
            let optt = field(row, "optt");
            *e == exchange
                && (optt == "CE" || optt == "PE")
                && field(row, "symname") == field(anchor, "symname")
                && field(row, "exd") == field(anchor, "exd")
        })
        .filter_map(|(_, row)| Some((number(row.get("strprc"), "strprc").ok()??, row)))
        .collect();
    let mut strikes: Vec<Decimal> = Vec::new();
    for (strike, _) in &options {
        if !strikes.contains(strike) {
            strikes.push(*strike);
        }
    }
    strikes.sort();
    let (below, above): (Vec<Decimal>, Vec<Decimal>) =
        strikes.into_iter().partition(|s| *s < middle);
    let chosen: Vec<Decimal> = below
        .iter()
        .skip(below.len().saturating_sub(count))
        .chain(above.iter().take(count))
        .copied()
        .collect();
    options.retain(|(strike, _)| chosen.contains(strike));
    options.sort_by(|(s1, r1), (s2, r2)| {
        s1.cmp(s2)
            .then_with(|| field(r1, "optt").cmp(&field(r2, "optt")))
    });
    if options.is_empty() {
        return Reply::not_ok(NO_DATA, now, 200);
    }
    let mut reply = RawObject::new();
    reply.insert("stat".to_owned(), string("Ok"));
    reply.insert(
        "values".to_owned(),
        RawValue::Array(
            options
                .into_iter()
                .map(|(_, row)| RawValue::Object(option_chain_row(row)))
                .collect(),
        ),
    );
    Reply::ok(&reply)
}

/// A range bound in epoch seconds: `Ok(None)` when absent, `Err` when present and not a number.
fn bound(v: Option<&RawValue>) -> Result<Option<i64>, ()> {
    let t = text(v);
    let t = t.trim();
    if t.is_empty() {
        return Ok(None);
    }
    t.parse::<i64>().map(Some).map_err(|_| ())
}

/// A row's `ssboe` in epoch seconds, or `None` when it has none (blank or 0).
fn candle_epoch(row: &RawObject) -> Option<i64> {
    let seconds = number(row.get("ssboe"), "ssboe").ok()??.trunc();
    i64::try_from(seconds).ok().filter(|s| *s != 0)
}

/// The rows whose moment is within `first..=last` (`None` is open), newest first; rows without a moment are kept,
/// after the others, in their order.
fn newest_first(rows: Vec<RawObject>, first: Option<i64>, last: Option<i64>) -> Vec<RawObject> {
    let mut dated = Vec::new();
    let mut undated = Vec::new();
    for row in rows {
        match candle_epoch(&row) {
            None => undated.push(row),
            Some(at) if first.is_none_or(|f| at >= f) && last.is_none_or(|l| at <= l) => {
                dated.push((at, row));
            }
            Some(_) => {}
        }
    }
    dated.sort_by(|(a, _), (b, _)| b.cmp(a));
    dated
        .into_iter()
        .map(|(_, row)| row)
        .chain(undated)
        .collect()
}

/// The intraday candles from `st` to `et` (both included; all when absent), newest first.
fn tp_series(b: &Book, payload: &RawObject, now: DateTime<Utc>) -> Reply {
    let (Ok(start), Ok(end)) = (bound(payload.get("st")), bound(payload.get("et"))) else {
        return Reply::invalid("st and et must be epoch seconds", now);
    };
    let key = (field(payload, "exch"), field(payload, "token"));
    let rows = b
        .candles
        .get(&key)
        .map(|candles| candles.iter().map(|c| candle_row(c)).collect())
        .unwrap_or_default();
    Reply::rows(newest_first(rows, start, end), now)
}

/// The IST calendar day of epoch seconds, as the epoch seconds of 00:00 UTC of that day.
fn ist_day(seconds: Option<i64>) -> Option<i64> {
    let day = DateTime::from_timestamp(seconds?, 0)?
        .with_timezone(&IST)
        .date_naive();
    Some(day.and_hms_opt(0, 0, 0)?.and_utc().timestamp())
}

/// The daily candles of the IST days `from` to `to` (both included), newest first, each a JSON-encoded string as the
/// API sends them.
fn eod(b: &Book, payload: &RawObject, now: DateTime<Utc>) -> Reply {
    let (Ok(start), Ok(end)) = (bound(payload.get("from")), bound(payload.get("to"))) else {
        return Reply::invalid("from and to must be epoch seconds", now);
    };
    let sym = field(payload, "sym");
    let (exchange, symbol) = sym.split_once(':').unwrap_or((sym.as_str(), ""));
    let Some(instrument) = b.find_instrument(exchange, symbol) else {
        // Documented: no data is an empty list.
        return Reply::json_value(&RawValue::Array(Vec::new()), 200);
    };
    let key = (exchange.to_owned(), field(instrument, "token"));
    let records: Vec<RawObject> = b
        .candles
        .get(&key)
        .map(|candles| candles.iter().map(|c| eod_record(c)).collect())
        .unwrap_or_default();
    let out = newest_first(records, ist_day(start), ist_day(end))
        .into_iter()
        .map(|record| string(record.to_json_string()))
        .collect();
    Reply::json_value(&RawValue::Array(out), 200)
}

// ----- script master -----

/// The end of a script master's path: `/{EXCH}_symbols.txt.zip`.
pub(crate) const ZIP_SUFFIX: &str = "_symbols.txt.zip";

/// The script-master columns (the layout the SDK's instrument and option helpers read) and the instrument key of each;
/// the BFO file names `StrikePrice` `Strike`, as production does.
const SCRIPT_MASTER_COLUMNS: [(&str, &str); 10] = [
    ("Exchange", "exch"),
    ("Token", "token"),
    ("LotSize", "ls"),
    ("Symbol", "symname"),
    ("TradingSymbol", "tsym"),
    ("Expiry", "exd"),
    ("Instrument", "instname"),
    ("OptionType", "optt"),
    ("StrikePrice", "strprc"),
    ("TickSize", "ti"),
];

/// One CSV cell, quoted only when it holds a comma, a quote or a line break (Python's `csv` minimal quoting).
fn csv_cell(out: &mut String, cell: &str) {
    if cell.contains([',', '"', '\n', '\r']) {
        out.push('"');
        out.push_str(&cell.replace('"', "\"\""));
        out.push('"');
    } else {
        out.push_str(cell);
    }
}

/// One CSV record ending in `\n`.
fn csv_record<'a>(out: &mut String, cells: impl IntoIterator<Item = &'a str>) {
    for (i, cell) in cells.into_iter().enumerate() {
        if i > 0 {
            out.push(',');
        }
        csv_cell(out, cell);
    }
    out.push('\n');
}

/// The zipped script master of the exchange `code` (`GET /{code}_symbols.txt.zip`), built from the instruments added
/// for it, in the order they were first added; 404 for a code that is not an exchange's.
pub(crate) fn script_master(state: &State, code: &str) -> Reply {
    if !super::replies::EXCHANGES.contains(&code) {
        return Reply::plain(404, "Not Found");
    }
    let mut text = String::new();
    csv_record(
        &mut text,
        SCRIPT_MASTER_COLUMNS
            .iter()
            .map(|(column, _)| match *column {
                "StrikePrice" if code == "BFO" => "Strike",
                other => other,
            }),
    );
    {
        let book = state.lock();
        for ((exchange, _), row) in &book.instruments {
            if exchange == code {
                let cells: Vec<String> = SCRIPT_MASTER_COLUMNS
                    .iter()
                    .map(|(_, key)| field(row, key))
                    .collect();
                csv_record(&mut text, cells.iter().map(String::as_str));
            }
        }
    }
    match zip_one(&format!("{code}_symbols.txt"), text.as_bytes()) {
        Ok(body) => Reply {
            status: 200,
            content_type: "application/zip",
            body,
            retry_after: None,
            action: Action::Answer,
        },
        Err(_) => Reply::plain(500, "zip failed"),
    }
}

/// A zip holding one deflated member.
fn zip_one(name: &str, content: &[u8]) -> zip::result::ZipResult<Vec<u8>> {
    use std::io::Write as _;
    let mut writer = zip::ZipWriter::new(std::io::Cursor::new(Vec::new()));
    let options = zip::write::SimpleFileOptions::default()
        .compression_method(zip::CompressionMethod::Deflated);
    writer.start_file(name, options)?;
    writer.write_all(content)?;
    Ok(writer.finish()?.into_inner())
}
