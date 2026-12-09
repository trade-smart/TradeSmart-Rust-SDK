//! Reply builders: wire objects with the documented field names, in the shapes of `specifications/test-fixtures/`
//! (every reply the offline broker produces parses with the SDK's models), and the value helpers they share.

use std::time::Duration;

use chrono::{DateTime, NaiveDate, Utc};
use rust_decimal::prelude::ToPrimitive;
use rust_decimal::{Decimal, RoundingStrategy};

use super::instrument::segment;
use super::state::{Alert, OfflineOrder};
use crate::core::decimal::{parse_decimal_text, plain_decimal};
use crate::payload::{Payload, Value};
use crate::raw::{NumberText, RawObject, RawValue};
use crate::time_input::IST;

// ----- values -----

/// A JSON string.
pub(crate) fn string(v: impl Into<String>) -> RawValue {
    RawValue::String(v.into())
}

/// A JSON number.
pub(crate) fn integer(n: i64) -> RawValue {
    RawValue::Number(NumberText::new(&n.to_string()))
}

/// An object of `pairs`, in their order.
pub(crate) fn object<const N: usize>(pairs: [(&str, RawValue); N]) -> RawObject {
    let mut out = RawObject::new();
    for (key, value) in pairs {
        out.insert(key.to_owned(), value);
    }
    out
}

/// Sets `key` of `o`.
pub(crate) fn put(o: &mut RawObject, key: &str, value: RawValue) {
    o.insert(key.to_owned(), value);
}

/// Copies every key of `from` into `into` (replacing the values of keys it already has).
pub(crate) fn merge(into: &mut RawObject, from: &RawObject) {
    for (key, value) in from.iter() {
        into.insert(key.to_owned(), value.clone());
    }
}

/// `d` as plain text with its own scale (`1.50` stays `1.50`).
pub(crate) fn decimal_text(d: &Decimal) -> String {
    plain_decimal(d)
}

/// A price with at least two decimals (`101.5` is `101.50`; `0.0525` keeps its four).
pub(crate) fn price_text(d: &Decimal) -> String {
    if d.scale() >= 2 {
        return plain_decimal(d);
    }
    let mut out = *d;
    out.rescale(2);
    plain_decimal(&out)
}

/// An average price rounded half away from zero to two decimals, as the API shows averages.
pub(crate) fn average_text(d: &Decimal) -> String {
    let mut out = d.round_dp_with_strategy(2, RoundingStrategy::MidpointAwayFromZero);
    out.rescale(2);
    plain_decimal(&out)
}

/// A `Retry-After` value: whole delta-seconds, rounded up (500 ms is `1`).
pub(crate) fn retry_after_seconds(d: Duration) -> String {
    let whole = d.as_secs();
    let up = u64::from(d.subsec_nanos() > 0);
    whole.saturating_add(up).to_string()
}

/// `HH:MM:SS dd-mm-YYYY` in IST (`request_time`, `norentm`).
pub(crate) fn request_time(t: DateTime<Utc>) -> String {
    t.with_timezone(&IST)
        .format("%H:%M:%S %d-%m-%Y")
        .to_string()
}

/// `dd-mm-YYYY HH:MM:SS` in IST (`fltm`, `exch_tm`, a candle's `time`).
pub(crate) fn fill_time(t: DateTime<Utc>) -> String {
    t.with_timezone(&IST)
        .format("%d-%m-%Y %H:%M:%S")
        .to_string()
}

/// Epoch seconds as text.
pub(crate) fn epoch_text(t: DateTime<Utc>) -> String {
    t.timestamp().to_string()
}

/// A wire value as text: a string as it is, a number as its text, `true`/`false`, nothing or `null` as empty, a list
/// or an object as compact JSON.
pub(crate) fn text(v: Option<&RawValue>) -> String {
    match v {
        None | Some(RawValue::Null) => String::new(),
        Some(RawValue::String(s)) => s.clone(),
        Some(RawValue::Number(n)) => n.as_str().to_owned(),
        Some(RawValue::Bool(b)) => b.to_string(),
        Some(other) => other.to_json_string(),
    }
}

/// The text of `key` of `o`.
pub(crate) fn field(o: &RawObject, key: &str) -> String {
    text(o.get(key))
}

/// `v` as an exact number (`None` when absent, `null` or blank); the error names `name`, never the value.
pub(crate) fn number(v: Option<&RawValue>, name: &str) -> Result<Option<Decimal>, String> {
    let t = match v {
        None | Some(RawValue::Null) => return Ok(None),
        Some(RawValue::String(s)) => s.trim(),
        Some(RawValue::Number(n)) => n.as_str(),
        Some(_) => return Err(format!("{name} must be a number")),
    };
    if t.is_empty() {
        return Ok(None);
    }
    parse_decimal_text(t)
        .map(Some)
        .ok_or_else(|| format!("{name} must be a number"))
}

/// `v` as a whole number (0 when absent); whole-number text such as `10.0` is accepted.
pub(crate) fn whole(v: Option<&RawValue>, name: &str) -> Result<i64, String> {
    let Some(d) = number(v, name)? else {
        return Ok(0);
    };
    if !d.fract().is_zero() {
        return Err(format!("{name} must be a whole number"));
    }
    d.to_i64()
        .ok_or_else(|| format!("{name} must be a whole number"))
}

