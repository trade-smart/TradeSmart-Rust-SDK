//! The login of the command (contract §6.6 and §6.7): the client id and keys, the code from the redirect or a paste,
//! one exchange (never retried: the code is single-use), the account check, then the token and the typed keys saved.

use std::io::Write;
use std::net::Ipv4Addr;
use std::path::Path;
use std::pin::pin;

use futures_util::future::{Either, select};
use zeroize::Zeroizing;

use crate::auth::AccessToken;
use crate::client::{AsyncTradeSmart, ClientOptions};
use crate::core::fields::py_strip;
use crate::core::redact::clean_server_text;
use crate::env::Platform;
use crate::secret::Secret;
use crate::signup::signup_url;
use crate::time_input::IST;
use crate::token::StoredLogin;
use crate::token::TOKEN_FILE_VAR;
use crate::token::keys::{
    SavedKeys, key_file_path, other_environment_link, read_saved_keys, save_keys,
};
use crate::token::store::{folder_warning, write_token_file};

use super::args::Args;
use super::callback::{CALLBACK_PATH, CallbackServer};
use super::{Cli, EXIT_FAILED, EXIT_OK, Interrupt, PROG, Stop, reason, usage};

/// The variables the login reads.
const CLIENT_ID_VAR: &str = "TRADESMART_CLIENT_ID";
const APP_KEY_VAR: &str = "TRADESMART_APP_KEY";
const SECRET_KEY_VAR: &str = "TRADESMART_SECRET_KEY";

/// The most characters of a server value (a name, an account id) shown.
const VALUE_LIMIT: usize = 500;

/// Where a key of the login came from.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Source {
    /// An environment variable: already stored there, never saved.
    Environment,
    /// A prompt answer or `--app-key`: saved after a successful login.
    Typed,
    /// The saved-keys file.
    Saved,
}

/// The App Key and Secret key of one login and where each came from. `Debug` (of [`Secret`]) never shows a key.
struct LoginKeys {
    app_key: Secret,
    secret_key: Secret,
    app_source: Source,
    secret_source: Source,
}

impl LoginKeys {
    fn any_saved(&self) -> bool {
        self.app_source == Source::Saved || self.secret_source == Source::Saved
    }

    /// The keys that came from the saved file, in words.
    fn saved_what(&self) -> String {
        join_names(
            self.app_source == Source::Saved,
            self.secret_source == Source::Saved,
        )
    }
}

/// "App Key", "Secret key" or both joined by "and".
fn join_names(app: bool, secret: bool) -> String {
    let mut names = Vec::new();
    if app {
        names.push("App Key");
    }
    if secret {
        names.push("Secret key");
    }
    names.join(" and ")
}

/// Compares client ids ignoring letter case, as the other SDKs' account checks do.
fn fold(text: &str) -> String {
    text.to_uppercase().to_lowercase()
}

/// The first of `values` that is set and not empty.
fn first_set<'v>(values: &[Option<&'v str>]) -> Option<&'v str> {
    values.iter().flatten().copied().find(|v| !v.is_empty())
}

/// The redirect server's listener on `host:port`. On Windows the socket takes exclusive use of its address
/// (`SO_EXCLUSIVEADDRUSE`) before it binds, so no other program can bind the same port beside it, even with
/// `SO_REUSEADDR`, and receive the redirect; elsewhere a port in use already refuses a second listener.
pub(super) async fn bind_callback(
    host: Ipv4Addr,
    port: u16,
) -> std::io::Result<tokio::net::TcpListener> {
    #[cfg(windows)]
    {
        use std::os::windows::io::AsRawSocket;
        let socket = tokio::net::TcpSocket::new_v4()?;
        crate::os::windows::exclusive_address_use(socket.as_raw_socket())?;
        socket.bind(std::net::SocketAddr::from((host, port)))?;
        socket.listen(1024)
    }
    #[cfg(not(windows))]
    {
        tokio::net::TcpListener::bind((host, port)).await
    }
}

