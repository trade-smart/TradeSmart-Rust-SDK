//! Request times ([`TimeInput`]) and India Standard Time ([`IST`]).

use std::fmt;

use chrono::{DateTime, FixedOffset, NaiveDate, NaiveDateTime, NaiveTime, TimeZone, Utc};

/// India Standard Time: a fixed UTC+05:30 with no daylight saving (no time-zone database is needed). Date-time
/// fields read from the server are at this offset, and a date given as a [`TimeInput`] means 00:00 IST that day.
#[allow(clippy::panic)] // evaluated at compile time: it cannot panic at run time
pub const IST: FixedOffset = match FixedOffset::east_opt(19_800) {
    Some(offset) => offset,
    None => panic!("UTC+05:30 is a valid offset"),
};

/// A request value the SDK refuses before sending anything: the contract's field name (`time` for every time
/// input) and a fixed reason that never holds the value; it becomes a `RequestValidation` error.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct FieldInput {
    pub(crate) field: &'static str,
    pub(crate) reason: &'static str,
}

impl fmt::Display for FieldInput {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "invalid {}: {}", self.field, self.reason)
    }
}

/// What a [`TimeInput`] holds.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Form {
    Instant(DateTime<Utc>),
    Epoch(i64),
    Date(NaiveDate),
    Naive(NaiveDateTime),
    Refused,
}

/// A request time (the from/to of the history calls): an instant, epoch seconds or a date (00:00 IST that day).
///
/// Build one from a [`DateTime`] in any time zone, a [`NaiveDate`], [`TimeInput::epoch`] or [`TimeInput::text`]. A
/// [`NaiveDateTime`] converts too, but is refused when the call is made (a `RequestValidation` error on field
/// `time`, nothing sent): its instant would depend on a guessed time zone.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct TimeInput(Form);

impl TimeInput {
    /// `seconds` since 1970-01-01T00:00:00Z.
    pub fn epoch(seconds: i64) -> Self {
        Self(Form::Epoch(seconds))
    }

    /// A time from text: an RFC 3339 date-time with an offset (`2026-11-30T09:15:00+05:30` or `...Z`) is that
    /// instant, and `YYYY-MM-DD` is 00:00 IST that day. Anything else, including a date-time without an offset, is
    /// refused when the call is made.
    pub fn text(s: &str) -> Self {
        if let Ok(t) = DateTime::parse_from_rfc3339(s) {
            return Self::from(t);
        }
        match iso_date(s) {
            Some(d) => Self::from(d),
            None => Self(Form::Refused),
        }
    }

    /// Epoch seconds: an instant with its fraction of a second truncated toward zero, a date at 00:00 IST, epoch
    /// seconds as they are; a naive date-time or refused text is a [`FieldInput`] on field `time`.
    pub(crate) fn epoch_seconds(&self) -> Result<i64, FieldInput> {
        let refused = |reason| FieldInput {
            field: "time",
            reason,
        };
        match self.0 {
            Form::Instant(t) => {
                let seconds = t.timestamp();
                // timestamp() rounds down; the contract truncates toward zero.
                Ok(if seconds < 0 && t.timestamp_subsec_nanos() > 0 {
                    seconds + 1
                } else {
                    seconds
                })
            }
            Form::Epoch(seconds) => Ok(seconds),
            Form::Date(d) => d
                .and_time(NaiveTime::MIN)
                .and_local_timezone(IST)
                .single()
                .map(|t| t.timestamp())
                .ok_or(refused("the date is out of range")),
            Form::Naive(_) => Err(refused(
                "a date-time needs a time zone (a naive date-time is refused)",
            )),
            Form::Refused => Err(refused(
                "must be an RFC 3339 date-time with an offset or a date YYYY-MM-DD",
            )),
        }
    }
}

impl TimeInput {
    /// The IST date of the input (a live option chain's expiry): a date as it is, an instant or epoch seconds by its
    /// date in IST; `None` for a naive date-time, refused text or an epoch out of range.
    pub(crate) fn ist_date(&self) -> Option<NaiveDate> {
        match self.0 {
            Form::Date(d) => Some(d),
            Form::Instant(t) => Some(t.with_timezone(&IST).date_naive()),
            Form::Epoch(seconds) => DateTime::<Utc>::from_timestamp(seconds, 0)
                .map(|t| t.with_timezone(&IST).date_naive()),
            Form::Naive(_) | Form::Refused => None,
        }
    }
}

