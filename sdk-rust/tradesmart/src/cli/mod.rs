//! The `tradesmart` login command (feature `cli`): `tradesmart login | token-path | logout`, the implementation of
//! the binary of the `tradesmart-cli` crate (`cargo install tradesmart-cli`), which only calls [`run`]. It logs in once
//! a day in the browser and saves the token where [`AsyncTradeSmart::from_env`](crate::AsyncTradeSmart::from_env) and
//! the blocking `TradeSmart::from_env` find it, in the same token file and saved-keys file as every other
//! TradeSmart SDK's login command (contract §6.6 and §6.7).
//!
//! It never writes the access token, the secret key, the checksum or the login code to its output. It installs no
//! signal handler of its own: an interrupt (Ctrl+C) reaches it only as an [`Interrupt`] that the caller triggers.

mod args;
mod browser;
mod callback;
mod login;
mod prompt;

use std::ffi::OsString;
use std::fmt;
use std::io::{self, BufRead, Write};
use std::path::{Path, PathBuf};
use std::pin::pin;
use std::sync::atomic::{AtomicBool, AtomicU8, Ordering};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use std::time::Duration;

use tokio::runtime::Runtime;
use tokio::sync::Notify;

use crate::config::ClientConfig;
use crate::core::fields::py_strip;
use crate::env::{Platform, ProcessEnv, ProcessEnvironment};
use crate::environments::{
    ENVIRONMENT_VAR, Environment, VARIABLE_NOTE, environment_from_variable, refuse_logout,
    variables_for,
};
use crate::token::keys::{
    delete_key_file, forget_keys, key_file_path, other_environment_link, saved_client_ids,
};
use crate::token::resolve_token_path;
use args::{Args, Command};
use prompt::Restore;

/// Success.
pub(crate) const EXIT_OK: i32 = 0;
/// The login failed or was cancelled.
pub(crate) const EXIT_FAILED: i32 = 1;
/// A usage or configuration error.
pub(crate) const EXIT_USAGE: i32 = 2;
/// How the command is run.
pub(crate) const PROG: &str = "tradesmart";
/// How long the command waits for the redirect.
pub(crate) const CALLBACK_WAIT: Duration = Duration::from_secs(120);
/// The refusal of a call from inside a tokio runtime (the command runs a runtime of its own).
const IN_RUNTIME: &str = "tradesmart::cli::run must not be called from inside a tokio runtime";

/// An interrupt of a running command (Ctrl+C), shared by its clones. The program that runs the command listens for the
/// interrupt signal itself and calls [`Interrupt::trigger`]; the command then ends a prompt or the wait for the redirect
/// with "Cancelled." and exit code 1, with the terminal's echo restored. A prompt blocked in a read of standard input
/// sees the interrupt once that read returns, so a program whose input may block should also end itself shortly after
/// triggering (the `tradesmart` binary of the `tradesmart-cli` crate does, after one second), with two rules:
///
/// - The program ends the command only after [`Interrupt::claim_exit`] returned `true`. Once the code has been
///   exchanged and the command has begun saving the token and keys ([`Interrupt::is_committing`]), that claim returns
///   `false`: the command no longer stops for the interrupt and finishes (with its own exit code), and the program
///   must not end it either; it waits for [`run`] to return. A claim that wins first means the command never begins
///   the save.
/// - "Cancelled." is written once: whoever writes it (the command, or the program ending a stuck command) first calls
///   [`Interrupt::claim_cancelled_line`] and writes the line only when that returns `true`.
///
/// Use one `Interrupt` per [`run`]: its states (triggered, committing or exit claimed, the line claimed) are never
/// reset, so a second `run` with the same value would start already interrupted, committed or ending. Make a new one for each call.
#[derive(Clone, Default)]
pub struct Interrupt {
    inner: Arc<Shared>,
}

/// The command runs; nobody has committed or claimed the forced exit yet.
const RUNNING: u8 = 0;
/// The command exchanged the code and saves the login: the program must not end it.
const COMMITTING: u8 = 1;
/// The program around the command claimed the forced exit: the command must not commit.
const ENDING: u8 = 2;