/// A stored, checked quantity as a whole number (0 when it cannot be read).
fn whole_of(v: Option<&RawValue>) -> i64 {
    whole(v, "qty").unwrap_or(0)
}

/// A stored, checked price as price text (empty when absent).
fn price_of(v: Option<&RawValue>) -> String {
    match number(v, "prc") {
        Ok(Some(d)) => price_text(&d),
        _ => String::new(),
    }
}

/// A request value the test gave as wire data: text, decimal and integer text, `true`/`false`, lists and objects.
pub(crate) fn payload_object(p: &Payload) -> Result<RawObject, String> {
    let mut out = RawObject::new();
    for (key, value) in p.iter() {
        out.insert(key.to_owned(), wire_value(key, value)?);
    }
    Ok(out)
}

fn wire_value(key: &str, v: &Value) -> Result<RawValue, String> {
    Ok(match v {
        Value::Text(s) => string(s.as_str()),
        Value::Decimal(d) => string(plain_decimal(d)),
        Value::Price(p) => string(
            p.checked_text()
                .map_err(|_| format!("field \"{key}\" must be a number"))?
                .into_owned(),
        ),
        Value::Int(n) => string(n.to_string()),
        Value::UInt(n) => string(n.to_string()),
        Value::Bool(b) => string(b.to_string()),
        Value::List(items) => RawValue::Array(
            items
                .iter()
                .map(|item| wire_value(key, item))
                .collect::<Result<_, _>>()?,
        ),
        Value::Object(o) => RawValue::Object(payload_object(o)?),
    })
}

// ----- the setters' field tables -----

/// The fields a setter accepts: friendly names mapped to wire keys, and every accepted wire key with whether it must be
/// a number.
pub(crate) struct FieldTable {
    what: &'static str,
    friendly: &'static [(&'static str, &'static str)],
    numeric: &'static [&'static str],
    text: &'static [&'static str],
    /// Wire keys `<prefix>1` .. `<prefix>5` (market depth levels), all numbers.
    levels: &'static [&'static str],
}

impl FieldTable {
    /// The wire key of `name` and whether it must be a number, or `None` for a name the table does not know.
    fn lookup(&self, name: &str) -> Option<(&'static str, bool)> {
        if let Some((_, key)) = self.friendly.iter().find(|(f, _)| *f == name) {
            return Some((key, true));
        }
        if let Some(key) = self.numeric.iter().find(|k| **k == name) {
            return Some((key, true));
        }
        if let Some(key) = self.text.iter().find(|k| **k == name) {
            return Some((key, false));
        }
        let level = self.levels.iter().any(|prefix| {
            name.strip_prefix(prefix)
                .is_some_and(|n| matches!(n, "1" | "2" | "3" | "4" | "5"))
        });
        level.then_some((LEVEL, true))
    }

    /// `fields` with friendly names mapped to wire keys; an unknown name, or a value that must be a number and is
    /// not, is an error naming the field (never the value), so a typo fails at once.
    pub(crate) fn check(&self, fields: &[(&str, &str)]) -> Result<Vec<(String, String)>, String> {
        let mut out = Vec::with_capacity(fields.len());
        for (name, value) in fields {
            let Some((key, numeric)) = self.lookup(name) else {
                let names: Vec<&str> = self.friendly.iter().map(|(f, _)| *f).collect();
                return Err(format!(
                    "unknown {} field \"{name}\"; use {} or the API's names",
                    self.what,
                    names.join(", ")
                ));
            };
            if numeric && number(Some(&string(*value)), name).is_err() {
                return Err(format!("{} field \"{name}\" must be a number", self.what));
            }
            let key = if key == LEVEL { name } else { key };
            out.push((key.to_owned(), (*value).to_owned()));
        }
        Ok(out)
    }
}

/// The marker of a depth-level key: the given name is the wire key.
const LEVEL: &str = "<level>";

/// The fields `set_quote` accepts: friendly names and the wire keys of the quote and depth feed models (never the
/// message identity `t`, `e`, `tk` or `ssboe`).
pub(crate) const QUOTE_FIELDS: FieldTable = FieldTable {
    what: "quote",
    friendly: &[
        ("last_price", "lp"),
        ("open", "o"),
        ("high", "h"),
        ("low", "l"),
        ("close", "c"),
        ("volume", "v"),
        ("oi", "oi"),
        ("change_percent", "pc"),
        ("bid", "bp1"),
        ("ask", "sp1"),
        ("bid_qty", "bq1"),
        ("ask_qty", "sq1"),
    ],
    numeric: &[
        "pp",
        "ls",
        "ti",
        "sptprc",
        "lut",
        "lp",
        "uc",
        "lc",
        "ulpp",
        "llpp",
        "wk52_h",
        "wk52_l",
        "oi",
        "toi",
        "strprc",
        "nav",
        "o",
        "c",
        "h",
        "l",
        "v",
        "ap",
        "ltq",
        "tbq",
        "tsq",
        "scrip_base_prc",
        "issuecap",
        "poi",
        "ft",
        "cp",
        "ue",
        "le",
        "52h",
        "52l",
        "pc",
    ],
    text: &[
        "stat",
        "request_time",
        "exch",
        "tsym",
        "token",
        "mult",
        "cname",
        "symname",
        "seg",
        "exd",
        "instname",
        "optt",
        "isin",
        "prcftr_d",
        "ltt",
        "ltd",
        "und_exch",
        "und_tk",
        "ord_msg",
        "e_date",
        "cutof_all",
        "ts",
    ],
    levels: &["bp", "sp", "bq", "sq", "bo", "so"],
};

