//! The bounded, merging hand-off of contract §9.7 (vectors `stream_backlog.json`) between the stream's producer and one
//! consumer: a FIFO of messages and control entries. [`Backlog::put`] never blocks and never fails: the stream's sink
//! calls it with the engine's lock held, so it only appends or merges.
//!
//! Once `limit` messages wait (control entries do not count), a touchline or depth feed (`tf` / `df`) of an instrument
//! (`e`, `tk`) may be merged into a waiting entry of the same instrument instead of being appended (latest value per
//! field wins; the entry keeps its position). Only the instrument's two newest waiting entries are considered: (a) the newest is a feed of the same
//! type: merge into it; (b) the newest is a feed of the other type and the second newest a feed of the same type: merge
//! into the second newest and copy the fields the newest's type can carry into the newest too. Otherwise it is
//! appended. Acks, order and position updates, unknown messages and control entries are never merged; nothing merges
//! across an entry of the same instrument, and nothing at all across a control entry. One WARNING when merging starts,
//! one when the backlog falls below `max(1, limit / 2)`.
//!
//! Not thread-safe on its own: the delivery layer keeps each backlog behind its own lock.

use std::collections::{HashMap, HashSet, VecDeque};

use bytes::Bytes;

use super::message_gen::{DepthFeed, StreamMessage, TouchlineFeed, decode_frame};
use crate::log::{SafeText, ts_warn};
use crate::models::support::ParseContext;
use crate::raw::{RawObject, RawValue};
use crate::text::Text;

/// One entry handed out: a message (rebuilt from its merged fields when something was merged into it), or a control
/// entry.
// A message is moved, never boxed: a box would add an allocation per message on the delivery path.
#[allow(clippy::large_enum_variant)]
pub(crate) enum Item<C> {
    Message(StreamMessage),
    Control(C),
}

/// Which feed a message is (only a feed of an instrument can be merged).
#[derive(Clone, Copy, PartialEq, Eq, Hash, Debug)]
enum Feed {
    Touchline,
    Depth,
}

/// An instrument: the `e` and `tk` of a message.
type Instrument = (Text, Text);

/// One waiting message.
struct Waiting {
    msg: StreamMessage,
    /// The merged fields, once something was merged in (the message's wire object plus the newer fields).
    merged: Option<RawObject>,
    instrument: Option<Instrument>,
    feed: Option<Feed>,
}

impl Waiting {
    /// The entry's current fields.
    fn fields(&self) -> &RawObject {
        self.merged.as_ref().unwrap_or_else(|| wire_of(&self.msg))
    }

    /// Overwrites the entry's fields with `from`'s values of `keys` (in place; new keys at the end).
    fn merge_in<'k>(&mut self, from: &RawObject, keys: impl Iterator<Item = &'k str>) {
        let merged = self
            .merged
            .get_or_insert_with(|| wire_of(&self.msg).clone());
        for key in keys {
            if let Some(value) = from.get(key) {
                merged.insert(key.to_owned(), value.clone());
            }
        }
    }
}

/// One waiting entry (moved, never boxed, as [`Item`]).
#[allow(clippy::large_enum_variant)]
enum Slot<C> {
    Message(Waiting),
    Control(C),
}

/// The two newest waiting entries of one instrument, by sequence number.
#[derive(Clone, Copy)]
struct Recent {
    older: Option<u64>,
    newest: u64,
}

/// The backlog described in the module comment.
pub(crate) struct Backlog<C> {
    limit: usize,
    entries: VecDeque<Slot<C>>,
    /// How many of `entries` are messages (the limit counts these, never control entries).
    messages: usize,
    /// The sequence number of the front entry; entry `i` has number `head + i`.
    head: u64,
    recent: HashMap<Instrument, Recent>,
    /// The `(feed, wire key)` pairs whose model names the key (bounded by the two models' keys).
    carried: HashSet<(Feed, String)>,
    merged: u64,
    merging: bool,
}