/// The state of an [`Interrupt`] and its clones.
#[derive(Default)]
struct Shared {
    triggered: AtomicBool,
    /// [`RUNNING`], then either [`COMMITTING`] (the command won: the code was exchanged and the save runs to its end)
    /// or [`ENDING`] (the program around it won: it ends the process, and the command never commits). Each side moves
    /// it only from `RUNNING`, so exactly one of them wins.
    state: AtomicU8,
    /// Set by the first claim of the "Cancelled." line.
    cancelled_line: AtomicBool,
    /// Wakes a wait for the redirect.
    wake: Notify,
    /// The echo restore of a key prompt in progress, run by `trigger`.
    restore: Mutex<Option<Arc<Restore>>>,
}

/// The guard of `mutex`, also after a panic elsewhere poisoned it.
pub(crate) fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(PoisonError::into_inner)
}

impl Interrupt {
    /// A new, untriggered interrupt.
    pub fn new() -> Self {
        Self::default()
    }

    /// Interrupts the command: a key prompt in progress gets its terminal echo back at once, and the command stops
    /// with "Cancelled." (exit code 1) at its next prompt, during the wait for the redirect or during the exchange of
    /// the code. After the exchange (see [`Interrupt::is_committing`]) it no longer stops the command. Safe to call
    /// from any thread, and more than once.
    pub fn trigger(&self) {
        self.inner.triggered.store(true, Ordering::SeqCst);
        self.inner.wake.notify_waiters();
        let restore = lock(&self.inner.restore).take();
        if let Some(restore) = restore {
            restore.run();
        }
    }

    /// Whether [`Interrupt::trigger`] was called.
    pub fn is_triggered(&self) -> bool {
        self.inner.triggered.load(Ordering::SeqCst)
    }

    /// Whether the command has exchanged the code and is saving the login: from then on it finishes by itself (with
    /// its own exit code) and must not be ended from outside, interrupted or not. A program that ends the command
    /// decides with [`Interrupt::claim_exit`], which cannot race with the start of the save; this is only a reading.
    pub fn is_committing(&self) -> bool {
        self.inner.state.load(Ordering::SeqCst) == COMMITTING
    }

    /// Marks the login as committing (the code was exchanged); see [`Interrupt::is_committing`]. `false` when the
    /// program around the command has already claimed the forced exit ([`Interrupt::claim_exit`]): the command then
    /// stops as cancelled and saves nothing.
    pub(crate) fn begin_commit(&self) -> bool {
        self.inner
            .state
            .compare_exchange(RUNNING, COMMITTING, Ordering::SeqCst, Ordering::SeqCst)
            .is_ok()
    }

    /// Claims the right to end the process from outside the command (the program's forced exit after Ctrl+C): `true`
    /// when the command has not begun saving the login, and from then on it never begins (it stops as cancelled and
    /// saves nothing, should it still get that far); `false` once it is saving, when the program must leave it to
    /// finish and wait for [`run`] to return. The decision is atomic with the command's own: whichever comes first
    /// wins. Claiming again gives the same answer.
    pub fn claim_exit(&self) -> bool {
        match self
            .inner
            .state
            .compare_exchange(RUNNING, ENDING, Ordering::SeqCst, Ordering::SeqCst)
        {
            Ok(_) => true,
            Err(state) => state == ENDING,
        }
    }

    /// Claims the single "Cancelled." line: `true` for the first caller only, who then writes it. The command claims
    /// it when it stops for the interrupt; a program that ends a stuck command claims it before writing its own.
    pub fn claim_cancelled_line(&self) -> bool {
        !self.inner.cancelled_line.swap(true, Ordering::SeqCst)
    }

    /// Completes once the interrupt is triggered (at once when it already was).
    pub(crate) async fn triggered(&self) {
        loop {
            let mut notified = pin!(self.inner.wake.notified());
            notified.as_mut().enable();
            if self.is_triggered() {
                return;
            }
            notified.await;
        }
    }

    /// Sets (or clears) the echo restore that a trigger runs.
    fn guard_terminal(&self, restore: Option<Arc<Restore>>) {
        *lock(&self.inner.restore) = restore;
    }
}

impl fmt::Debug for Interrupt {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Interrupt")
            .field("triggered", &self.is_triggered())
            .field("committing", &self.is_committing())
            .finish()
    }
}