/// The fields `set_candles` accepts besides `time`: friendly names and the wire keys of the candle models.
pub(crate) const CANDLE_FIELDS: FieldTable = FieldTable {
    what: "candle",
    friendly: &[
        ("open", "into"),
        ("high", "inth"),
        ("low", "intl"),
        ("close", "intc"),
        ("volume", "intv"),
        ("oi", "intoi"),
        ("vwap", "intvwap"),
    ],
    numeric: &[
        "ssboe", "into", "inth", "intl", "intc", "intvwap", "intv", "v", "intoi", "oi",
    ],
    text: &["stat"],
    levels: &[],
};

// ----- shared record parts -----

/// The product name (`s_prdt_ali`) of a product code; an unknown code is its own name.
pub(crate) fn product_alias(code: &str) -> &str {
    match code {
        "C" => "CNC",
        "I" => "MIS",
        "M" => "NRML",
        "H" => "CO",
        "B" => "BO",
        "F" => "MTF",
        other => other,
    }
}

/// The instrument fields every record repeats, with defaults for an instrument never added.
pub(crate) fn base(instrument: Option<&RawObject>) -> RawObject {
    let get = |key: &str, fallback: &str| {
        instrument
            .and_then(|i| i.get(key))
            .cloned()
            .unwrap_or_else(|| string(fallback))
    };
    object([
        ("token", get("token", "")),
        ("pp", get("pp", "2")),
        ("ls", get("ls", "1")),
        ("ti", get("ti", "0.05")),
        ("instname", get("instname", "")),
        ("symname", get("symname", "")),
        ("cname", get("cname", "")),
        ("dname", get("dname", "")),
        ("mult", string("1")),
        ("prcftr", string("1.000000")),
    ])
}

/// A `Not_Ok` reply.
pub(crate) fn not_ok(message: &str, now: DateTime<Utc>) -> RawObject {
    object([
        ("stat", string("Not_Ok")),
        ("request_time", string(request_time(now))),
        ("emsg", string(message)),
    ])
}

// ----- instruments and market data -----

/// One `GetOptionChain` contract.
pub(crate) fn option_chain_row(instrument: &RawObject) -> RawObject {
    let mut row = RawObject::new();
    for key in [
        "exch", "token", "tsym", "optt", "pp", "ls", "ti", "strprc", "instname", "cname", "dname",
    ] {
        put(&mut row, key, string(field(instrument, key)));
    }
    row
}

/// The `GetSecurityInfo` reply (values the test did not set are empty).
pub(crate) fn security_info(instrument: &RawObject, now: DateTime<Utc>) -> RawObject {
    let mut reply = object([
        ("request_time", string(request_time(now))),
        ("stat", string("Ok")),
        ("isin", string("")),
        ("issue_d", string("")),
        ("listing_d", string("")),
        ("uc", string("")),
        ("lc", string("")),
        ("prcftr_d", string("(1 / 1 ) * (1 / 1)")),
        ("frzqty", string("")),
    ]);
    merge(&mut reply, &base(Some(instrument)));
    merge(&mut reply, instrument);
    reply
}

/// The `GetQuotes` reply: the instrument, zero defaults, then the fields the test set.
pub(crate) fn quote_reply(
    exchange: &str,
    token: &str,
    instrument: Option<&RawObject>,
    fields: &[(String, String)],
    now: DateTime<Utc>,
) -> RawObject {
    let at = now.with_timezone(&IST);
    let mut reply = object([
        ("request_time", string(request_time(now))),
        ("stat", string("Ok")),
        ("exch", string(exchange)),
        (
            "tsym",
            string(instrument.map(|i| field(i, "tsym")).unwrap_or_default()),
        ),
        ("seg", string(segment(exchange))),
        ("isin", string("")),
        ("lut", string(epoch_text(now))),
        ("uc", string("")),
        ("lc", string("")),
        ("ulpp", string("")),
        ("llpp", string("")),
        ("wk52_h", string("")),
        ("wk52_l", string("")),
        ("toi", string("0")),
        ("issuecap", string("")),
        ("cutof_all", string("false")),
        ("prcftr_d", string("(1 / 1 ) * (1 / 1)")),
        ("ltq", string("0")),
        ("ltt", string(at.format("%H:%M:%S").to_string())),
        ("ltd", string(at.format("%d-%m-%Y").to_string())),
        ("tbq", string("0")),
        ("tsq", string("0")),
    ]);
    for (key, value) in base(instrument).iter() {
        if key != "prcftr" && key != "dname" {
            put(&mut reply, key, value.clone());
        }
    }
    put(&mut reply, "token", string(token));
    for key in ["lp", "c", "h", "l", "ap", "o"] {
        put(&mut reply, key, string("0.00"));
    }
    for key in ["v", "oi"] {
        put(&mut reply, key, string("0"));
    }
    for (prefix, zero) in [
        ("bp", "0.00"),
        ("sp", "0.00"),
        ("bq", "0"),
        ("sq", "0"),
        ("bo", "0"),
        ("so", "0"),
    ] {
        for level in 1..=5 {
            put(&mut reply, &format!("{prefix}{level}"), string(zero));
        }
    }
    for (key, value) in fields {
        put(&mut reply, key, string(value.as_str()));
    }
    reply
}