impl<C> Backlog<C> {
    /// An empty backlog; merging starts once `limit` messages wait (at least 1).
    pub(crate) fn new(limit: usize) -> Self {
        Self {
            limit: limit.max(1),
            entries: VecDeque::new(),
            messages: 0,
            head: 0,
            recent: HashMap::new(),
            carried: HashSet::new(),
            merged: 0,
            merging: false,
        }
    }

    /// Appends (or merges) one message. Never blocks.
    pub(crate) fn put(&mut self, msg: StreamMessage) {
        let instrument = instrument_of(&msg);
        let feed = match (&instrument, &msg) {
            (Some(_), StreamMessage::TouchlineFeed(_)) => Some(Feed::Touchline),
            (Some(_), StreamMessage::DepthFeed(_)) => Some(Feed::Depth),
            _ => None,
        };
        let entry = Waiting {
            msg,
            merged: None,
            instrument,
            feed,
        };
        if entry.feed.is_some() && self.messages >= self.limit {
            if let Some(target) = self.merge_target(&entry) {
                if let Some(target) = self.waiting_mut(target) {
                    let wire = wire_of(&entry.msg);
                    target.merge_in(wire, wire.keys());
                    target.msg = entry.msg;
                }
                self.merged += 1;
                if !self.merging {
                    self.merging = true;
                    ts_warn!(
                        T_STREAM,
                        SafeText::owned(format!(
                            "Stream consumer is falling behind ({} messages waiting); merging market-data \
                             updates per instrument",
                            self.messages
                        ))
                    );
                }
                return;
            }
        }
        let seq = self.head + self.entries.len() as u64;
        if let Some(instrument) = &entry.instrument {
            self.recent
                .entry(instrument.clone())
                .and_modify(|r| {
                    r.older = Some(r.newest);
                    r.newest = seq;
                })
                .or_insert(Recent {
                    older: None,
                    newest: seq,
                });
        }
        self.entries.push_back(Slot::Message(entry));
        self.messages += 1;
    }

    /// Appends a control entry: nothing that arrives later merges into an entry before it.
    pub(crate) fn put_control(&mut self, control: C) {
        self.recent.clear();
        self.entries.push_back(Slot::Control(control));
    }

    /// Takes the next entry, `None` when nothing waits.
    pub(crate) fn pop(&mut self) -> Option<Item<C>> {
        let slot = self.entries.pop_front()?;
        let seq = self.head;
        self.head += 1;
        let item = match slot {
            Slot::Control(c) => Item::Control(c),
            Slot::Message(entry) => {
                self.messages = self.messages.saturating_sub(1);
                if let Some(instrument) = &entry.instrument {
                    self.forget(instrument, seq);
                }
                Item::Message(rebuild(entry))
            }
        };
        if self.merging && self.messages < (self.limit / 2).max(1) {
            self.merging = false;
            ts_warn!(
                T_STREAM,
                SafeText::owned(format!(
                    "Stream consumer caught up ({} messages waiting); {} updates merged so far",
                    self.messages, self.merged
                ))
            );
        }
        Some(item)
    }

    /// The number of waiting entries.
    #[cfg(test)]
    pub(crate) fn len(&self) -> usize {
        self.entries.len()
    }

    /// How many messages were merged into an earlier waiting entry so far.
    #[cfg(test)]
    pub(crate) fn merged(&self) -> u64 {
        self.merged
    }

    /// The waiting message with sequence number `seq`.
    fn waiting_mut(&mut self, seq: u64) -> Option<&mut Waiting> {
        let index = usize::try_from(seq.checked_sub(self.head)?).ok()?;
        match self.entries.get_mut(index)? {
            Slot::Message(w) => Some(w),
            Slot::Control(_) => None,
        }
    }