/// Runs the `tradesmart` command with `args`, the arguments after the program name, and returns its exit code: 0
/// success, 1 login failed or cancelled, 2 usage or configuration error. Commands: `login` (the default, also when the
/// first argument is not a command), `token-path` and `logout`; `--help` lists the options.
///
/// This is the implementation of the `tradesmart` binary (`cargo install tradesmart-cli`); a program rarely calls it
/// itself. Answers are read from `stdin` one line at a time; a key prompt turns off the echo of this process's terminal
/// when its standard input is one (else it warns once that the input may show). Output goes to `stdout` and `stderr`
/// and never holds the access token, the secret key, the checksum or the login code. The login page opens with the
/// system's browser opener (its address is always printed too), and the redirect is received on a local server for
/// up to 120 s. Files: the token file of `from_env` (or `--token-file`) and the saved keys beside it.
///
/// `run` runs a current-thread tokio runtime of its own and shuts it down, with every task and connection the command
/// started, before it returns. **It must not be called from inside a tokio runtime**: there it writes
/// "tradesmart::cli::run must not be called from inside a tokio runtime" to `stderr` and returns 2. `interrupt` is
/// how the caller cancels it (see [`Interrupt`]); `run` installs no signal handler.
pub fn run(
    args: Vec<OsString>,
    stdin: &mut dyn BufRead,
    stdout: &mut dyn Write,
    stderr: &mut dyn Write,
    interrupt: &Interrupt,
) -> i32 {
    let env = ProcessEnv;
    let open = |url: &str| browser::open(&env, url);
    run_with(
        args,
        CliIo {
            env: &env,
            stdin,
            stdout,
            stderr,
            no_echo: &prompt::terminal_no_echo,
            open_browser: &open,
            base_config: ClientConfig::default(),
            wait: CALLBACK_WAIT,
            interrupt,
        },
    )
}

/// What the command works with; the tests replace each part.
pub(crate) struct CliIo<'a> {
    /// The variables, home folder, platform and current folder.
    pub(crate) env: &'a dyn ProcessEnvironment,
    /// The answers, one line each.
    pub(crate) stdin: &'a mut dyn BufRead,
    /// The command's messages and prompts.
    pub(crate) stdout: &'a mut dyn Write,
    /// Errors and warnings.
    pub(crate) stderr: &'a mut dyn Write,
    /// Turns the terminal's echo off for a key prompt; `None` when standard input is not a terminal.
    pub(crate) no_echo: &'a dyn Fn() -> Option<prompt::NoEcho>,
    /// Opens the login page; `false` when no browser could be opened.
    pub(crate) open_browser: &'a dyn Fn(&str) -> bool,
    /// The client's configuration (the tests point it at loopback).
    pub(crate) base_config: ClientConfig,
    /// How long the redirect is waited for.
    pub(crate) wait: Duration,
    /// The caller's interrupt.
    pub(crate) interrupt: &'a Interrupt,
}

#[cfg(test)]
thread_local! {
    /// The tasks still alive on the command's runtime when the last `run_with` on this thread ended.
    static LAST_ALIVE_TASKS: std::cell::Cell<Option<usize>> = const { std::cell::Cell::new(None) };
}

/// The tasks still alive on the command's runtime when the last `run_with` on this thread ended.
#[cfg(test)]
pub(crate) fn last_alive_tasks() -> Option<usize> {
    LAST_ALIVE_TASKS.with(std::cell::Cell::get)
}