/// When a candle happened, from the `time` the test gave: an RFC 3339 date-time with an offset is that instant, and
/// `YYYY-MM-DD` is that day (00:00 IST for an intraday candle).
enum CandleTime {
    Instant(DateTime<chrono::FixedOffset>),
    Day(NaiveDate),
    Text(String),
}

fn candle_time(given: Option<&str>) -> CandleTime {
    let Some(given) = given else {
        return CandleTime::Text(String::new());
    };
    if let Ok(t) = DateTime::parse_from_rfc3339(given) {
        return CandleTime::Instant(t);
    }
    match NaiveDate::parse_from_str(given, "%Y-%m-%d") {
        Ok(day) if given.len() == 10 => CandleTime::Day(day),
        _ => CandleTime::Text(given.to_owned()),
    }
}

/// A candle's fields with friendly names mapped to wire keys (checked when they were set), and its `time`.
fn candle_fields(candle: &[(String, String)]) -> (RawObject, Option<&str>) {
    let mut row = RawObject::new();
    let mut time = None;
    for (key, value) in candle {
        if key == "time" {
            time = Some(value.as_str());
            continue;
        }
        let wire = CANDLE_FIELDS
            .friendly
            .iter()
            .find(|(f, _)| f == key)
            .map_or(key.as_str(), |(_, w)| w);
        put(&mut row, wire, string(value.as_str()));
    }
    (row, time)
}

/// One `TPSeries` candle.
pub(crate) fn candle_row(candle: &[(String, String)]) -> RawObject {
    let mut row = object([
        ("stat", string("Ok")),
        ("intvwap", string("0.00")),
        ("intv", string("0")),
        ("intoi", string("0")),
    ]);
    let (fields, time) = candle_fields(candle);
    merge(&mut row, &fields);
    let instant = match candle_time(time) {
        CandleTime::Instant(t) => Some(t.with_timezone(&Utc)),
        CandleTime::Day(day) => day
            .and_hms_opt(0, 0, 0)
            .and_then(|t| t.and_local_timezone(IST).single())
            .map(|t| t.with_timezone(&Utc)),
        CandleTime::Text(t) => {
            put(&mut row, "time", string(t));
            None
        }
    };
    if let Some(t) = instant {
        put(&mut row, "time", string(fill_time(t)));
        put(&mut row, "ssboe", string(epoch_text(t)));
    } else if row.get("ssboe").is_none() {
        put(&mut row, "ssboe", string("0"));
    }
    if row.get("v").is_none() {
        let volume = row.get("intv").cloned().unwrap_or_else(|| string("0"));
        put(&mut row, "v", volume);
    }
    if row.get("oi").is_none() {
        let oi = row.get("intoi").cloned().unwrap_or_else(|| string("0"));
        put(&mut row, "oi", oi);
    }
    row
}

/// One `EODChartData` candle before it is encoded as a string: a dated candle's `ssboe` is 00:00 UTC of its day.
pub(crate) fn eod_record(candle: &[(String, String)]) -> RawObject {
    let (mut row, time) = candle_fields(candle);
    let day = match candle_time(time) {
        CandleTime::Instant(t) => Some(t.date_naive()),
        CandleTime::Day(day) => Some(day),
        CandleTime::Text(t) => {
            put(&mut row, "time", string(t));
            None
        }
    };
    if let Some(day) = day {
        let text = day.format("%d-%b-%Y").to_string().to_ascii_uppercase();
        put(&mut row, "time", string(text));
        let midnight = day.and_hms_opt(0, 0, 0).map(|t| t.and_utc());
        put(
            &mut row,
            "ssboe",
            string(midnight.map(epoch_text).unwrap_or_default()),
        );
    } else if row.get("ssboe").is_none() {
        put(&mut row, "ssboe", string("0"));
    }
    row
}

// ----- account -----

/// The `Limits` reply: zero defaults, then the values the test set.
pub(crate) fn limits_reply(funds: &RawObject, now: DateTime<Utc>) -> RawObject {
    let mut reply = object([
        ("request_time", string(request_time(now))),
        ("stat", string("Ok")),
        ("prfname", string("OFFLINE")),
        ("remarks_text", string("")),
    ]);
    for key in [
        "cash",
        "payin",
        "payout",
        "brkcollamt",
        "unclearedcash",
        "aux_daycash",
        "aux_brkcollamt",
        "aux_unclearedcash",
        "daycash",
        "turnoverlmt",
        "pendordvallmt",
        "remarks_amt",
        "blk_amt",
        "cac_daycash",
    ] {
        put(&mut reply, key, string("0.00"));
    }
    merge(&mut reply, funds);
    reply
}

