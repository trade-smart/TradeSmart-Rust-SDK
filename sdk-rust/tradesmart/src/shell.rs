//! A path written as one command-line argument for the user's shell, as the commands the login command prints quote
//! it (contract §6.6 and §6.8): single quotes for sh, bash and zsh; on Windows double quotes, or PowerShell's single
//! quotes when the path holds a character cmd.exe or PowerShell would expand.
#![cfg_attr(
    not(any(test, feature = "cli")),
    allow(
        dead_code,
        reason = "only the login command (feature `cli`) prints commands with a quoted path"
    )
)]

use crate::env::Platform;

/// What follows a printed command whose quoting works only in PowerShell (contract §6.8).
pub(crate) const POWERSHELL_ONLY: &str = " (PowerShell)";

/// The quote characters PowerShell treats as single quotes (the typographic ones included).
const PS_SINGLE_QUOTES: [char; 5] = ['\'', '\u{2018}', '\u{2019}', '\u{201A}', '\u{201B}'];

/// The quote characters PowerShell treats as double quotes.
const PS_DOUBLE_QUOTES: [char; 4] = ['"', '\u{201C}', '\u{201D}', '\u{201E}'];

/// `text` single-quoted for sh, bash and zsh (nothing expands; `'` becomes `'\''`).
pub(crate) fn posix_quote(text: &str) -> String {
    format!("'{}'", text.replace('\'', r"'\''"))
}

/// `text` single-quoted for PowerShell (nothing expands; quotes are doubled).
pub(crate) fn powershell_quote(text: &str) -> String {
    let mut out = String::with_capacity(text.len() + 2);
    out.push('\'');
    for c in text.chars() {
        out.push(c);
        if PS_SINGLE_QUOTES.contains(&c) {
            out.push(c);
        }
    }
    out.push('\'');
    out
}

/// Whether `text` survives double quotes in cmd.exe (`%` always expands there).
pub(crate) fn cmd_safe(text: &str) -> bool {
    !text.contains(['%', '"'])
}

/// `path` quoted for a command line of `platform`, and whether the quoting works in PowerShell only. On Windows double
/// quotes work in PowerShell and cmd unless the path holds a character one of them expands (`$`, a backtick, `%`) or
/// a quote.
pub(crate) fn command_arg(path: &str, platform: Platform) -> (String, bool) {
    if !platform.windows_rules() {
        return (posix_quote(path), false);
    }
    if cmd_safe(path) && !path.contains(['$', '`']) && !path.contains(PS_DOUBLE_QUOTES) {
        return (format!("\"{path}\""), false);
    }
    (powershell_quote(path), true)
}

/// `path` as the last argument of a printed command: [`command_arg`], followed by ` (PowerShell)` when that quoting
/// works only in PowerShell.
pub(crate) fn path_arg(path: &str, platform: Platform) -> String {
    let (arg, powershell_only) = command_arg(path, platform);
    if powershell_only {
        arg + POWERSHELL_ONLY
    } else {
        arg
    }
}