/// `YYYY-MM-DD` with ASCII digits, as a date that exists.
fn iso_date(s: &str) -> Option<NaiveDate> {
    let b = s.as_bytes();
    let shape_ok = b.len() == 10
        && b.iter().enumerate().all(|(i, c)| {
            if i == 4 || i == 7 {
                *c == b'-'
            } else {
                c.is_ascii_digit()
            }
        });
    if !shape_ok {
        return None;
    }
    let field = |range: std::ops::Range<usize>| s.get(range).and_then(|t| t.parse::<u32>().ok());
    let year = i32::try_from(field(0..4)?).ok()?;
    NaiveDate::from_ymd_opt(year, field(5..7)?, field(8..10)?)
}

impl<Tz: TimeZone> From<DateTime<Tz>> for TimeInput {
    fn from(t: DateTime<Tz>) -> Self {
        Self(Form::Instant(t.with_timezone(&Utc)))
    }
}

impl From<NaiveDate> for TimeInput {
    fn from(d: NaiveDate) -> Self {
        Self(Form::Date(d))
    }
}

impl From<NaiveDateTime> for TimeInput {
    fn from(t: NaiveDateTime) -> Self {
        Self(Form::Naive(t))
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
    use super::*;

    fn date(y: i32, m: u32, d: u32) -> NaiveDate {
        NaiveDate::from_ymd_opt(y, m, d).unwrap()
    }

    fn refused_on_time(input: TimeInput) {
        let err = input.epoch_seconds().unwrap_err();
        assert_eq!(err.field, "time");
    }

    #[test]
    fn ist_is_plus_05_30() {
        assert_eq!(IST.local_minus_utc(), 19_800);
        assert_eq!(IST.to_string(), "+05:30");
    }

    #[test]
    fn a_date_is_00_00_ist() {
        let want = DateTime::parse_from_rfc3339("2026-11-30T00:00:00+05:30")
            .unwrap()
            .timestamp();
        assert_eq!(
            TimeInput::from(date(2026, 11, 30)).epoch_seconds(),
            Ok(want)
        );
        assert_eq!(want, 1_795_977_000);
    }

    #[test]
    fn an_instant_in_any_zone_is_that_instant() {
        let utc = Utc.with_ymd_and_hms(2026, 11, 10, 3, 45, 0).unwrap();
        assert_eq!(TimeInput::from(utc).epoch_seconds(), Ok(1_794_282_300));
        let ist = IST.with_ymd_and_hms(2026, 11, 10, 9, 15, 0).unwrap();
        assert_eq!(TimeInput::from(ist).epoch_seconds(), Ok(1_794_282_300));
        let fraction = DateTime::parse_from_rfc3339("2026-11-10T09:15:00.900+05:30").unwrap();
        assert_eq!(TimeInput::from(fraction).epoch_seconds(), Ok(1_794_282_300));
        let before_1970 = DateTime::parse_from_rfc3339("1969-12-31T23:59:58.500Z").unwrap();
        assert_eq!(
            TimeInput::from(before_1970).epoch_seconds(),
            Ok(-1),
            "truncated toward zero"
        );
    }

    #[test]
    fn epoch_seconds_pass_through() {
        assert_eq!(
            TimeInput::epoch(1_794_282_300).epoch_seconds(),
            Ok(1_794_282_300)
        );
        assert_eq!(TimeInput::epoch(-5).epoch_seconds(), Ok(-5));
    }

    #[test]
    fn text_forms() {
        assert_eq!(
            TimeInput::text("2026-11-30"),
            TimeInput::from(date(2026, 11, 30))
        );
        assert_eq!(
            TimeInput::text("2026-11-30T09:15:00+05:30").epoch_seconds(),
            Ok(DateTime::parse_from_rfc3339("2026-11-30T09:15:00+05:30")
                .unwrap()
                .timestamp())
        );
        assert_eq!(
            TimeInput::text("2026-11-10T03:45:00Z").epoch_seconds(),
            Ok(1_794_282_300)
        );
        for refused in [
            "2026-11-30T09:15:00",
            "2026-02-30",
            "2026-1-30",
            "30-11-2026",
            "",
            " 2026-11-30",
            "２０２６-11-30",
            "SYNTHETIC",
        ] {
            refused_on_time(TimeInput::text(refused));
        }
    }

    #[test]
    fn a_naive_date_time_is_refused_on_time() {
        let naive = date(2026, 11, 30).and_hms_opt(9, 15, 0).unwrap();
        refused_on_time(TimeInput::from(naive));
    }

    #[test]
    fn a_refusal_holds_no_text() {
        let err = TimeInput::text("SYNTHETIC-2026")
            .epoch_seconds()
            .unwrap_err();
        assert!(!err.to_string().contains("SYNTHETIC"), "{err}");
        assert!(err.to_string().starts_with("invalid time: "), "{err}");
    }
}
