//! The command line of the login command: the command, then options as `--opt VALUE` or `--opt=VALUE` (the last one
//! given wins), and the `--help` text.

use std::ffi::OsString;
use std::net::Ipv4Addr;

use crate::core::fields::py_strip;

use super::PROG;

/// The commands; any other first argument means `login`.
const COMMANDS: [&str; 3] = ["login", "token-path", "logout"];

/// The default port of the redirect URL `http://127.0.0.1:8080/callback`.
pub(super) const DEFAULT_PORT: u16 = 8080;

/// The command to run.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum Command {
    Login,
    TokenPath,
    Logout,
    Help,
}

/// A parsed command line. No `Debug`: it may hold the app key.
pub(super) struct Args {
    pub(super) command: Command,
    pub(super) token_file: Option<String>,
    pub(super) client_id: Option<String>,
    pub(super) app_key: Option<String>,
    pub(super) port: u16,
    pub(super) listen_host: Ipv4Addr,
    pub(super) no_browser: bool,
    pub(super) no_save_keys: bool,
    pub(super) forget_keys: bool,
    /// `--sandbox`: the command works in the sandbox environment (contract §6.8).
    pub(super) sandbox: bool,
}

impl Args {
    fn new(command: Command) -> Self {
        Self {
            command,
            token_file: None,
            client_id: None,
            app_key: None,
            port: DEFAULT_PORT,
            listen_host: Ipv4Addr::LOCALHOST,
            no_browser: false,
            no_save_keys: false,
            forget_keys: false,
            sandbox: false,
        }
    }
}

/// The options that take a value, per command.
fn valued(command: Command) -> &'static [&'static str] {
    match command {
        Command::Login => &[
            "--token-file",
            "--client-id",
            "--app-key",
            "--port",
            "--listen-host",
        ],
        Command::TokenPath => &["--token-file"],
        Command::Logout => &["--token-file", "--client-id"],
        Command::Help => &[],
    }
}

/// The options without a value, per command.
fn flags(command: Command) -> &'static [&'static str] {
    match command {
        Command::Login => &["--no-browser", "--no-save-keys", "--sandbox"],
        Command::Logout => &["--forget-keys", "--sandbox"],
        Command::TokenPath => &["--sandbox"],
        Command::Help => &[],
    }
}

/// Parses a command line without running anything; `Err` is the problem's text (exit 2).
pub(super) fn parse(argv: Vec<OsString>) -> Result<Args, String> {
    let argv: Vec<String> = argv
        .into_iter()
        .map(OsString::into_string)
        .collect::<Result<_, _>>()
        .map_err(|_| "an argument is not valid Unicode text".to_owned())?;
    if argv.iter().any(|a| a == "-h" || a == "--help") {
        return Ok(Args::new(Command::Help));
    }
    let (command, rest) = match argv.split_first() {
        Some((first, rest)) if COMMANDS.contains(&first.as_str()) => (
            match first.as_str() {
                "token-path" => Command::TokenPath,
                "logout" => Command::Logout,
                _ => Command::Login,
            },
            rest,
        ),
        _ => (Command::Login, argv.as_slice()),
    };
    let mut args = Args::new(command);
    let (mut port_text, mut host_text) = (None, None);
    let mut items = rest.iter();
    while let Some(arg) = items.next() {
        if !arg.starts_with("--") || arg == "--" {
            return Err(format!("unexpected argument: {arg}"));
        }
        let (name, inline) = match arg.split_once('=') {
            Some((name, value)) => (name, Some(value)),
            None => (arg.as_str(), None),
        };
        if flags(command).contains(&name) {
            if inline.is_some() {
                return Err(format!("{name} takes no value"));
            }
            match name {
                "--no-browser" => args.no_browser = true,
                "--no-save-keys" => args.no_save_keys = true,
                "--sandbox" => args.sandbox = true,
                _ => args.forget_keys = true,
            }
            continue;
        }
        if !valued(command).contains(&name) {
            return Err(format!(
                "unrecognised option for {}: {name}",
                command_name(command)
            ));
        }
        let value = match inline {
            Some(value) => value.to_owned(),
            None => match items.next() {
                Some(next) if !next.starts_with("--") => next.clone(),
                _ => return Err(format!("{name} needs a value")),
            },
        };
        match name {
            "--token-file" => args.token_file = Some(value),
            "--client-id" => args.client_id = Some(value),
            "--app-key" => args.app_key = Some(value),
            "--port" => port_text = Some(value),
            _ => host_text = Some(value),
        }
    }
    if command == Command::Logout {
        if let Some(client_id) = &args.client_id {
            if !args.forget_keys {
                return Err(
                    "--client-id is used only with --forget-keys (logout always removes the token file)".to_owned(),
                );
            }
            if py_strip(client_id).is_empty() {
                return Err(
                    "--client-id must not be blank; leave it out to forget the keys of every client id".to_owned(),
                );
            }
        }
    }
    if let Some(text) = port_text {
        args.port = parse_port(&text)?;
    }
    if let Some(text) = host_text {
        args.listen_host = parse_ipv4(&text)?;
    }
    Ok(args)
}

