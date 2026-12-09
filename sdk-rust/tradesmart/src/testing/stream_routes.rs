//! The stream protocol of the offline broker (documented): what it answers to each client message, and the messages
//! the state sends by itself.
//!
//! `a` → `ak`; `t` / `d` → one `tk` / `dk` per key with the instrument's current quote; `u` → `uk` (same `k`); `ud` →
//! `udk`; `o` → nothing (order updates have no acknowledgement); `uo` → `uok`; `p` → `pk`; `up` → `upk`; `h` → `hk`
//! unless the stream is silenced; anything else, or a frame that is not a JSON object, is ignored. And the state's
//! own messages: `om` after every order change, `pm` after a fill, `tf` and `df` after a tick.

use chrono::{DateTime, Utc};
use tokio::sync::mpsc::UnboundedSender;

use super::replies::{
    Fill, average_text, base, epoch_text, exchange_order_id, field, fill_time, object,
    optional_price, payload_text, price_text, put, string,
};
use super::state::{Key, OfflineOrder, State};
use crate::client::utc_now;
use crate::core::json::parse_json;
use crate::raw::{RawObject, RawValue};

/// The depth levels of a `dk` besides the first: prices and quantities.
const DEPTH_PRICES: [&str; 2] = ["bp", "sp"];
const DEPTH_QUANTITIES: [&str; 4] = ["bq", "sq", "bo", "so"];

/// The `PositionBook` keys a `pm` repeats.
const POSITION_UPDATE_KEYS: [&str; 24] = [
    "exch",
    "token",
    "tsym",
    "uid",
    "actid",
    "prd",
    "daybuyqty",
    "daysellqty",
    "daybuyamt",
    "daysellamt",
    "cfbuyqty",
    "cfsellqty",
    "cfbuyamt",
    "cfsellamt",
    "openbuyqty",
    "opensellqty",
    "openbuyamt",
    "opensellamt",
    "rpnl",
    "netqty",
    "totbuyamt",
    "totsellamt",
    "totbuyavgprc",
    "totsellavgprc",
];

// ----- answers to the client -----

/// Answers one frame of the connection `id` (its replies go to `outbox`, in order with the state's messages).
pub(crate) fn reply(state: &State, id: u64, outbox: &UnboundedSender<String>, frame: &[u8]) {
    let Ok(RawValue::Object(message)) = parse_json(frame) else {
        return; // not a JSON object: ignored
    };
    let hub = &state.hub;
    let send = |m: &RawObject| {
        // The connection has ended when this fails: nothing to answer.
        let _ = outbox.send(m.to_json_string());
    };
    match field(&message, "t").as_str() {
        "a" => {
            let refused = hub.take_refusal();
            send(&connect_ack(&field(&message, "uid"), !refused));
        }
        "h" => {
            if !hub.is_silenced() {
                send(&object([
                    ("t", string("hk")),
                    ("ft", string(epoch_text(utc_now()))),
                ]));
            }
        }
        kind @ ("t" | "d") => subscribe(state, id, kind == "d", &keys(&message), outbox),
        "u" => {
            hub.update(id, |c| {
                for k in keys(&message) {
                    c.touchline.remove(&k);
                }
            });
            send(&object([
                ("t", string("uk")),
                ("k", string(field(&message, "k"))),
            ]));
        }
        "ud" => {
            hub.update(id, |c| {
                for k in keys(&message) {
                    c.depth.remove(&k);
                }
            });
            send(&object([("t", string("udk"))]));
        }
        // Documented: no acknowledgement.
        "o" => hub.update(id, |c| c.orders = true),
        "uo" => {
            hub.update(id, |c| c.orders = false);
            send(&object([("t", string("uok"))]));
        }
        "p" => {
            hub.update(id, |c| c.positions = true);
            send(&object([
                ("t", string("pk")),
                ("uid", string(field(&message, "uid"))),
            ]));
        }
        "up" => {
            hub.update(id, |c| c.positions = false);
            send(&object([("t", string("upk"))]));
        }
        _ => {}
    }
}