/// One `Holdings` record: zero defaults, then the test's wire fields.
pub(crate) fn holding_row(row: &RawObject) -> RawObject {
    let mut record = object([
        ("stat", string("Ok")),
        ("exch_tsym", RawValue::Array(Vec::new())),
        ("upldprc", string("0.00")),
    ]);
    for key in [
        "holdqty",
        "dpqty",
        "npoadqty",
        "brkcolqty",
        "colqty",
        "benqty",
        "unplgdqty",
        "btstqty",
        "btstcolqty",
        "usedqty",
    ] {
        put(&mut record, key, string("0"));
    }
    merge(&mut record, row);
    record
}

/// The exchanges of the synthetic account.
pub(crate) const EXCHANGES: [&str; 7] = ["NSE", "NFO", "CDS", "MCX", "BSE", "BFO", "BCD"];

fn exchange_list() -> RawValue {
    RawValue::Array(EXCHANGES.iter().map(|e| string(*e)).collect())
}

/// The `UserDetails` reply of the synthetic account, then the fields the test set.
pub(crate) fn user_details(client_id: &str, user: &RawObject, now: DateTime<Utc>) -> RawObject {
    let products = ["C", "I", "M", "H", "B"]
        .iter()
        .map(|prd| {
            RawValue::Object(object([
                ("prd", string(*prd)),
                ("s_prdt_ali", string(product_alias(prd))),
                ("exch", exchange_list()),
            ]))
        })
        .collect();
    let mut reply = object([
        ("request_time", string(request_time(now))),
        ("uname", string("Offline User")),
        ("m_num", string("")),
        ("email", string("offline.user@example.invalid")),
        ("access_type", RawValue::Array(vec![string("API")])),
        ("exarr", exchange_list()),
        ("prarr", RawValue::Array(products)),
        (
            "orarr",
            RawValue::Array(
                ["MKT", "LMT", "SL-LMT", "SL-MKT"]
                    .iter()
                    .map(|t| string(*t))
                    .collect(),
            ),
        ),
        ("brkname", string("OFFLINE")),
        ("uid", string(client_id)),
        ("brnchid", string("HO")),
        ("actid", string(client_id)),
        ("uprev", string("INVESTOR")),
        ("stat", string("Ok")),
    ]);
    merge(&mut reply, user);
    reply
}

/// The `GenAcsTok` success of a synthetic login.
pub(crate) fn login_reply(
    client_id: &str,
    uname: &str,
    token: &str,
    refresh: &str,
    expiry: DateTime<Utc>,
    now: DateTime<Utc>,
) -> RawObject {
    object([
        ("USERID", string(client_id)),
        ("access_token", string(token)),
        ("expires_in", string(epoch_text(expiry))),
        ("refresh_token", string(refresh)),
        ("scope", string("0")),
        ("actid", string(client_id)),
        ("uname", string(uname)),
        ("prarr", RawValue::Array(Vec::new())),
        ("exch_prd", RawValue::Array(Vec::new())),
        ("stat", string("Ok")),
        ("susertoken", string(token)),
        ("uid", string(client_id)),
        ("brnchid", string("HO")),
        ("totp_set", string("1")),
        ("orarr", RawValue::Array(Vec::new())),
        ("exarr", exchange_list()),
        ("values", RawValue::Array(Vec::new())),
        ("mws", RawValue::Object(RawObject::new())),
        ("brkname", string("OFFLINE")),
        ("lastaccesstime", string(epoch_text(now))),
        ("lastpwdtime", string("0")),
    ])
}

// ----- orders -----

/// The `PlaceOrder` acknowledgement.
pub(crate) fn place_ack(order_id: &str, now: DateTime<Utc>) -> RawObject {
    object([
        ("request_time", string(request_time(now))),
        ("stat", string("Ok")),
        ("norenordno", string(order_id)),
    ])
}

/// The `ModifyOrder` / `CancelOrder` acknowledgement (live shape).
pub(crate) fn order_ack(order_id: &str, now: DateTime<Utc>) -> RawObject {
    object([
        ("stat", string("Ok")),
        ("request_time", string(request_time(now))),
        ("result", string(order_id)),
    ])
}

/// The `ExitSNOOrder` acknowledgement (the documented success example).
pub(crate) fn exit_ack(now: DateTime<Utc>) -> RawObject {
    object([
        ("request_time", string(request_time(now))),
        ("stat", string("Ok")),
        ("dmsg", string("success")),
    ])
}

/// A synthetic exchange order number derived from the order id.
pub(crate) fn exchange_order_id(o: &OfflineOrder) -> String {
    format!("11{}", o.id)
}

/// The text of a payload field of the order, or `fallback` when it is absent.
pub(crate) fn payload_text(o: &OfflineOrder, key: &str, fallback: &str) -> String {
    match o.payload.get(key) {
        None | Some(RawValue::Null) => fallback.to_owned(),
        v => text(v),
    }
}