    /// Drops the popped entry `seq` from its instrument's two newest (the oldest waiting entry is popped first).
    fn forget(&mut self, instrument: &Instrument, seq: u64) {
        let Some(recent) = self.recent.get_mut(instrument) else {
            return;
        };
        if recent.older == Some(seq) {
            recent.older = None;
        } else if recent.older.is_none() && recent.newest == seq {
            self.recent.remove(instrument);
        }
    }

    /// The waiting entry the feed `entry` merges into under rule a or b (for rule b, the newest entry already got its
    /// share of the fields); `None` when it must be appended.
    fn merge_target(&mut self, entry: &Waiting) -> Option<u64> {
        let (Some(instrument), Some(feed)) = (&entry.instrument, entry.feed) else {
            return None;
        };
        let recent = self.recent.get(instrument).copied()?;
        let feed_of = |b: &mut Self, seq: u64| b.waiting_mut(seq).and_then(|w| w.feed);
        let newest_feed = feed_of(self, recent.newest);
        let target = if newest_feed == Some(feed) {
            recent.newest // a
        } else {
            match (newest_feed, recent.older) {
                (Some(other), Some(older)) if feed_of(self, older) == Some(feed) => {
                    // b: the newest is delivered after the target, so it gets the newer values of the fields it can
                    // carry.
                    let wire = wire_of(&entry.msg);
                    let held: Vec<String> = match self.waiting_mut(recent.newest) {
                        Some(newest) => wire
                            .keys()
                            .filter(|k| !matches!(*k, "t" | "e" | "tk"))
                            .filter(|k| newest.fields().get(k).is_some())
                            .map(str::to_owned)
                            .collect(),
                        None => Vec::new(),
                    };
                    let shared: Vec<String> = wire
                        .keys()
                        .filter(|k| !matches!(*k, "t" | "e" | "tk"))
                        .filter(|k| held.iter().any(|h| h == k) || self.can_carry(other, k))
                        .map(str::to_owned)
                        .collect();
                    if let Some(newest) = self.waiting_mut(recent.newest) {
                        newest.merge_in(wire, shared.iter().map(String::as_str));
                    }
                    older
                }
                _ => return None,
            }
        };
        Some(target)
    }

    /// Whether the model of `feed` names the wire key `key`: found by parsing `{"t": <feed>, <key>: null}`, where a key
    /// the model does not name lands in its `extra()` (a null is absent for every field type, so the probe never
    /// fails the record). Only named keys are cached (a server cannot grow the cache).
    fn can_carry(&mut self, feed: Feed, key: &str) -> bool {
        if self.carried.contains(&(feed, key.to_owned())) {
            return true;
        }
        let mut probe = RawObject::new();
        let t = match feed {
            Feed::Touchline => "tf",
            Feed::Depth => "df",
        };
        probe.insert("t".to_owned(), RawValue::String(t.to_owned()));
        probe.insert(key.to_owned(), RawValue::Null);
        let json = probe.to_json_string();
        let named = match feed {
            Feed::Touchline => {
                TouchlineFeed::from_wire(&json).map(|m| m.extra().get(key).is_none())
            }
            Feed::Depth => DepthFeed::from_wire(&json).map(|m| m.extra().get(key).is_none()),
        }
        .unwrap_or(false);
        if named {
            self.carried.insert((feed, key.to_owned()));
        }
        named
    }
}

/// The waiting message as delivered: rebuilt from its merged fields when something was merged into it.
fn rebuild(entry: Waiting) -> StreamMessage {
    let Some(merged) = entry.merged else {
        return entry.msg;
    };
    let frame = Bytes::from(merged.to_json_string().into_bytes());
    // A fresh parse context: each field was already reported when its message arrived.
    match decode_frame(frame, &mut ParseContext::new()) {
        Ok(rebuilt) if rebuilt.message_type() == entry.msg.message_type() => rebuilt,
        _ => {
            // Deliver the latest update rather than nothing.
            ts_warn!(
                T_STREAM,
                SafeText::owned(format!(
                    "Could not rebuild a merged '{}' stream message",
                    entry.msg.message_type()
                ))
            );
            entry.msg
        }
    }
}