/// Adds the keys of a `t` (or, `depth`, a `d`) and queues one `tk` (`dk`) per key with the current quote. The state
/// stays locked throughout, so a tick made meanwhile is queued after the acknowledgement, never before.
fn subscribe(
    state: &State,
    id: u64,
    depth: bool,
    keys: &[String],
    outbox: &UnboundedSender<String>,
) {
    let kind = if depth { "dk" } else { "tk" };
    let now = utc_now();
    let book = state.lock();
    state.hub.update(id, |c| {
        let set = if depth {
            &mut c.depth
        } else {
            &mut c.touchline
        };
        set.extend(keys.iter().cloned());
    });
    for k in keys {
        let (exchange, token) = k.split_once('|').unwrap_or((k.as_str(), ""));
        let key: Key = (exchange.to_owned(), token.to_owned());
        let fields = book.quotes.get(&key).map_or(&[][..], Vec::as_slice);
        let ack = quote_snapshot(kind, exchange, token, book.instrument(&key), fields, now);
        let _ = outbox.send(ack.to_json_string());
    }
    drop(book);
}

/// The instrument keys of a message's `k` (`NSE|22#NSE|23`), empty parts skipped.
fn keys(message: &RawObject) -> Vec<String> {
    field(message, "k")
        .split('#')
        .filter(|k| !k.is_empty())
        .map(str::to_owned)
        .collect()
}

// ----- messages -----

/// The connect acknowledgement: `s` `OK` as observed live, `Not_Ok` when refused.
pub(crate) fn connect_ack(uid: &str, ok: bool) -> RawObject {
    object([
        ("t", string("ak")),
        ("uid", string(uid)),
        ("s", string(if ok { "OK" } else { "Not_Ok" })),
    ])
}

/// A `tk` or `dk`: the instrument's current quote, zero where nothing was set.
pub(crate) fn quote_snapshot(
    kind: &str,
    exchange: &str,
    token: &str,
    instrument: Option<&RawObject>,
    fields: &[(String, String)],
    now: DateTime<Utc>,
) -> RawObject {
    let b = base(instrument);
    let from_base = |key: &str| b.get(key).cloned().unwrap_or_else(|| string(""));
    let mut message = object([
        ("t", string(kind)),
        ("e", string(exchange)),
        ("tk", string(token)),
        (
            "ts",
            string(instrument.map(|i| field(i, "tsym")).unwrap_or_default()),
        ),
        ("pp", from_base("pp")),
        ("ti", from_base("ti")),
        ("ls", from_base("ls")),
        ("pc", string("0.00")),
        ("poi", string("0")),
        ("toi", string("0")),
        ("ft", string(epoch_text(now))),
    ]);
    for key in ["lp", "o", "h", "l", "c", "ap", "bp1", "sp1"] {
        put(&mut message, key, string("0.00"));
    }
    for key in ["v", "oi", "bq1", "sq1"] {
        put(&mut message, key, string("0"));
    }
    if kind == "dk" {
        for (prefixes, zero) in [(&DEPTH_PRICES[..], "0.00"), (&DEPTH_QUANTITIES[..], "0")] {
            for prefix in prefixes {
                for level in 1..=5 {
                    let key = format!("{prefix}{level}");
                    if message.get(&key).is_none() {
                        put(&mut message, &key, string(zero));
                    }
                }
            }
        }
        for key in ["cp", "lc", "uc", "ue", "le", "52h", "52l"] {
            put(&mut message, key, string("0.00"));
        }
        put(&mut message, "ltt", string(""));
        for key in ["ltq", "tbq", "tsq"] {
            put(&mut message, key, string("0"));
        }
    }
    for (key, value) in fields {
        if key != "tsym" && key != "token" {
            put(&mut message, key, string(value.as_str()));
        }
    }
    put(&mut message, "t", string(kind));
    message
}