/// Whether a failed bind means the port cannot be had: `AddrInUse`, and on Windows also `WSAEACCES` (10013), which a
/// bind gets when the socket holding the port has exclusive use of it, and for a port Windows reserves.
pub(super) fn port_is_busy(e: &std::io::Error) -> bool {
    e.kind() == std::io::ErrorKind::AddrInUse || (cfg!(windows) && e.raw_os_error() == Some(10013))
}

/// What `login` says when the redirect port cannot be bound because it is taken ([`port_is_busy`]). On Windows
/// (`windows`) an exclusive bind is also refused while closed connections on the port wait out TIME_WAIT (a few
/// minutes), and error 10013 also means a port in a range Windows reserves (Hyper-V, WSL, Docker): the message names
/// all three, and how to list the reserved ranges.
pub(super) fn busy_port_message(host: Ipv4Addr, port: u16, windows: bool) -> String {
    if windows {
        format!(
            "Cannot use port {port}: on {host}:{port} it is in use, recently used or reserved by Windows, so the \
             redirect after the login could reach another program. The browser is not opened. Stop the program \
             using it, or wait a few minutes if it was just closed, and run `{PROG} login` again (`netsh interface \
             ipv4 show excludedportrange protocol=tcp` lists the ports Windows reserves); or open the URL below, log \
             in and paste the code from the address bar."
        )
    } else {
        format!(
            "Cannot use port {port}: another program is listening on {host}:{port}, so the redirect after the login \
             would reach it. The browser is not opened. Stop that program and run `{PROG} login` again, or open the \
             URL below, log in and paste the code from the address bar."
        )
    }
}

/// The outcome of the exchange.
enum Exchange {
    Token(Box<AccessToken>),
    /// Said already; exit 1.
    Failed,
}

impl Cli<'_, '_> {
    pub(super) fn login(&mut self, args: &Args) -> Result<i32, Stop> {
        let path = self.token_file(args.token_file.as_deref())?;
        let keys_path = key_file_path(&path);
        // Before any request and before deciding where the keys come from: nothing is read or written through it.
        if let Some(problem) = other_environment_link(&keys_path) {
            return Err(usage(format!("Cannot use the saved keys: {problem}")));
        }
        let forget = self.forget_command(&path);
        // A newcomer may have no account yet; a returning user (a saved login or keys) is not told again.
        let first_login = !path.exists() && !keys_path.exists();
        let client_id = self.client_id_setting(args.client_id.as_deref(), first_login)?;
        let keys = self.resolve_keys(&client_id, &keys_path, args.app_key.as_deref(), &forget)?;
        if keys.any_saved() {
            let what = keys.saved_what();
            self.say(&format!(
                "Using the {what} saved for {client_id} in {}.",
                keys_path.display()
            ));
        }
        let token = match self.sign_in(&client_id, &keys, args, &keys_path, &forget)? {
            Exchange::Token(token) => token,
            Exchange::Failed => return Ok(EXIT_FAILED),
        };

        // TradeSmart defines no OAuth `state`: any local process or page can deliver a code to the callback, so only
        // a token issued to the account the user asked for is kept.
        for account in [token.user_id(), token.account_id()].into_iter().flatten() {
            if !account.is_empty() && fold(account) != fold(&client_id) {
                let shown = clean_server_text(account, Some(VALUE_LIMIT));
                self.err(&format!(
                    "This login belongs to account {shown}, not {client_id} - nothing was saved."
                ));
                return Ok(EXIT_FAILED);
            }
        }
        // The server's spelling.
        let client_id = first_set(&[token.user_id(), token.account_id()])
            .unwrap_or(&client_id)
            .to_owned();
        let login = StoredLogin {
            client_id: client_id.clone(),
            access_token: token.value().clone(),
            issued_at: token.issued_at().with_timezone(&IST),
            expires_at: token.expires_at(),
        };
        // The keys are saved beside the token, in the same folder: one warning covers both.
        if let Some(warning) = folder_warning(&path) {
            self.err(&warning);
        }
        if let Err(e) = write_token_file(&path, &login, self.io.env.platform()) {
            let text = e.to_string();
            let prefix = format!("cannot save the login at {}: ", path.display());
            let why = text.strip_prefix(&prefix).unwrap_or(&text);
            self.err(&format!(
                "Logged in, but the token could not be saved to {} ({why}). Choose another file with --token-file \
                 PATH and run `{PROG} login` again (the login code is single-use).",
                path.display()
            ));
            return Ok(EXIT_FAILED);
        }
        // Server text reaches the terminal without ESC or another control character.
        let name = clean_server_text(
            first_set(&[token.uname()]).unwrap_or(&client_id),
            Some(VALUE_LIMIT),
        );
        let account_id = clean_server_text(
            first_set(&[token.user_id()]).unwrap_or(&client_id),
            Some(VALUE_LIMIT),
        );
        self.say(&format!("Logged in as {name} ({account_id})."));
        self.say(&format!(
            "The token is valid until {} IST (TradeSmart tokens expire daily at 06:00 IST).",
            token
                .expires_at()
                .with_timezone(&IST)
                .format("%Y-%m-%d %H:%M")
        ));
        let mut logout = format!("{PROG} logout");
        let mut note = "";
        let shown = path.display().to_string();
        if self.is_default_token_file(&path) {
            self.say(&format!(
                "Saved to {shown}; TradeSmart::from_env() uses it."
            ));
        } else {
            self.say(&format!(
                "Saved to {shown}. For TradeSmart::from_env() to use this file, set {TOKEN_FILE_VAR} in the \
                 environment of your scripts:"
            ));
            for line in env_hints(&shown, self.platform()) {
                self.say(&format!("  {line}"));
            }
            let (arg, powershell_only) = command_arg(&shown, self.platform());
            logout.push_str(" --token-file ");
            logout.push_str(&arg);
            if powershell_only {
                note = " (PowerShell)";
            }
        }
        self.say(&format!("Remove the saved login with `{logout}`{note}."));
        if !args.no_save_keys {
            self.remember_keys(&keys, &client_id, &keys_path, &forget);
        }
        Ok(EXIT_OK)
    }

