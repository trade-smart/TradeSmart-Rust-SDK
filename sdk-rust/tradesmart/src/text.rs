//! [`Text`]: the text fields of the models.

use std::borrow::Borrow;
use std::cmp::Ordering;
use std::fmt;
use std::hash::{Hash, Hasher};
use std::ops::Deref;

use bytes::Bytes;

use crate::core::redact::redact_clean;

/// An immutable text value of a model field (ids, symbols, tokens, messages).
///
/// It shares the memory of the frame or body it was read from (a field read from a stream frame costs no
/// allocation), and reads as a `&str` everywhere: it dereferences to [`str`], and compares, hashes and orders as
/// `str` does, so `text == "NSE"`, `map.get("NSE")` on a `HashMap<Text, _>` and `text.as_deref()` on an
/// `Option<Text>` all work. [`Text::into_string`] gives an owned `String`. `Display` writes the text and honours
/// width, alignment and precision as `str` does (`{:>8}`, `{:.3}`); `Debug` writes it redacted and with control
/// characters replaced, as the SDK's errors do.
///
/// Because it shares that memory, a `Text` read from a stream frame or a response body keeps the whole frame or body
/// alive for as long as the `Text` (or any clone of it) lives. To keep one field for a long time without holding the
/// rest, detach it with [`Text::into_string`] (or `String::from(text)`), which copies just the field.
#[derive(Clone, Default)]
pub struct Text(Bytes);

impl Text {
    /// The text as a string slice.
    pub fn as_str(&self) -> &str {
        // The bytes are UTF-8 by construction (every constructor takes a `str`), so the fallback is never used.
        let text = std::str::from_utf8(&self.0);
        debug_assert!(text.is_ok(), "Text holds invalid UTF-8");
        text.unwrap_or_default()
    }

    /// The text as an owned `String` (a copy that no longer holds the frame or body it was read from).
    pub fn into_string(self) -> String {
        self.as_str().to_owned()
    }

    /// The text `s` sharing `src`'s memory when `s` lies inside `src` (a reference count, no allocation); otherwise
    /// (an unescaped copy, for example) a copy of `s`.
    pub(crate) fn from_frame(src: &Bytes, s: &str) -> Self {
        if s.is_empty() {
            return Self::default();
        }
        let base = src.as_ptr() as usize;
        let offset = (s.as_ptr() as usize).checked_sub(base);
        match offset.and_then(|start| Some((start, start.checked_add(s.len())?))) {
            Some((start, end)) if end <= src.len() => Self(src.slice(start..end)),
            _ => Self::copy_of(s),
        }
    }

    /// A copy of `s` (one allocation).
    pub(crate) fn copy_of(s: &str) -> Self {
        Self(Bytes::copy_from_slice(s.as_bytes()))
    }
}

impl Deref for Text {
    type Target = str;

    fn deref(&self) -> &str {
        self.as_str()
    }
}

impl AsRef<str> for Text {
    fn as_ref(&self) -> &str {
        self.as_str()
    }
}

impl Borrow<str> for Text {
    fn borrow(&self) -> &str {
        self.as_str()
    }
}

impl From<String> for Text {
    fn from(s: String) -> Self {
        Self(Bytes::from(s))
    }
}

impl From<&'static str> for Text {
    fn from(s: &'static str) -> Self {
        Self(Bytes::from_static(s.as_bytes()))
    }
}

impl From<Text> for String {
    fn from(t: Text) -> Self {
        t.into_string()
    }
}

impl PartialEq for Text {
    fn eq(&self, other: &Self) -> bool {
        self.as_str() == other.as_str()
    }
}

impl Eq for Text {}

impl PartialEq<str> for Text {
    fn eq(&self, other: &str) -> bool {
        self.as_str() == other
    }
}

impl PartialEq<&str> for Text {
    fn eq(&self, other: &&str) -> bool {
        self.as_str() == *other
    }
}

impl PartialEq<String> for Text {
    fn eq(&self, other: &String) -> bool {
        self.as_str() == other
    }
}

impl PartialEq<Text> for str {
    fn eq(&self, other: &Text) -> bool {
        self == other.as_str()
    }
}