/// An optional price as price text, or `empty`.
pub(crate) fn optional_price(d: Option<&Decimal>, empty: &str) -> String {
    d.map_or_else(|| empty.to_owned(), price_text)
}

/// One `OrderBook` record of the order as it is now; `now` is its last change.
pub(crate) fn order_row(
    o: &OfflineOrder,
    client_id: &str,
    instrument: Option<&RawObject>,
    now: DateTime<Utc>,
) -> RawObject {
    let placed = o
        .history
        .last()
        .map_or_else(|| epoch_text(now), |first| field(first, "ordenttm"));
    let rejected_by = if o.status == "REJECTED" { "RMS" } else { "" };
    let mut row = object([
        ("stat", string("Ok")),
        ("norenordno", string(o.id.as_str())),
        ("kidid", string("1")),
        ("uid", string(client_id)),
        ("actid", string(client_id)),
        ("exch", string(o.exchange.as_str())),
        ("tsym", string(o.symbol.as_str())),
        ("rejby", string(rejected_by)),
        ("src_uid", string("")),
        ("qty", string(o.quantity.to_string())),
        ("ipaddr", string("127.0.0.1")),
        ("ordenttm", string(placed)),
        ("trantype", string(o.side.as_str())),
        ("prctyp", string(o.order_type.as_str())),
        ("ret", string(payload_text(o, "ret", "DAY"))),
        (
            "rejreason",
            string(o.reject_reason.clone().unwrap_or_default()),
        ),
        ("ordersource", string("API")),
        ("prc", string(optional_price(o.price.as_ref(), "0.00"))),
        ("dscqty", string(payload_text(o, "dscqty", "0"))),
        ("rprc", string("0.00")),
        ("brnchid", string("HO")),
        ("C", string("C")),
        ("s_prdt_ali", string(product_alias(&o.product))),
        ("prd", string(o.product.as_str())),
        ("status", string(o.status.as_str())),
        ("st_intrn", string(o.status.as_str())),
        ("norentm", string(request_time(now))),
        ("remarks", string(payload_text(o, "remarks", ""))),
        ("rqty", string("0")),
        ("ui_dev_code", string(format!("{client_id}_API"))),
    ]);
    merge(&mut row, &base(instrument));
    for key in ["blprc", "bpprc", "trailprc"] {
        // Bracket and cover order legs, only when sent.
        if let Ok(Some(leg)) = number(o.payload.get(key), key) {
            put(&mut row, key, string(price_text(&leg)));
        }
    }
    if let Some(trigger) = &o.trigger_price {
        put(&mut row, "trgprc", string(price_text(trigger)));
    }
    if o.status != "PENDING" && o.status != "REJECTED" {
        put(&mut row, "exchordid", string(exchange_order_id(o)));
    }
    if o.filled_quantity > 0 {
        put(
            &mut row,
            "fillshares",
            string(o.filled_quantity.to_string()),
        );
        put(
            &mut row,
            "avgprc",
            string(
                o.average_price
                    .as_ref()
                    .map_or_else(|| "0.00".to_owned(), average_text),
            ),
        );
    }
    let alert = payload_text(o, "add_ord_id", "");
    if !alert.is_empty() {
        // An order a triggered GTT placed.
        put(&mut row, "add_ord_id", string(alert));
    }
    if o.status == "CANCELED" {
        put(
            &mut row,
            "cancelqty",
            string((o.quantity - o.filled_quantity).to_string()),
        );
    }
    row
}

/// One `SingleOrdHist` record: the order as it is now, plus the report type.
pub(crate) fn history_row(
    o: &OfflineOrder,
    client_id: &str,
    instrument: Option<&RawObject>,
    now: DateTime<Utc>,
    report: &str,
) -> RawObject {
    let mut row = order_row(o, client_id, instrument, now);
    put(&mut row, "rpt", string(report));
    put(&mut row, "pan", string(""));
    put(&mut row, "introp_exch", string(segment(&o.exchange)));
    row
}

/// The `OrderBook` record of an order: its latest history row without the history-only keys.
pub(crate) fn order_book_row(o: &OfflineOrder) -> RawObject {
    let mut row = RawObject::new();
    if let Some(latest) = o.history.first() {
        for (key, value) in latest.iter() {
            if !matches!(key, "rpt" | "pan" | "introp_exch") {
                put(&mut row, key, value.clone());
            }
        }
    }
    row
}

/// One fill of an order: its id, quantity and price.
pub(crate) struct Fill {
    pub(crate) id: String,
    pub(crate) quantity: i64,
    pub(crate) price: Decimal,
}