    /// Gets the code and exchanges it once. A failure is said here (`Exchange::Failed`); a cancellation or a
    /// configuration problem is the `Stop`.
    fn sign_in(
        &mut self,
        client_id: &str,
        keys: &LoginKeys,
        args: &Args,
        keys_path: &Path,
        forget: &str,
    ) -> Result<Exchange, Stop> {
        let options = ClientOptions::default()
            .config(self.io.base_config.clone())
            .app_key(keys.app_key.expose())
            .secret_key(keys.secret_key.clone());
        let client = self
            .rt
            .block_on(async { AsyncTradeSmart::new(client_id, options) })
            .map_err(|e| usage(e.to_string()))?;
        let outcome = self.exchange(&client, client_id, keys, args, keys_path, forget);
        self.rt.block_on(client.close());
        outcome
    }

    fn exchange(
        &mut self,
        client: &AsyncTradeSmart,
        client_id: &str,
        keys: &LoginKeys,
        args: &Args,
        keys_path: &Path,
        forget: &str,
    ) -> Result<Exchange, Stop> {
        // A configuration error: its text never holds a key.
        let url = client.login_url().map_err(|e| usage(e.to_string()))?;
        let Some(code) = self.receive_code(&url, args)? else {
            self.err(&format!(
                "No authorisation code received; run `{PROG} login` again."
            ));
            self.saved_keys_hint(keys, client_id, keys_path, forget);
            return Ok(Exchange::Failed);
        };
        let interrupt = self.io.interrupt.clone();
        let outcome = self.rt.block_on(async {
            let session = pin!(client.generate_session(&code));
            let cancelled = pin!(interrupt.triggered());
            match select(session, cancelled).await {
                Either::Left((result, _)) => Some(result),
                Either::Right(_) => None,
            }
        });
        match outcome {
            None => Err(Stop::Cancelled),
            Some(Ok(token)) => {
                #[cfg(test)]
                super::run_exchanged_hook();
                // A Ctrl+C that came before the response is honoured; so is a forced exit the program around the
                // command has claimed (`begin_commit` loses): nothing is saved, the token is dropped.
                if self.io.interrupt.is_triggered() || !self.io.interrupt.begin_commit() {
                    return Err(Stop::Cancelled);
                }
                // The code is used up: from here the token and keys are saved whatever happens to the interrupt, and
                // the program around the command cannot end it (its claim of the exit now fails; nothing after this
                // point checks the interrupt).
                #[cfg(test)]
                super::run_commit_hook();
                Ok(Exchange::Token(Box::new(token)))
            }
            // Nothing was sent (a key that cannot be used, say).
            Some(Err(e)) if e.is_configuration() => Err(usage(e.to_string())),
            Some(Err(e)) => {
                // SDK messages never hold a secret; the server's text in them is shown cleaned.
                self.err(&format!(
                    "Login failed: {}",
                    clean_server_text(&e.to_string(), None)
                ));
                self.saved_keys_hint(keys, client_id, keys_path, forget);
                Ok(Exchange::Failed)
            }
        }
    }