impl PartialEq<Text> for &str {
    fn eq(&self, other: &Text) -> bool {
        *self == other.as_str()
    }
}

impl PartialEq<Text> for String {
    fn eq(&self, other: &Text) -> bool {
        self == other.as_str()
    }
}

impl PartialOrd for Text {
    fn partial_cmp(&self, other: &Self) -> Option<Ordering> {
        Some(self.cmp(other))
    }
}

impl Ord for Text {
    fn cmp(&self, other: &Self) -> Ordering {
        self.as_str().cmp(other.as_str())
    }
}

impl Hash for Text {
    fn hash<H: Hasher>(&self, state: &mut H) {
        self.as_str().hash(state);
    }
}

impl fmt::Display for Text {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        fmt::Display::fmt(self.as_str(), f)
    }
}

impl fmt::Debug for Text {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        fmt::Debug::fmt(&redact_clean(self.as_str()), f)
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
    use std::collections::{BTreeSet, HashMap};

    use bytes::Bytes;

    use super::*;

    #[test]
    fn text_compares_hashes_and_orders_as_str() {
        let a = Text::from("NSE");
        let b = Text::from(String::from("NSE"));
        assert_eq!(a, b);
        assert_eq!(a, "NSE");
        assert_eq!(a, *"NSE");
        assert_eq!(a, String::from("NSE"));
        assert_eq!("NSE", a);
        assert_eq!(String::from("NSE"), a);
        let (first, second) = (Text::from("A"), Text::from("B"));
        assert_eq!(first.cmp(&second), std::cmp::Ordering::Less);
        let mut map = HashMap::new();
        map.insert(a.clone(), 1);
        assert_eq!(map.get("NSE"), Some(&1));
        let set: BTreeSet<Text> = [Text::from("b"), Text::from("a")].into();
        assert_eq!(
            set.iter().map(|t| t.as_str()).collect::<Vec<_>>(),
            ["a", "b"]
        );
        assert_eq!(a.len(), 3);
        assert_eq!(AsRef::<str>::as_ref(&a), "NSE");
        assert_eq!(a.clone().into_string(), "NSE");
        assert_eq!(a.to_string(), "NSE");
        assert_eq!(Text::default(), "");
    }

    #[test]
    fn display_honours_width_alignment_and_precision() {
        let t = Text::from("NSE");
        assert_eq!(format!("{t:>6}|"), "   NSE|");
        assert_eq!(format!("{t:<6}|"), "NSE   |");
        assert_eq!(format!("{t:^7}|"), "  NSE  |");
        assert_eq!(format!("{t:*>5}"), "**NSE");
        assert_eq!(format!("{t:.2}"), "NS");
        assert_eq!(format!("{t}"), "NSE");
    }

    #[test]
    #[cfg(debug_assertions)]
    #[should_panic(expected = "Text holds invalid UTF-8")]
    fn invalid_utf8_is_caught_in_a_debug_build() {
        let _ = Text(Bytes::from_static(b"\xff")).as_str();
    }

    #[test]
    fn debug_redacts_and_cleans() {
        let t = Text::from("Bearer abc\u{1b}");
        let debug = format!("{t:?}");
        assert!(
            !debug.contains("abc") && !debug.contains('\u{1b}'),
            "{debug}"
        );
        assert_eq!(format!("{:?}", Text::from("ok")), "\"ok\"");
    }

    #[test]
    fn a_frame_slice_shares_the_frame_and_other_text_is_copied() {
        let frame = Bytes::from_static(b"{\"e\":\"NSE\"}");
        let inside = std::str::from_utf8(&frame[6..9]).unwrap();
        let shared = Text::from_frame(&frame, inside);
        assert_eq!(shared, "NSE");
        assert_eq!(shared.as_ptr(), inside.as_ptr());
        let elsewhere = String::from("NSE");
        let copied = Text::from_frame(&frame, &elsewhere);
        assert_eq!(copied, "NSE");
        assert_ne!(copied.as_ptr(), elsewhere.as_ptr());
        assert_eq!(Text::from_frame(&frame, ""), "");
        assert_eq!(Text::copy_of("x\u{e9}"), "x\u{e9}");
    }
}
