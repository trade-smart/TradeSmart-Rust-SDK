//! [`Secret`]: a text value that never shows itself (tokens, keys).

use std::fmt;
use std::hint::black_box;

use zeroize::Zeroize;

/// A secret text value, such as an access token or a secret key. `Debug` and `Display` show `***`; only
/// [`Secret::expose`] gives the text. Two secrets compare in constant time (it depends on the lengths only), and the
/// text is wiped from memory when the value is dropped (copies the caller made before handing it over are the
/// caller's own).
#[derive(Clone)]
pub struct Secret(String);

impl Secret {
    /// Wraps `value`.
    pub fn new(value: impl Into<String>) -> Self {
        Self(value.into())
    }

    /// The secret text. Never log it.
    pub fn expose(&self) -> &str {
        &self.0
    }

    /// Overwrites the text with zeros and empties it.
    fn wipe(&mut self) {
        self.0.zeroize();
    }
}

impl PartialEq for Secret {
    /// Compares the two texts in constant time: the time depends on the lengths only, never on where they differ.
    fn eq(&self, other: &Self) -> bool {
        let (a, b) = (self.0.as_bytes(), other.0.as_bytes());
        // A different length makes the texts unequal; the content is still compared, with no early return.
        let (len_a, len_b) = (black_box(a.len()), black_box(b.len()));
        let mut acc = u8::from(len_a != len_b);
        // Every byte pair is folded in whatever the first difference; `black_box` keeps the compiler from turning
        // the fold into an early exit.
        for (x, y) in a.iter().zip(b) {
            acc = black_box(acc | (x ^ y));
        }
        black_box(acc) == 0
    }
}

impl Eq for Secret {}

impl Drop for Secret {
    fn drop(&mut self) {
        self.wipe();
    }
}

impl fmt::Debug for Secret {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("***")
    }
}

impl fmt::Display for Secret {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("***")
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const VALUE: &str = "synthetic-secret-0001";

    #[test]
    fn debug_and_display_show_three_stars() {
        let s = Secret::new(VALUE);
        assert_eq!(format!("{s:?} {s}"), "*** ***");
        let all = format!("{s:#?} {s:>30} {s:<30} {:?}", Some(&s));
        assert!(!all.contains(VALUE), "{all}");
    }

    #[test]
    fn a_struct_holding_a_secret_never_shows_it() {
        #[derive(Debug)]
        #[allow(dead_code)]
        struct Holder {
            key: Secret,
        }
        let out = format!(
            "{:?} {:#?}",
            Holder {
                key: Secret::new(VALUE)
            },
            Holder {
                key: Secret::new(VALUE)
            }
        );
        assert!(!out.contains(VALUE), "{out}");
        assert!(out.contains("***"), "{out}");
    }

    #[test]
    fn expose_returns_the_text() {
        assert_eq!(Secret::new(VALUE).expose(), VALUE);
        assert_eq!(Secret::new(String::from(VALUE)).clone().expose(), VALUE);
    }

    #[test]
    fn equality_compares_the_whole_text() {
        assert_eq!(Secret::new(VALUE), Secret::new(VALUE));
        assert_eq!(Secret::new(""), Secret::new(""));
        assert_ne!(Secret::new(VALUE), Secret::new("synthetic-secret-0002"));
        assert_ne!(Secret::new(VALUE), Secret::new("xynthetic-secret-0001"));
        assert_ne!(Secret::new(VALUE), Secret::new("synthetic-secret-000"));
        assert_ne!(Secret::new(VALUE), Secret::new(""));
    }

    #[test]
    fn equal_lengths_with_different_content_and_different_lengths_are_unequal() {
        // Same length, one byte different: at the start, in the middle, at the end.
        for other in [
            "Xynthetic-secret-0001",
            "synthetic-Xecret-0001",
            "synthetic-secret-000X",
        ] {
            assert_eq!(other.len(), VALUE.len());
            assert_ne!(Secret::new(VALUE), Secret::new(other), "{other}");
        }
        // Different lengths, also when one text is the other's prefix (the shared bytes are all equal).
        for other in ["synthetic-secret-00010", "synthetic-secret-000", "s", ""] {
            assert_ne!(Secret::new(VALUE), Secret::new(other), "{other}");
            assert_ne!(Secret::new(other), Secret::new(VALUE), "{other}");
        }
        assert_ne!(Secret::new(""), Secret::new("\0"));
    }

    #[test]
    fn wipe_zeroes_and_empties_the_text() {
        let mut s = Secret::new(VALUE);
        s.wipe();
        assert_eq!(s.expose(), "");
        // Dropping a wiped value (and any other) is fine.
        drop(s);
    }
}