/// [`run`] with `io`.
pub(crate) fn run_with(args: Vec<OsString>, io: CliIo<'_>) -> i32 {
    if tokio::runtime::Handle::try_current().is_ok() {
        let _ = writeln!(io.stderr, "{IN_RUNTIME}");
        return EXIT_USAGE;
    }
    let runtime = match tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
    {
        Ok(runtime) => runtime,
        Err(e) => {
            let _ = writeln!(
                io.stderr,
                "Unexpected error: the command's runtime could not start ({})",
                reason(&e)
            );
            return EXIT_FAILED;
        }
    };
    let mut cli = Cli {
        io,
        rt: &runtime,
        echo_warned: false,
        environment: Environment::Production,
        variable_set: false,
        by_variable: false,
    };
    let outcome = cli.run(args);
    let Cli { io, .. } = cli;
    #[cfg(test)]
    {
        LAST_ALIVE_TASKS.with(|alive| alive.set(Some(runtime.metrics().num_alive_tasks())));
        if let Some(stall) = STALL_SHUTDOWN.with(std::cell::Cell::get) {
            runtime.spawn_blocking(move || std::thread::sleep(stall));
        }
    }
    // Every task and blocking job of the command ends here, before anything more is written.
    drop(runtime);
    match outcome {
        Some(code) => code,
        None => {
            // Once: a program that gave up waiting for the shutdown above may have written it already.
            if io.interrupt.claim_cancelled_line() {
                let _ = writeln!(io.stderr, "Cancelled.");
                let _ = io.stderr.flush();
            }
            EXIT_FAILED
        }
    }
}

#[cfg(test)]
thread_local! {
    /// A blocking job of this length left in the command's runtime when it shuts down (tests of a slow shutdown).
    static STALL_SHUTDOWN: std::cell::Cell<Option<Duration>> = const { std::cell::Cell::new(None) };
    /// Run on this thread right after the code was exchanged (tests of an interrupt at that moment).
    static ON_COMMIT: std::cell::RefCell<Option<Box<dyn Fn()>>> = const { std::cell::RefCell::new(None) };
    /// Run on this thread once the exchange succeeded, before the command decides to commit (tests of an interrupt
    /// or a forced exit claimed between the two).
    static ON_EXCHANGED: std::cell::RefCell<Option<Box<dyn Fn()>>> = const { std::cell::RefCell::new(None) };
}

/// Runs `hook` once the exchange succeeded, before the commit decision, on this thread, until the guard drops.
#[cfg(test)]
pub(crate) fn on_exchanged(hook: impl Fn() + 'static) -> HookGuard {
    ON_EXCHANGED.with(|cell| *cell.borrow_mut() = Some(Box::new(hook)));
    HookGuard(|| ON_EXCHANGED.with(|cell| *cell.borrow_mut() = None))
}

/// Runs the test hook of [`on_exchanged`], if any.
#[cfg(test)]
pub(crate) fn run_exchanged_hook() {
    ON_EXCHANGED.with(|cell| {
        if let Some(hook) = cell.borrow().as_ref() {
            hook();
        }
    });
}

/// Clears a test hook when dropped.
#[cfg(test)]
pub(crate) struct HookGuard(fn());

#[cfg(test)]
impl Drop for HookGuard {
    fn drop(&mut self) {
        (self.0)();
    }
}

/// Leaves a blocking job of `stall` in the command's runtime at its shutdown, on this thread, until the guard drops.
#[cfg(test)]
pub(crate) fn stall_shutdown(stall: Duration) -> HookGuard {
    STALL_SHUTDOWN.with(|cell| cell.set(Some(stall)));
    HookGuard(|| STALL_SHUTDOWN.with(|cell| cell.set(None)))
}

/// Runs `hook` right after the code was exchanged, on this thread, until the guard drops.
#[cfg(test)]
pub(crate) fn on_commit(hook: impl Fn() + 'static) -> HookGuard {
    ON_COMMIT.with(|cell| *cell.borrow_mut() = Some(Box::new(hook)));
    HookGuard(|| ON_COMMIT.with(|cell| *cell.borrow_mut() = None))
}

/// Runs the test hook of [`on_commit`], if any.
#[cfg(test)]
pub(crate) fn run_commit_hook() {
    ON_COMMIT.with(|cell| {
        if let Some(hook) = cell.borrow().as_ref() {
            hook();
        }
    });
}

/// Why a command stopped early.
enum Stop {
    /// A usage or configuration error (exit 2) and its text.
    Usage(String),
    /// The interrupt was triggered (exit 1).
    Cancelled,
}

/// A usage error with `text`.
fn usage(text: impl Into<String>) -> Stop {
    Stop::Usage(text.into())
}

