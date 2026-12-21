//! The browser opener of the login command: the system's own program with the address as one argument of an argument
//! list, never a shell string. The command prints the address as well, since a server usually has no browser.

use std::process::{Command, Stdio};

use crate::core::fields::py_strip;
use crate::env::ProcessEnvironment;

/// Opens `url` with the system's opener; `false` when none could be started. The opener hands the address to the
/// browser and ends by itself: it is neither waited for nor stopped.
pub(crate) fn open(env: &dyn ProcessEnvironment, url: &str) -> bool {
    let Some((program, args)) = browser_command(std::env::consts::OS, env, url) else {
        return false;
    };
    Command::new(program)
        .args(&args)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .is_ok()
}

/// The program and arguments that open `url` on the system `os` (as `std::env::consts::OS` names it); `None` where
/// there is no way to open one (a Unix system without a display). On Windows the program is the system's own
/// `%SystemRoot%\System32\rundll32.exe` (never a `rundll32` found first in the current folder or on the search path);
/// plain `rundll32` only when `SystemRoot` is not set.
pub(crate) fn browser_command(
    os: &str,
    env: &dyn ProcessEnvironment,
    url: &str,
) -> Option<(String, Vec<String>)> {
    match os {
        "windows" => Some((
            windows_rundll32(env),
            vec!["url.dll,FileProtocolHandler".to_owned(), url.to_owned()],
        )),
        "macos" => Some(("open".to_owned(), vec![url.to_owned()])),
        _ => has_display(env).then(|| ("xdg-open".to_owned(), vec![url.to_owned()])),
    }
}

/// `%SystemRoot%\System32\rundll32.exe`, from the environment's `SystemRoot` (surrounding whitespace and trailing
/// backslashes removed); `rundll32` when it is unset or blank.
fn windows_rundll32(env: &dyn ProcessEnvironment) -> String {
    let root = env
        .var("SystemRoot")
        .map(|root| py_strip(&root).trim_end_matches(['\\', '/']).to_owned())
        .filter(|root| !root.is_empty());
    match root {
        Some(root) => format!(r"{root}\System32\rundll32.exe"),
        None => "rundll32".to_owned(),
    }
}

/// Whether an X11 or Wayland display is set.
fn has_display(env: &dyn ProcessEnvironment) -> bool {
    ["DISPLAY", "WAYLAND_DISPLAY"]
        .iter()
        .any(|name| env.var_os(name).is_some_and(|value| !value.is_empty()))
}