    /// Gets the authorisation code: the browser and the local redirect server first, then a pasted code or redirect
    /// URL. The redirect URL is always `http://127.0.0.1:<port>/callback`; `--listen-host` only chooses the address
    /// the server binds (in a container: `0.0.0.0` with the port published to the host's loopback).
    fn receive_code(&mut self, url: &str, args: &Args) -> Result<Option<Zeroizing<String>>, Stop> {
        let port = args.port;
        if args.no_browser {
            self.say("Open this URL in a browser and log in:");
            self.say(url);
            return self.paste_code();
        }
        let host = args.listen_host;
        if !host.is_loopback() {
            self.err(&format!(
                "Warning: listening on {host}:{port}. Anyone who can reach that address can deliver a login code; \
                 use --listen-host only inside a container whose port is published to 127.0.0.1 (for example -p \
                 127.0.0.1:{port}:{port}). The account check still refuses a token issued to another account."
            ));
        }
        let (server, busy) = self.start_server(host, port);
        // On a busy port the redirect would reach that other program (with the code): no browser is opened for it.
        let opened = !busy && (self.io.open_browser)(url);
        if opened {
            self.say(
                "Your browser shows the TradeSmart login page; log in there. If no browser opened, open this URL:",
            );
        } else if server.is_some() {
            self.say(
                "Open this URL in your browser and log in; this window continues by itself after the redirect.",
            );
        } else {
            self.say("Open this URL in a browser and log in:");
        }
        self.say(url);
        if let Some(server) = server {
            let seconds = (self.io.wait.as_millis() + 500) / 1000;
            self.say(&format!(
                "Waiting up to {seconds} s for the redirect to http://{}:{port}{CALLBACK_PATH} ...",
                Ipv4Addr::LOCALHOST
            ));
            let waited = self.rt.block_on(wait_for_code(
                &server,
                &mut *self.io.stderr,
                self.io.wait,
                self.io.interrupt,
            ));
            self.rt.block_on(server.close());
            for note in server.take_notes() {
                self.err(note);
            }
            match waited {
                Err(stop) => return Err(stop),
                Ok(Some(code)) => return Ok(Some(code)),
                Ok(None) => {
                    // A redirect answered "Login complete" just as the wait ended: its code is used, never dropped.
                    if let Some(code) = server.take_code() {
                        return Ok(Some(code));
                    }
                    self.err(&format!(
                        "No redirect received in time. If no browser opened, run `{PROG} login --no-browser`."
                    ));
                }
            }
        }
        self.paste_code()
    }

    /// The redirect server on `host:port`, and whether the port was busy; `None` (said) when it cannot listen.
    fn start_server(&mut self, host: Ipv4Addr, port: u16) -> (Option<CallbackServer>, bool) {
        let host_text = host.to_string();
        let bound = self.rt.block_on(async {
            let listener = bind_callback(host, port).await?;
            Ok::<_, std::io::Error>(CallbackServer::start(listener, &host_text))
        });
        match bound {
            Ok(server) => (Some(server), false),
            Err(e) if port_is_busy(&e) => {
                self.err(&busy_port_message(host, port, cfg!(windows)));
                (None, true)
            }
            Err(e) => {
                self.err(&format!(
                    "Cannot listen on {host}:{port} ({}); paste the code instead.",
                    reason(&e)
                ));
                (None, false)
            }
        }
    }

    // ---- client id and keys ----