/// One `TradeBook` record for one fill of the order (the order as it is after the fill).
pub(crate) fn trade_row(
    o: &OfflineOrder,
    client_id: &str,
    instrument: Option<&RawObject>,
    now: DateTime<Utc>,
    fill: &Fill,
) -> RawObject {
    let mut row = object([
        ("stat", string("Ok")),
        ("uid", string(client_id)),
        ("actid", string(client_id)),
        ("exch", string(o.exchange.as_str())),
        ("tsym", string(o.symbol.as_str())),
        ("norenordno", string(o.id.as_str())),
        ("qty", string(o.quantity.to_string())),
        ("prd", string(o.product.as_str())),
        ("s_prdt_ali", string(product_alias(&o.product))),
        ("trantype", string(o.side.as_str())),
        ("prctyp", string(o.order_type.as_str())),
        ("fillshares", string(o.filled_quantity.to_string())),
        (
            "avgprc",
            string(
                o.average_price
                    .as_ref()
                    .map_or_else(|| "0.00".to_owned(), average_text),
            ),
        ),
        ("exchordid", string(exchange_order_id(o))),
        ("remarks", string(payload_text(o, "remarks", ""))),
        ("ret", string(payload_text(o, "ret", "DAY"))),
        ("cstFrm", string("C")),
        ("fltm", string(fill_time(now))),
        ("flid", string(fill.id.as_str())),
        ("flqty", string(fill.quantity.to_string())),
        ("flprc", string(price_text(&fill.price))),
        ("ordersource", string("API")),
        ("norentm", string(request_time(now))),
        ("exch_tm", string(fill_time(now))),
        ("prc", string(optional_price(o.price.as_ref(), "0.00"))),
    ]);
    let b = base(instrument);
    for key in ["token", "pp", "ti", "ls", "mult"] {
        if let Some(value) = b.get(key) {
            put(&mut row, key, value.clone());
        }
    }
    row
}

// ----- positions -----

/// The quantity keys of a `PositionBook` record.
pub(crate) const POSITION_QUANTITIES: [&str; 7] = [
    "netqty",
    "daybuyqty",
    "daysellqty",
    "cfbuyqty",
    "cfsellqty",
    "openbuyqty",
    "opensellqty",
];

/// The amount keys of a `PositionBook` record.
pub(crate) const POSITION_AMOUNTS: [&str; 24] = [
    "netavgprc",
    "dayavgprc",
    "daybuyavgprc",
    "daysellavgprc",
    "daybuyamt",
    "daysellamt",
    "cforgavgprc",
    "cfbuyavgprc",
    "cfsellavgprc",
    "cfbuyamt",
    "cfsellamt",
    "totbuyamt",
    "totsellamt",
    "totbuyavgprc",
    "totsellavgprc",
    "lp",
    "rpnl",
    "bep",
    "openbuyamt",
    "opensellamt",
    "openbuyavgprc",
    "opensellavgprc",
    "upldprc",
    "netupldprc",
];

/// A flat `PositionBook` record (every quantity and amount zero).
pub(crate) fn position_row(
    client_id: &str,
    exchange: &str,
    symbol: &str,
    product: &str,
    instrument: Option<&RawObject>,
) -> RawObject {
    let b = base(instrument);
    let mut row = object([
        ("stat", string("Ok")),
        ("exch", string(exchange)),
        ("tsym", string(symbol)),
        (
            "token",
            b.get("token").cloned().unwrap_or_else(|| string("")),
        ),
        ("uid", string(client_id)),
        ("actid", string(client_id)),
        ("prd", string(product)),
        ("s_prdt_ali", string(product_alias(product))),
    ]);
    for key in POSITION_QUANTITIES {
        put(&mut row, key, string("0"));
    }
    for key in POSITION_AMOUNTS {
        put(&mut row, key, string("0.00"));
    }
    for key in [
        "mult", "pp", "prcftr", "ti", "ls", "instname", "dname", "cname",
    ] {
        if let Some(value) = b.get(key) {
            put(&mut row, key, value.clone());
        }
    }
    row
}

// ----- GTT and OCO -----

/// The acknowledgement of the GTT and OCO writes (documented).
pub(crate) fn gtt_ack(word: &str, alert_id: &str, now: DateTime<Utc>) -> RawObject {
    object([
        ("request_time", string(request_time(now))),
        ("stat", string(word)),
        ("al_id", string(alert_id)),
    ])
}

/// The `GetEnabledGTTs` reply (the documented example: `ATP`, `LTP`; `request_time` as `DDMMYYYYHHMMSS`).
pub(crate) fn enabled_gtts(now: DateTime<Utc>) -> RawObject {
    let families = ["ATP", "LTP"]
        .iter()
        .map(|family| RawValue::Object(object([("ai_t", string(*family))])))
        .collect();
    object([
        ("stat", string("Ok")),
        (
            "request_time",
            string(now.with_timezone(&IST).format("%d%m%Y%H%M%S").to_string()),
        ),
        ("ai_ts", RawValue::Array(families)),
    ])
}

/// The stored value of `key` of an alert (`""` when absent).
fn alert_value(fields: &RawObject, key: &str) -> RawValue {
    fields.get(key).cloned().unwrap_or_else(|| string(""))
}