/// The instrument of a message (contract §9.7: read from the raw message): the wire text of `e` and `tk` of a touchline
/// or depth message, or of an unknown message that carries both (not null); `None` otherwise.
///
/// For the four typed messages the typed fields are read first: a `str` field holds exactly the wire text of a string
/// or a number (`"22"` and `22` are both `22`), and any other JSON type fails the model (the message is then unknown
/// and read from its wire object), so a typed field that is present always equals the wire text and costs no parse.
/// Only when a typed field is empty is the wire object read (`raw()`), so the result is the wire text in every case.
fn instrument_of(msg: &StreamMessage) -> Option<Instrument> {
    let (e, tk) = match msg {
        StreamMessage::TouchlineAck(m) => (m.exchange.as_ref(), m.token.as_ref()),
        StreamMessage::TouchlineFeed(m) => (m.exchange.as_ref(), m.token.as_ref()),
        StreamMessage::DepthAck(m) => (m.exchange.as_ref(), m.token.as_ref()),
        StreamMessage::DepthFeed(m) => (m.exchange.as_ref(), m.token.as_ref()),
        StreamMessage::Unknown(o) => return wire_instrument(o),
        _ => return None,
    };
    match (e, tk) {
        (Some(e), Some(tk)) => Some((e.clone(), tk.clone())),
        _ => wire_instrument(wire_of(msg)),
    }
}

/// The wire text of `e` and `tk` of a wire object, both present and not null.
fn wire_instrument(o: &RawObject) -> Option<Instrument> {
    Some((key_text(o.get("e")?)?, key_text(o.get("tk")?)?))
}

/// A value's text for an instrument key: a string as itself, any other value but null as its JSON text.
fn key_text(value: &RawValue) -> Option<Text> {
    match value {
        RawValue::Null => None,
        RawValue::String(s) => Some(Text::copy_of(s)),
        RawValue::Number(n) => Some(Text::copy_of(n.as_str())),
        other => Some(Text::copy_of(&other.to_json_string())),
    }
}

/// The wire object of a message (`raw()`; for an unknown message, the object itself).
pub(crate) fn wire_of(msg: &StreamMessage) -> &RawObject {
    match msg {
        StreamMessage::ConnectAck(m) => m.raw(),
        StreamMessage::TouchlineAck(m) => m.raw(),
        StreamMessage::TouchlineFeed(m) => m.raw(),
        StreamMessage::DepthAck(m) => m.raw(),
        StreamMessage::DepthFeed(m) => m.raw(),
        StreamMessage::OrderUpdate(m) => m.raw(),
        StreamMessage::PositionAck(m) => m.raw(),
        StreamMessage::PositionUpdate(m) => m.raw(),
        StreamMessage::UnsubscribeAck(m) => m.raw(),
        StreamMessage::HeartbeatAck(m) => m.raw(),
        StreamMessage::Unknown(o) => o,
    }
}

#[cfg(test)]
#[allow(
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::panic,
    clippy::indexing_slicing
)]
mod tests {
    use std::convert::Infallible;

    use super::*;

    /// The message the reader hands on for `json` (a frame failing its model as `Unknown`).
    fn msg(json: &str) -> StreamMessage {
        match decode_frame(Bytes::from(json.to_owned()), &mut ParseContext::new()) {
            Ok(m) => m,
            Err(failure) => failure.message,
        }
    }

    /// The delivered `lp` (or `t` when there is none) of every waiting entry, in order.
    fn drain(b: &mut Backlog<Infallible>) -> Vec<String> {
        std::iter::from_fn(|| b.pop())
            .map(|item| match item {
                Item::Message(m) => match wire_of(&m).get("lp") {
                    Some(RawValue::String(s)) => s.clone(),
                    _ => m.message_type().to_owned(),
                },
                Item::Control(never) => match never {},
            })
            .collect()
    }