    /// A `TRADESMART_*` variable as set when it is set and not empty (a blank value is used, then refused as empty);
    /// one set to text that is not valid Unicode is a usage error naming it.
    fn set_variable(&self, name: &str) -> Result<Option<String>, Stop> {
        match self.io.env.var_os(name) {
            None => Ok(None),
            Some(value) if value.is_empty() => Ok(None),
            Some(value) => value.into_string().map(Some).map_err(|_| {
                usage(format!(
                    "{name} is set but is not valid Unicode text; fix it or unset it"
                ))
            }),
        }
    }

    /// `--client-id`, else `TRADESMART_CLIENT_ID`, else a prompt (with the sign-up link on a first login); trimmed
    /// and not empty.
    fn client_id_setting(
        &mut self,
        option: Option<&str>,
        first_login: bool,
    ) -> Result<String, Stop> {
        let value = match option {
            Some(value) => value.to_owned(),
            None => match self.set_variable(CLIENT_ID_VAR)? {
                Some(value) => value,
                None => {
                    if first_login {
                        self.say(&format!(
                            "No TradeSmart account yet? Open one at {}",
                            signup_url("cli")
                        ));
                    }
                    match self.prompt("Client id: ")? {
                        Some(answer) => answer.as_str().to_owned(),
                        None => {
                            return Err(usage(format!(
                                "No client id given: pass --client-id or set {CLIENT_ID_VAR}."
                            )));
                        }
                    }
                }
            },
        };
        let value = py_strip(&value);
        if value.is_empty() {
            return Err(usage("The client id must not be empty."));
        }
        Ok(value.to_owned())
    }

    /// Each key from, in order: `--app-key` / `TRADESMART_APP_KEY` and `TRADESMART_SECRET_KEY`, the entry saved for
    /// `client_id`, a prompt without echo. The saved-keys file is read only when a key is still missing; an unusable
    /// file is a usage error (its content is never shown).
    fn resolve_keys(
        &mut self,
        client_id: &str,
        keys_path: &Path,
        app_key_option: Option<&str>,
        forget: &str,
    ) -> Result<LoginKeys, Stop> {
        let (mut app, mut app_source) = match app_key_option {
            Some(value) => (Some(Zeroizing::new(value.to_owned())), Source::Typed),
            None => (
                self.set_variable(APP_KEY_VAR)?.map(Zeroizing::new),
                Source::Environment,
            ),
        };
        let mut secret = self.set_variable(SECRET_KEY_VAR)?.map(Zeroizing::new);
        let mut secret_source = Source::Environment;
        if app.is_none() || secret.is_none() {
            let saved = read_saved_keys(keys_path, client_id, self.io.env.platform()).map_err(|e| {
                usage(format!(
                    "Cannot log in with saved keys: {e}. Remove that file with `{forget}` (it removes every saved \
                     key there and the saved login), or set {APP_KEY_VAR} and {SECRET_KEY_VAR}."
                ))
            })?;
            if let Some(saved) = saved {
                if app.is_none() {
                    if let Some(key) = saved.app_key {
                        app = Some(Zeroizing::new(key));
                        app_source = Source::Saved;
                    }
                }
                if secret.is_none() {
                    if let Some(key) = saved.secret_key {
                        secret = Some(Zeroizing::new(key.expose().to_owned()));
                        secret_source = Source::Saved;
                    }
                }
            }
        }
        let app = match app {
            Some(app) => app,
            None => {
                app_source = Source::Typed;
                self.read_secret("App key: ")?.ok_or_else(|| {
                    usage(format!(
                        "No app key given: pass --app-key or set {APP_KEY_VAR}."
                    ))
                })?
            }
        };
        let secret = match secret {
            Some(secret) => secret,
            None => {
                secret_source = Source::Typed;
                self.read_secret("Secret key: ")?
                    .ok_or_else(|| usage(format!("No secret key given: set {SECRET_KEY_VAR}.")))?
            }
        };
        let app = py_strip(&app);
        if app.is_empty() {
            return Err(usage("The app key must not be empty."));
        }
        let secret = py_strip(&secret);
        if secret.is_empty() {
            return Err(usage("The secret key must not be empty."));
        }
        Ok(LoginKeys {
            app_key: Secret::new(app),
            secret_key: Secret::new(secret),
            app_source,
            secret_source,
        })
    }