/// The short cause of a file or system error: its text without the ` (os error N)` the standard library adds.
fn reason(err: &io::Error) -> String {
    let text = err.to_string();
    match text.rfind(" (os error ") {
        Some(at) if text.ends_with(')') => text.get(..at).unwrap_or(&text).to_owned(),
        _ => text,
    }
}

/// One run of the command.
struct Cli<'a, 'r> {
    io: CliIo<'a>,
    rt: &'r Runtime,
    /// Set once the warning that a key prompt will echo was shown.
    echo_warned: bool,
    /// The environment of this run: the sandbox with `--sandbox` or `TRADESMART_ENVIRONMENT=sandbox`, else
    /// production (decided before any command runs).
    environment: Environment,
    /// `TRADESMART_ENVIRONMENT` is set (not blank), with or without `--sandbox`: the save and logout refusals then say
    /// to unset it first.
    variable_set: bool,
    /// `TRADESMART_ENVIRONMENT`, not `--sandbox`, decided the environment of the run.
    by_variable: bool,
}

impl Cli<'_, '_> {
    /// The exit code; `None` when the command stopped for the interrupt (the caller says "Cancelled." once the
    /// runtime is down).
    fn run(&mut self, args: Vec<OsString>) -> Option<i32> {
        let parsed = match args::parse(args) {
            Ok(parsed) => parsed,
            Err(text) => {
                self.err(&format!("{PROG}: error: {text}"));
                self.err(&format!("Run `{PROG} --help` for the options."));
                return Some(EXIT_USAGE);
            }
        };
        if parsed.command != Command::Help {
            if let Err(text) = self.choose_environment(&parsed) {
                self.err(&text);
                return Some(EXIT_USAGE);
            }
        }
        let result = match parsed.command {
            Command::Help => {
                self.say(&args::help_text());
                return Some(EXIT_OK);
            }
            Command::TokenPath => self.token_path(&parsed),
            Command::Logout => self.logout(&parsed),
            Command::Login => self.login(&parsed),
        };
        match result {
            Ok(code) => Some(code),
            Err(Stop::Cancelled) => None,
            Err(Stop::Usage(text)) => {
                self.err(&text);
                Some(EXIT_USAGE)
            }
        }
    }

    /// Writes a line to stdout (a failed write is ignored: nothing better can be done).
    fn say(&mut self, line: &str) {
        let _ = writeln!(self.io.stdout, "{line}");
        let _ = self.io.stdout.flush();
    }

    /// Writes a line to stderr.
    fn err(&mut self, line: &str) {
        let _ = writeln!(self.io.stderr, "{line}");
        let _ = self.io.stderr.flush();
    }

    /// The environment's platform: whose file rules apply.
    fn platform(&self) -> Platform {
        self.io.env.platform()
    }

    // ---- the token file ----

    /// The command's token file: `--token-file` (a leading `~` expanded, made absolute), else the environment's token
    /// file variable (`TRADESMART_TOKEN_FILE`, in the sandbox `TRADESMART_SANDBOX_TOKEN_FILE`),
    /// else the environment's per-user default.
    fn token_file(&self, option: Option<&str>) -> Result<PathBuf, Stop> {
        let given = option.filter(|value| !value.is_empty());
        let variable = variables_for(self.environment).token_file;
        let result = match given {
            Some(value) => resolve_token_path(
                &TokenFileOption {
                    inner: self.io.env,
                    name: variable,
                    value,
                },
                self.environment,
            ),
            None => resolve_token_path(self.io.env, self.environment),
        };
        result.map_err(|e| {
            let text = e.to_string();
            if given.is_some() && text.starts_with(&format!("{variable} is not a valid path")) {
                usage("--token-file is not a valid path; give the token file's path")
            } else {
                usage(text)
            }
        })
    }