fn command_name(command: Command) -> &'static str {
    match command {
        Command::Login | Command::Help => "login",
        Command::TokenPath => "token-path",
        Command::Logout => "logout",
    }
}

/// A port: digits with an optional `+`, surrounding whitespace ignored, 1 to 65535.
fn parse_port(text: &str) -> Result<u16, String> {
    let value = py_strip(text);
    let digits = value.strip_prefix('+').unwrap_or(value);
    if digits.is_empty() || !digits.bytes().all(|b| b.is_ascii_digit()) {
        return Err(format!("--port: not a port number: '{text}'"));
    }
    let number = digits.trim_start_matches('0');
    let number = if number.is_empty() { "0" } else { number };
    match number.parse::<u16>() {
        Ok(port) if port > 0 => Ok(port),
        _ => Err(format!("--port: port must be 1-65535, not {number}")),
    }
}

/// A dotted IPv4 address without leading zeros, surrounding whitespace ignored; never a name (a name is refused, not
/// looked up).
fn parse_ipv4(text: &str) -> Result<Ipv4Addr, String> {
    let value = py_strip(text);
    let dotted = value.bytes().all(|b| b.is_ascii_digit() || b == b'.');
    if let Ok(address) = value.parse::<Ipv4Addr>() {
        // The standard parser already refuses leading zeros; the text must also be the address's own spelling.
        if dotted && address.to_string() == value {
            return Ok(address);
        }
    }
    let kind = if value.contains(':') {
        "an IPv6 address"
    } else {
        "not an IPv4 address"
    };
    Err(format!(
        "--listen-host: '{text}' is {kind}; --listen-host accepts IPv4 addresses only"
    ))
}

/// The text of `--help`.
pub(super) fn help_text() -> String {
    let port = DEFAULT_PORT;
    [
        format!("Usage: {PROG} [login|token-path|logout] [options]"),
        String::new(),
        "Log in to TradeSmart and save the day's access token for TradeSmart::from_env().".to_owned(),
        "Without a command, runs `login`.".to_owned(),
        String::new(),
        "Commands:".to_owned(),
        "  login        log in in the browser and save the access token (default)".to_owned(),
        "  token-path   print the token file path".to_owned(),
        "  logout       delete the saved token file (and, with --forget-keys, the saved keys)".to_owned(),
        String::new(),
        "All commands:".to_owned(),
        "  --token-file PATH   token file to use instead of TRADESMART_TOKEN_FILE (with --sandbox".to_owned(),
        "                      TRADESMART_SANDBOX_TOKEN_FILE) or the per-user default".to_owned(),
        "  --sandbox           work in the TradeSmart sandbox (UAT): its login page, sandbox-token.json and".to_owned(),
        "                      sandbox-credentials.json, and only the TRADESMART_SANDBOX_* variables".to_owned(),
        "                      (TRADESMART_SANDBOX_TOKEN_FILE, TRADESMART_SANDBOX_CLIENT_ID,".to_owned(),
        "                      TRADESMART_SANDBOX_APP_KEY, TRADESMART_SANDBOX_SECRET_KEY);".to_owned(),
        "                      TRADESMART_ENVIRONMENT=sandbox does the same; the sandbox never touches the".to_owned(),
        "                      production files".to_owned(),
        String::new(),
        "login:".to_owned(),
        "  --client-id ID      your TradeSmart client id (else TRADESMART_CLIENT_ID; with --sandbox".to_owned(),
        "                      TRADESMART_SANDBOX_CLIENT_ID)".to_owned(),
        "  --app-key KEY       your app's App Key; prefer TRADESMART_APP_KEY (with --sandbox".to_owned(),
        "                      TRADESMART_SANDBOX_APP_KEY) or the prompt".to_owned(),
        "                      (command-line arguments are visible to other local users)".to_owned(),
        "  --port PORT         local port of the redirect URL http://127.0.0.1:PORT/callback; must".to_owned(),
        format!("                      match the Redirect URL registered with TradeSmart (default {port})"),
        "  --listen-host IP    IPv4 address the local redirect server binds (default 127.0.0.1). In a".to_owned(),
        "                      container use 0.0.0.0 with the port published to the host's loopback only".to_owned(),
        format!("                      (-p 127.0.0.1:{port}:{port}); the redirect URL stays"),
        "                      http://127.0.0.1:PORT/callback".to_owned(),
        "  --no-browser        do not open a browser or listen; print the URL and ask for the code".to_owned(),
        "  --no-save-keys      do not save the App Key and Secret key typed at the prompt (or given with".to_owned(),
        "                      --app-key); keys from environment variables are never saved".to_owned(),
        String::new(),
        "logout:".to_owned(),
        "  --forget-keys       also remove the saved App Key and Secret key: of --client-id only, or of".to_owned(),
        "                      every client id when --client-id is not given".to_owned(),
        "  --client-id ID      with --forget-keys: forget only the keys of this client id".to_owned(),
        String::new(),
        "The secret key is read from TRADESMART_SECRET_KEY (with --sandbox TRADESMART_SANDBOX_SECRET_KEY),".to_owned(),
        "the saved keys or a prompt without echo.".to_owned(),
        "Exit codes: 0 success, 1 login failed or cancelled, 2 usage or configuration error.".to_owned(),
    ]
    .join("\n")
}