    /// After a failed login that used saved keys: they may be wrong; how to forget them (no retry, no loop, the entry
    /// is kept).
    fn saved_keys_hint(
        &mut self,
        keys: &LoginKeys,
        client_id: &str,
        keys_path: &Path,
        forget: &str,
    ) {
        if !keys.any_saved() {
            return;
        }
        let id = quoted_arg(client_id, self.platform());
        self.err(&format!(
            "The keys saved for {client_id} in {} were used. If they are wrong or were changed on the API Dashboard, \
             forget them with `{forget} --client-id {id}` and log in again.",
            keys_path.display()
        ));
    }

    /// Saves the typed keys (never ones from the environment) after the token was saved; a failure only warns.
    fn remember_keys(&mut self, keys: &LoginKeys, client_id: &str, keys_path: &Path, forget: &str) {
        let given = SavedKeys {
            app_key: (keys.app_source == Source::Typed).then(|| keys.app_key.expose().to_owned()),
            secret_key: (keys.secret_source == Source::Typed).then(|| keys.secret_key.clone()),
        };
        if given.app_key.is_none() && given.secret_key.is_none() {
            return;
        }
        if let Err(e) = save_keys(keys_path, client_id, &given, self.io.env.platform()) {
            self.err(&format!(
                "The keys could not be saved to {} ({}); the next login asks for them again.",
                keys_path.display(),
                e.why
            ));
            return;
        }
        let what = join_names(given.app_key.is_some(), given.secret_key.is_some());
        self.say(&format!(
            "Saved the {what} for {client_id} to {} (readable only by you, not encrypted); the next login uses them.",
            keys_path.display()
        ));
        let id = quoted_arg(client_id, self.platform());
        self.say(&format!("Forget them with `{forget} --client-id {id}`."));
    }
}

/// Waits for the redirect's code until `wait` ends (`None`), reporting each refusal line on `stderr` as it comes;
/// `Stop::Cancelled` when the interrupt fires first.
async fn wait_for_code(
    server: &CallbackServer,
    stderr: &mut dyn Write,
    wait: std::time::Duration,
    interrupt: &Interrupt,
) -> Result<Option<Zeroizing<String>>, Stop> {
    let deadline = tokio::time::Instant::now() + wait;
    loop {
        for note in server.take_notes() {
            let _ = writeln!(stderr, "{note}");
        }
        if let Some(code) = server.take_code() {
            return Ok(Some(code));
        }
        if interrupt.is_triggered() {
            return Err(Stop::Cancelled);
        }
        let changed = pin!(server.changed());
        let timer = pin!(tokio::time::sleep_until(deadline));
        let cancelled = pin!(interrupt.triggered());
        match select(changed, select(timer, cancelled)).await {
            Either::Left(_) => {}
            Either::Right((Either::Left(_), _)) => return Ok(None),
            Either::Right((Either::Right(_), _)) => return Err(Stop::Cancelled),
        }
    }
}

// ---- shell texts ----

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
fn cmd_safe(text: &str) -> bool {
    !text.contains(['%', '"'])
}

/// The commands that set `TRADESMART_TOKEN_FILE` to `path` in each shell of `platform`.
pub(crate) fn env_hints(path: &str, platform: Platform) -> Vec<String> {
    if !platform.windows_rules() {
        return vec![format!("export {TOKEN_FILE_VAR}={}", posix_quote(path))];
    }
    let cmd = if cmd_safe(path) {
        format!("set \"{TOKEN_FILE_VAR}={path}\"")
    } else {
        "(this path cannot be quoted safely for cmd; use PowerShell)".to_owned()
    };
    vec![
        format!(
            "PowerShell: $env:{TOKEN_FILE_VAR} = {}",
            powershell_quote(path)
        ),
        format!("cmd:        {cmd}"),
    ]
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

/// `text` as one command-line argument: as it is when plain, else quoted for `platform`.
pub(crate) fn quoted_arg(text: &str, platform: Platform) -> String {
    let plain = !text.is_empty()
        && text
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_' | b'.'));
    if plain {
        text.to_owned()
    } else {
        command_arg(text, platform).0
    }
}