    /// ` --sandbox` in the sandbox and nothing in production: the flag the commands named in messages carry.
    pub(super) fn sandbox_flag(&self) -> &'static str {
        match self.environment {
            Environment::Sandbox => " --sandbox",
            _ => "",
        }
    }

    /// This command's login command as the installed command names itself: `tradesmart login` (`--sandbox` in the
    /// sandbox).
    pub(super) fn login_command(&self) -> String {
        format!("{PROG} login{}", self.sandbox_flag())
    }

    /// Decides the environment of the run: `--sandbox`, else `TRADESMART_ENVIRONMENT`, else production. `Err` is the
    /// usage error (exit 2, before any request): a bad variable is refused even with `--sandbox`, and `--sandbox` with
    /// `TRADESMART_ENVIRONMENT=production` is a conflict.
    fn choose_environment(&mut self, args: &Args) -> Result<(), String> {
        let variable = environment_from_variable(self.io.env).map_err(|e| e.to_string())?;
        self.variable_set = variable.is_some();
        self.environment = match (args.sandbox, variable) {
            (true, Some(Environment::Production)) => {
                return Err(format!(
                    "--sandbox conflicts with {ENVIRONMENT_VAR}=production; remove one"
                ));
            }
            (true, _) => Environment::Sandbox,
            (false, Some(chosen)) => {
                self.by_variable = true;
                chosen
            }
            (false, None) => Environment::Production,
        };
        Ok(())
    }

    /// The note saying `TRADESMART_ENVIRONMENT` chose the sandbox (contract §6.6); `None` otherwise.
    pub(super) fn variable_note(&self) -> Option<&'static str> {
        (self.environment == Environment::Sandbox && self.by_variable).then_some(VARIABLE_NOTE)
    }

    /// Whether `path` is the token file `from_env` reads (letter case ignored under Windows rules).
    fn is_default_token_file(&self, path: &Path) -> bool {
        let Ok(default) = resolve_token_path(self.io.env, self.environment) else {
            return false;
        };
        if self.platform().windows_rules() {
            default.to_string_lossy().to_lowercase() == path.to_string_lossy().to_lowercase()
        } else {
            default == path
        }
    }

    /// `tradesmart logout --forget-keys`, naming `path` when it is not the default token file.
    fn forget_command(&self, path: &Path) -> login::Printed {
        let mut command = format!("{PROG} logout{}", self.sandbox_flag());
        let mut powershell_only = false;
        if !self.is_default_token_file(path) {
            let (arg, only) = login::command_arg(&path.display().to_string(), self.platform());
            command.push_str(" --token-file ");
            command.push_str(&arg);
            powershell_only = only;
        }
        command.push_str(" --forget-keys");
        login::Printed {
            text: command,
            powershell_only,
        }
    }

    fn token_path(&mut self, args: &Args) -> Result<i32, Stop> {
        if let Some(note) = self.variable_note() {
            // On stderr: stdout stays the bare path.
            self.err(note);
        }
        let path = self.token_file(args.token_file.as_deref())?;
        self.say(&path.display().to_string());
        Ok(EXIT_OK)
    }

    // ---- logout ----

    fn logout(&mut self, args: &Args) -> Result<i32, Stop> {
        if let Some(note) = self.variable_note() {
            self.err(note);
        }
        let path = self.token_file(args.token_file.as_deref())?;
        // Never remove the other environment's login, nor its keys (`--forget-keys` included).
        if let Some(why) =
            refuse_logout(&path, self.environment, self.platform(), self.variable_set)
        {
            self.err(&why);
            return Ok(EXIT_FAILED);
        }
        let mut status = self.remove_login(&path);
        if !args.forget_keys {
            return Ok(status);
        }
        let keys_path = key_file_path(&path, self.environment);
        match args.client_id.as_deref() {
            Some(client_id) => {
                // Never blank: the arguments refuse it.
                let client_id = py_strip(client_id).to_owned();
                if let Some(problem) = other_environment_link(&keys_path, self.environment) {
                    // Forgetting one id would rewrite that file under this name.
                    self.err(&format!("Cannot forget the keys of {client_id}: {problem}"));
                    return Ok(EXIT_FAILED);
                }
                let forget = self.forget_command(&path);
                status = status.max(self.forget_client_keys(&keys_path, &client_id, &forget));
            }
            None => status = status.max(self.forget_all_keys(&keys_path)),
        }
        Ok(status)
    }

    /// Deletes the token file (a link is removed, not its target) and says so.
    fn remove_login(&mut self, path: &Path) -> i32 {
        match delete_file(path) {
            Ok(true) => {
                self.say(&format!("Removed the saved login at {}.", path.display()));
                EXIT_OK
            }
            Ok(false) => {
                self.say(&format!("No saved login at {}.", path.display()));
                EXIT_OK
            }
            Err(why) => {
                self.err(&format!(
                    "Could not remove the saved login at {} ({why}).",
                    path.display()
                ));
                EXIT_FAILED
            }
        }
    }

    /// Removes the saved keys of one client id.
    fn forget_client_keys(
        &mut self,
        keys_path: &Path,
        client_id: &str,
        forget: &login::Printed,
    ) -> i32 {
        match forget_keys(keys_path, client_id, self.platform()) {
            Ok(true) => {
                self.say(&format!(
                    "Forgot the saved keys for {client_id} in {}.",
                    keys_path.display()
                ));
                EXIT_OK
            }
            Ok(false) => {
                self.say(&format!(
                    "No saved keys for {client_id} in {}.",
                    keys_path.display()
                ));
                EXIT_OK
            }
            Err(e) if e.why.starts_with("the saved keys cannot be ") => {
                self.err(&format!(
                    "Could not update the saved keys at {} ({}).",
                    keys_path.display(),
                    e.why
                ));
                EXIT_FAILED
            }
            Err(e) => {
                let run = forget.backticked(None, self.platform());
                self.err(&format!(
                    "Cannot forget the keys of {client_id}: {e}. Run {run} (without --client-id) to remove the whole \
                     file."
                ));
                EXIT_FAILED
            }
        }
    }

    /// Removes the whole saved-keys file and says whose keys went (the client ids, or that it was unreadable).
    fn forget_all_keys(&mut self, keys_path: &Path) -> i32 {
        // Unusable (a link to another environment's keys included): removed below without reading or showing it.
        let ids = saved_client_ids(keys_path, self.platform()).ok();
        match delete_key_file(keys_path) {
            Err(e) => {
                self.err(&format!(
                    "Could not remove the saved keys at {} ({}).",
                    keys_path.display(),
                    e.why
                ));
                EXIT_FAILED
            }
            Ok(false) => {
                self.say(&format!("No saved keys at {}.", keys_path.display()));
                EXIT_OK
            }
            Ok(true) => {
                match ids {
                    Some(ids) => self.say(&format!(
                        "Forgot the saved keys of every client id ({}): removed {}.",
                        ids.join(", "),
                        keys_path.display()
                    )),
                    None => self.say(&format!(
                        "Removed the unreadable saved keys file {}.",
                        keys_path.display()
                    )),
                }
                EXIT_OK
            }
        }
    }
}

