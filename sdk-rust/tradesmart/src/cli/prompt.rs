//! The prompts of the login command: one line of standard input each, checked against the interrupt before and after
//! the read. A key is asked for without echo when standard input is a terminal (the echo is restored on every path,
//! an interrupt included); otherwise the line is read after one warning that it may show. Also the code of a pasted
//! redirect URL.

use std::io::{self, IsTerminal};
use std::sync::{Arc, Mutex};

use zeroize::Zeroizing;

use crate::core::fields::py_strip;

use super::{Cli, Stop, lock};

/// The warning before the first key prompt whose input will echo.
const ECHO_WARNING: &str = "Warning: the input is not a terminal whose echo can be turned off; what you type may be shown.";

/// The restore of a terminal's echo; runs once, whoever calls it first (the prompt or an interrupt).
pub(crate) struct Restore(Mutex<Option<Box<dyn FnOnce() + Send>>>);

impl Restore {
    /// Restores the echo, the first time only.
    pub(crate) fn run(&self) {
        let restore = lock(&self.0).take();
        if let Some(restore) = restore {
            restore();
        }
    }
}

/// A terminal whose echo is off; the echo comes back when it is dropped (or at an interrupt, whichever is first).
pub(crate) struct NoEcho(Arc<Restore>);

impl NoEcho {
    /// The echo is off; `restore` turns it back on.
    pub(crate) fn new(restore: impl FnOnce() + Send + 'static) -> Self {
        Self(Arc::new(Restore(Mutex::new(Some(Box::new(restore))))))
    }
}

impl Drop for NoEcho {
    fn drop(&mut self) {
        self.0.run();
    }
}

/// The echo of this process's terminal turned off for a key prompt (canonical line input and the interrupt key stay
/// on); `None` when standard input is not a terminal.
pub(crate) fn terminal_no_echo() -> Option<NoEcho> {
    if !io::stdin().is_terminal() {
        return None;
    }
    #[cfg(unix)]
    {
        crate::os::unix::echo_off().map(NoEcho::new)
    }
    #[cfg(windows)]
    {
        crate::os::windows::echo_off().map(NoEcho::new)
    }
    #[cfg(not(any(unix, windows)))]
    {
        None
    }
}

impl Cli<'_, '_> {
    /// Writes `text` (no line end) and reads the answer without its line end; `None` at the end of the input (or a
    /// read that fails before any text), `Stop::Cancelled` when the interrupt fires before or during the read.
    pub(super) fn prompt(&mut self, text: &str) -> Result<Option<Zeroizing<String>>, Stop> {
        if self.io.interrupt.is_triggered() {
            return Err(Stop::Cancelled);
        }
        let _ = self.io.stdout.write_all(text.as_bytes());
        let _ = self.io.stdout.flush();
        let mut line = Zeroizing::new(String::new());
        let read = self.io.stdin.read_line(&mut line);
        if self.io.interrupt.is_triggered() {
            return Err(Stop::Cancelled);
        }
        match read {
            Ok(0) => return Ok(None),
            Err(_) if line.is_empty() => return Ok(None),
            Ok(_) | Err(_) => {}
        }
        let end = line.trim_end_matches(['\r', '\n']).len();
        line.truncate(end);
        Ok(Some(line))
    }

    /// Asks for a key: without echo on a terminal, else on a plain line after one warning.
    pub(super) fn read_secret(&mut self, text: &str) -> Result<Option<Zeroizing<String>>, Stop> {
        let Some(terminal) = (self.io.no_echo)() else {
            if !self.echo_warned {
                self.echo_warned = true;
                self.err(ECHO_WARNING);
            }
            return self.prompt(text);
        };
        self.io
            .interrupt
            .guard_terminal(Some(Arc::clone(&terminal.0)));
        let answer = self.prompt(text);
        // The Enter typed was not echoed.
        self.say("");
        self.io.interrupt.guard_terminal(None);
        drop(terminal);
        answer
    }

    /// Asks for the code or the whole redirect URL; `None` at the end of the input or when it holds no code.
    pub(super) fn paste_code(&mut self) -> Result<Option<Zeroizing<String>>, Stop> {
        self.say("Paste the `code` from the address bar after logging in (or the whole URL) and press Enter.");
        let Some(text) = self.prompt("code or URL: ")? else {
            return Ok(None);
        };
        Ok(extract_code(&text).map(Zeroizing::new))
    }
}

/// The code of a pasted redirect URL (or of its query), or the pasted text itself when it is a bare code; `None` when
/// there is none.
pub(crate) fn extract_code(text: &str) -> Option<String> {
    let text = py_strip(text);
    if text.is_empty() {
        return None;
    }
    let looks_like_url = text.contains("://")
        || text.starts_with('?')
        || text.starts_with('/')
        || text.contains("code=");
    if !looks_like_url {
        return Some(text.to_owned());
    }
    let without_fragment = text.split('#').next().unwrap_or_default();
    let query = without_fragment
        .split_once('?')
        .map_or("", |(_, query)| query);
    let query = if query.is_empty() {
        text.trim_start_matches('?')
    } else {
        query
    };
    query_value(query, "code")
}

/// The first non-empty value of `key` in a query string (`+` and `%XX` decoded, invalid UTF-8 replaced), stripped of
/// surrounding whitespace; `None` when there is none or it is blank.
pub(crate) fn query_value(query: &str, key: &str) -> Option<String> {
    query
        .split('&')
        .filter_map(|pair| {
            let (name, value) = pair.split_once('=').unwrap_or((pair, ""));
            (form_decode(name) == key).then(|| form_decode(value))
        })
        .find(|value| !value.is_empty())
        .map(|value| py_strip(&value).to_owned())
        .filter(|value| !value.is_empty())
}

/// `text` with `+` as a space and every `%XX` decoded (a `%` without two hex digits is kept), read as UTF-8 with
/// invalid bytes replaced.
fn form_decode(text: &str) -> String {
    let bytes = text.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while let Some(&b) = bytes.get(i) {
        let hex = |at: usize| bytes.get(at).and_then(|c| char::from(*c).to_digit(16));
        match b {
            b'+' => out.push(b' '),
            b'%' => {
                if let (Some(high), Some(low)) = (hex(i + 1), hex(i + 2)) {
                    // Two hex digits: at most 0xff.
                    out.push(u8::try_from(high * 16 + low).unwrap_or(b'?'));
                    i += 3;
                    continue;
                }
                out.push(b);
            }
            _ => out.push(b),
        }
        i += 1;
    }
    String::from_utf8_lossy(&out).into_owned()
}