/// A `tf` or `df`: only the changed fields besides `t`, `e`, `tk` and `ft`.
pub(crate) fn quote_feed(
    kind: &str,
    exchange: &str,
    token: &str,
    fields: &[(String, String)],
    now: DateTime<Utc>,
) -> RawObject {
    let mut message = object([
        ("t", string(kind)),
        ("e", string(exchange)),
        ("tk", string(token)),
    ]);
    for (key, value) in fields {
        put(&mut message, key, string(value.as_str()));
    }
    put(&mut message, "ft", string(epoch_text(now)));
    message
}

/// The `om` of a change of the order, reported as `report`; `fill` is the fill when the change is one.
pub(crate) fn order_update(
    o: &OfflineOrder,
    client_id: &str,
    now: DateTime<Utc>,
    report: &str,
    fill: Option<&Fill>,
) -> RawObject {
    let exchange_id = if o.status == "PENDING" || o.status == "REJECTED" {
        String::new()
    } else {
        exchange_order_id(o)
    };
    let cancelled = if o.status == "CANCELED" {
        o.quantity - o.filled_quantity
    } else {
        0
    };
    let nanos = now.timestamp_micros().saturating_mul(1000);
    object([
        ("t", string("om")),
        ("norenordno", string(o.id.as_str())),
        ("uid", string(client_id)),
        ("actid", string(client_id)),
        ("exch", string(o.exchange.as_str())),
        ("tsym", string(o.symbol.as_str())),
        ("qty", string(o.quantity.to_string())),
        ("prc", string(optional_price(o.price.as_ref(), "0.00"))),
        ("pcode", string(o.product.as_str())),
        ("status", string(o.status.as_str())),
        ("reporttype", string(report)),
        ("trantype", string(o.side.as_str())),
        ("prctyp", string(o.order_type.as_str())),
        ("ret", string(payload_text(o, "ret", "DAY"))),
        ("fillshares", string(o.filled_quantity.to_string())),
        (
            "avgprc",
            string(
                o.average_price
                    .as_ref()
                    .map(average_text)
                    .unwrap_or_default(),
            ),
        ),
        (
            "fltm",
            string(fill.map(|_| fill_time(now)).unwrap_or_default()),
        ),
        (
            "flid",
            string(fill.map(|f| f.id.clone()).unwrap_or_default()),
        ),
        (
            "flqty",
            string(fill.map(|f| f.quantity.to_string()).unwrap_or_default()),
        ),
        (
            "flprc",
            string(fill.map(|f| price_text(&f.price)).unwrap_or_default()),
        ),
        (
            "rejreason",
            string(o.reject_reason.clone().unwrap_or_default()),
        ),
        ("exchordid", string(exchange_id)),
        ("cancelqty", string(cancelled.to_string())),
        ("remarks", string(payload_text(o, "remarks", ""))),
        ("dscqty", string(payload_text(o, "dscqty", "0"))),
        (
            "trgprc",
            string(optional_price(o.trigger_price.as_ref(), "0.00")),
        ),
        ("exch_tm", string(fill_time(now))),
        ("amo", string("No")),
        ("tm", string(epoch_text(now))),
        ("ntm", string(nanos.to_string())),
    ])
}

/// The `pm` of a position record.
pub(crate) fn position_update(row: &RawObject) -> RawObject {
    let mut message = object([("t", string("pm"))]);
    for key in POSITION_UPDATE_KEYS {
        put(
            &mut message,
            key,
            row.get(key).cloned().unwrap_or_else(|| string("")),
        );
    }
    let or_zero = |key: &str| row.get(key).cloned().unwrap_or_else(|| string("0.00"));
    put(&mut message, "buyavgprc", or_zero("totbuyavgprc"));
    put(&mut message, "sellavgprc", or_zero("totsellavgprc"));
    let child = object([
        ("exch", string(field(row, "exch"))),
        ("tsym", string(field(row, "tsym"))),
        (
            "netqty",
            row.get("netqty").cloned().unwrap_or(RawValue::Null),
        ),
    ]);
    put(
        &mut message,
        "child_orders",
        RawValue::Array(vec![RawValue::Object(child)]),
    );
    message
}