/// Removes the file or link at `path`; `false` when there is none. A folder is refused.
fn delete_file(path: &Path) -> Result<bool, String> {
    let info = match std::fs::symlink_metadata(path) {
        Ok(info) => info,
        Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(false),
        Err(e) => return Err(reason(&e)),
    };
    if info.is_dir() {
        return Err("is a folder, not a file".to_owned());
    }
    match std::fs::remove_file(path) {
        Ok(()) => Ok(true),
        Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(false),
        Err(e) => Err(reason(&e)),
    }
}

/// An environment whose token file variable (`name`: `TRADESMART_TOKEN_FILE`, in the sandbox
/// `TRADESMART_SANDBOX_TOKEN_FILE`) is the `--token-file` option's value.
struct TokenFileOption<'a> {
    inner: &'a dyn ProcessEnvironment,
    name: &'a str,
    value: &'a str,
}

impl ProcessEnvironment for TokenFileOption<'_> {
    /// The option's value for the token file variable (the name ignoring letter case under Windows rules).
    fn var_os(&self, name: &str) -> Option<OsString> {
        let is_option = name == self.name
            || (self.inner.platform().windows_rules() && name.eq_ignore_ascii_case(self.name));
        if is_option {
            Some(OsString::from(self.value))
        } else {
            self.inner.var_os(name)
        }
    }

    fn home_dir(&self) -> Option<PathBuf> {
        self.inner.home_dir()
    }

    fn platform(&self) -> Platform {
        self.inner.platform()
    }

    fn cwd(&self) -> PathBuf {
        self.inner.cwd()
    }
}

#[cfg(test)]
#[allow(
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::panic,
    clippy::indexing_slicing
)]
mod cli_tests;