/// One `GetPendingGTTOrder` record (the documented example's keys; `qty` a JSON number).
pub(crate) fn gtt_row(g: &Alert, client_id: &str, instrument: Option<&RawObject>) -> RawObject {
    if g.oco {
        return oco_row(g, client_id, instrument);
    }
    let f = &g.fields;
    let b = base(instrument);
    let product = field(f, "prd");
    let mut row = object([
        ("stat", string("Ok")),
        ("ai_t", alert_value(f, "ai_t")),
        ("al_id", string(g.id.as_str())),
        ("tsym", alert_value(f, "tsym")),
        ("exch", alert_value(f, "exch")),
        (
            "token",
            b.get("token").cloned().unwrap_or_else(|| string("")),
        ),
        ("remarks", alert_value(f, "remarks")),
        ("validity", alert_value(f, "validity")),
        ("pp", b.get("pp").cloned().unwrap_or_else(|| string("2"))),
        ("ls", b.get("ls").cloned().unwrap_or_else(|| string("1"))),
        ("actid", string(client_id)),
        ("trantype", alert_value(f, "trantype")),
        ("prctyp", alert_value(f, "prctyp")),
        ("qty", integer(whole_of(f.get("qty")))),
        ("prc", string(price_of(f.get("prc")))),
        ("prd", string(product.as_str())),
        ("s_prdt_ali", string(product_alias(&product))),
        ("ret", alert_value(f, "ret")),
        ("ordersource", string("API")),
        ("d", string(price_of(f.get("d")))),
    ]);
    if !field(f, "trgprc").trim().is_empty() {
        put(&mut row, "trgprc", string(price_of(f.get("trgprc"))));
    }
    row
}

/// One `GetTrgOi` record: the pending record plus the trigger time and the flags; an OCO (only ever a cancelled one)
/// is its OCO row.
pub(crate) fn triggered_gtt_row(
    g: &Alert,
    client_id: &str,
    instrument: Option<&RawObject>,
) -> RawObject {
    if g.oco {
        return oco_row(g, client_id, instrument);
    }
    let mut row = gtt_row(g, client_id, instrument);
    put(&mut row, "norentm", string(request_time(g.at)));
    for flag in ["sms_flag", "email_flag", "push_flag"] {
        put(&mut row, flag, string("0"));
    }
    row
}

/// One leg of an OCO record; the first leg also carries the product name.
fn oco_leg_row(leg: &RawObject, client_id: &str, alias: bool) -> RawObject {
    let product = field(leg, "prd");
    let mut row = object([
        ("actid", string(client_id)),
        ("trantype", alert_value(leg, "trantype")),
        ("prctyp", alert_value(leg, "prctyp")),
        ("qty", integer(whole_of(leg.get("qty")))),
        ("prc", string(price_of(leg.get("prc")))),
        ("C", string("0")),
        ("prd", string(product.as_str())),
        ("ordersource", string("API")),
    ]);
    if !field(leg, "trgprc").trim().is_empty() {
        put(&mut row, "trgprc", string(price_of(leg.get("trgprc"))));
    }
    if alias {
        put(&mut row, "s_prdt_ali", string(product_alias(&product)));
    }
    row
}

/// One OCO record of `GetPendingGTTOrder` / `GetTrgOi` (the fixture rows' shape: the first leg's order fields repeated
/// at the top, `d` the x trigger, `qty` a JSON number, the account id and the empty remarks only inside and beside the
/// legs).
pub(crate) fn oco_row(g: &Alert, client_id: &str, instrument: Option<&RawObject>) -> RawObject {
    let f = &g.fields;
    let b = base(instrument);
    let first = oco_leg_row(&g.first_leg, client_id, true);
    let second = oco_leg_row(&g.second_leg, client_id, false);
    let placed = request_time(g.at);
    let stat = if g.cancelled { "CANCELLED" } else { "Ok" };
    let first_value = |key: &str| first.get(key).cloned().unwrap_or_else(|| string(""));
    let trigger = |name: &str, d: &Decimal| {
        RawValue::Object(object([
            ("var_name", string(name)),
            ("d", string(price_text(d))),
        ]))
    };
    object([
        ("stat", string(stat)),
        ("ai_t", alert_value(f, "ai_t")),
        ("al_id", string(g.id.as_str())),
        ("tsym", alert_value(f, "tsym")),
        ("exch", alert_value(f, "exch")),
        (
            "token",
            b.get("token").cloned().unwrap_or_else(|| string("")),
        ),
        ("remarks", string("")),
        ("validity", alert_value(f, "validity")),
        ("pp", b.get("pp").cloned().unwrap_or_else(|| string("2"))),
        ("ls", b.get("ls").cloned().unwrap_or_else(|| string("1"))),
        ("ti", b.get("ti").cloned().unwrap_or_else(|| string("0.05"))),
        ("norentm", string(placed.as_str())),
        ("upd_tm", string(placed.as_str())),
        ("d", string(price_text(&g.x))),
        ("trantype", first_value("trantype")),
        ("prctyp", first_value("prctyp")),
        ("qty", first_value("qty")),
        ("prc", first_value("prc")),
        ("prd", first_value("prd")),
        ("ordersource", string("API")),
        ("C", string("0")),
        ("place_order_params", RawValue::Object(first.clone())),
        ("place_order_params_leg2", RawValue::Object(second)),
        (
            "oivariable",
            RawValue::Array(vec![trigger("x", &g.x), trigger("y", &g.y)]),
        ),
    ])
}