    /// The limit counts waiting messages only: control entries never make merging start early.
    #[test]
    fn control_entries_do_not_count_toward_the_limit() {
        let mut b: Backlog<u8> = Backlog::new(2);
        b.put_control(1);
        b.put_control(2);
        b.put(msg(r#"{"t":"tf","e":"NSE","tk":"22","lp":"1"}"#));
        b.put(msg(r#"{"t":"tf","e":"NSE","tk":"22","lp":"2"}"#));
        assert_eq!(b.merged(), 0, "merged with one message waiting");
        assert_eq!(b.len(), 4);
        // Two messages wait now: the next one merges.
        b.put(msg(r#"{"t":"tf","e":"NSE","tk":"22","lp":"3"}"#));
        assert_eq!(b.merged(), 1);
    }

    #[test]
    fn an_ack_whose_token_is_a_json_number_is_a_barrier_for_the_same_instrument() {
        let mut b: Backlog<Infallible> = Backlog::new(1);
        b.put(msg(r#"{"t":"tf","e":"NSE","tk":"22","lp":"1"}"#));
        b.put(msg(r#"{"t":"tk","e":"NSE","tk":22,"lp":"1.5"}"#));
        b.put(msg(r#"{"t":"tf","e":"NSE","tk":"22","lp":"2"}"#));
        assert_eq!(b.merged(), 0);
        assert_eq!(drain(&mut b), ["1", "1.5", "2"]);
    }

    #[test]
    fn the_instrument_is_the_wire_text_of_e_and_tk_whatever_their_json_type() {
        // A `tk` no model can hold (a boolean) fails the feed's model: it is an unknown message, whose `tk` is read
        // as its wire text (`true`), so it is a barrier for feeds of `"tk":"true"`.
        let mut b: Backlog<Infallible> = Backlog::new(1);
        b.put(msg(r#"{"t":"tf","e":"NSE","tk":"true","lp":"1"}"#));
        let unknown = msg(r#"{"t":"tf","e":"NSE","tk":true,"lp":"1.5"}"#);
        assert!(matches!(unknown, StreamMessage::Unknown(_)), "{unknown:?}");
        b.put(unknown);
        b.put(msg(r#"{"t":"tf","e":"NSE","tk":"true","lp":"2"}"#));
        assert_eq!(b.merged(), 0);
        assert_eq!(drain(&mut b), ["1", "1.5", "2"]);
        // A JSON number is read as its text (the typed field holds the same text): an ack of `"tk":22` is a barrier,
        // and feeds of `22` and `"22"` are one instrument.
        let mut b: Backlog<Infallible> = Backlog::new(1);
        b.put(msg(r#"{"t":"tf","e":"NSE","tk":22,"lp":"1"}"#));
        b.put(msg(r#"{"t":"tk","e":"NSE","tk":22,"lp":"1.5"}"#));
        b.put(msg(r#"{"t":"tf","e":"NSE","tk":"22","lp":"2"}"#));
        assert_eq!(b.merged(), 0);
        // A number and the same digits as a string are one instrument (the wire text), as Go reads it.
        let mut b: Backlog<Infallible> = Backlog::new(1);
        b.put(msg(r#"{"t":"tf","e":"NSE","tk":22,"lp":"1"}"#));
        b.put(msg(r#"{"t":"tf","e":"NSE","tk":"22","lp":"2"}"#));
        assert_eq!(b.merged(), 1);
        // A null `tk` is no instrument: never merged.
        let mut b: Backlog<Infallible> = Backlog::new(1);
        b.put(msg(r#"{"t":"tf","e":"NSE","tk":null,"lp":"1"}"#));
        b.put(msg(r#"{"t":"tf","e":"NSE","tk":null,"lp":"2"}"#));
        assert_eq!(b.merged(), 0);
    }
}
