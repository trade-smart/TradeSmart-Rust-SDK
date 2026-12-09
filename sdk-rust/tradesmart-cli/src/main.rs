//! `tradesmart`: log in to TradeSmart once a day and save the access token for `TradeSmart::from_env()`, shared with
//! every other TradeSmart SDK's login command (the same token file and saved keys).
//!
//! ```sh
//! cargo install tradesmart-cli
//! tradesmart login        # the default: log in in the browser and save the token
//! tradesmart token-path   # print the token file path
//! tradesmart logout       # delete the saved token (--forget-keys: also the saved keys)
//! ```
//!
//! Run with `--help` for the options. Exit codes: 0 success, 1 login failed or cancelled, 2 usage or configuration
//! error. It never prints the access token, the secret key, the checksum or the login code. The command itself is
//! `tradesmart::cli::run`; this program only adds Ctrl+C.

use std::io::Write;
use std::sync::{Arc, Mutex, PoisonError};
use std::time::Duration;

use tradesmart::cli::{Interrupt, run};

/// How long after Ctrl+C the command may take to end by itself (a prompt blocked in a read of the terminal does not
/// see the interrupt until that read returns); then this program ends it.
const GRACE: Duration = Duration::from_secs(1);

fn main() {
    let interrupt = Interrupt::new();
    // Set when `run` has returned; whoever holds it ends the process, so "Cancelled." is never written twice.
    let finished = Arc::new(Mutex::new(false));
    watch_ctrl_c(interrupt.clone(), Arc::clone(&finished));
    let stdin = std::io::stdin();
    let code = run(
        std::env::args_os().skip(1).collect(),
        &mut stdin.lock(),
        &mut std::io::stdout(),
        &mut std::io::stderr(),
        &interrupt,
    );
    let mut done = finished.lock().unwrap_or_else(PoisonError::into_inner);
    *done = true;
    std::process::exit(code);
}

/// What the Ctrl+C watcher does once its grace period has passed.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Grace {
    /// Leave the process to `run`: it has returned, or the login is being saved (never cut short).
    Wait,
    /// End the stuck command with exit code 1, first writing "Cancelled." when `say_cancelled`.
    Exit { say_cancelled: bool },
}

/// The watcher's decision after the grace: `finished` is whether `run` has returned. Once `run` returned nothing is
/// done; otherwise the watcher claims the exit (`claim_exit`, atomic with the command's start of the save: `false`
/// while the login is being saved, which is never cut short, and then nothing is done), and only a won claim ends the
/// process, saying "Cancelled." only if the command has not said it (`claim_line`, called only then, claims the
/// single line).
fn decide(
    finished: bool,
    claim_exit: impl FnOnce() -> bool,
    claim_line: impl FnOnce() -> bool,
) -> Grace {
    if finished || !claim_exit() {
        return Grace::Wait;
    }
    Grace::Exit {
        say_cancelled: claim_line(),
    }
}

/// [`decide`] for `interrupt`.
fn after_grace(interrupt: &Interrupt, finished: bool) -> Grace {
    decide(
        finished,
        || interrupt.claim_exit(),
        || interrupt.claim_cancelled_line(),
    )
}

/// Waits for Ctrl+C on a thread of its own and triggers `interrupt`: the command restores the terminal and ends with
/// "Cancelled." (exit code 1). When it has not ended after [`GRACE`] (blocked in a read of the terminal, or slow to
/// shut down), this thread ends the process with exit code 1, saying "Cancelled." unless the command already did. Once
/// the code was exchanged the command is saving the login and finishes by itself: it is never ended then. Without a
/// usable signal handler Ctrl+C keeps its default effect.
fn watch_ctrl_c(interrupt: Interrupt, finished: Arc<Mutex<bool>>) {
    let watcher = move || {
        let Ok(runtime) = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
        else {
            return;
        };
        if runtime.block_on(tokio::signal::ctrl_c()).is_err() {
            return;
        }
        interrupt.trigger();
        std::thread::sleep(GRACE);
        // Held until the process ends, so `main` cannot exit with another code meanwhile.
        let done = finished.lock().unwrap_or_else(PoisonError::into_inner);
        if let Grace::Exit { say_cancelled } = after_grace(&interrupt, *done) {
            if say_cancelled {
                let _ = writeln!(std::io::stderr(), "Cancelled.");
            }
            std::process::exit(1);
        }
    };
    let _ = std::thread::Builder::new()
        .name("tradesmart-ctrl-c".to_owned())
        .spawn(watcher);
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_grace_ends_a_command_that_is_still_cancelling() {
        let interrupt = Interrupt::new();
        interrupt.trigger();
        assert_eq!(
            after_grace(&interrupt, false),
            Grace::Exit {
                say_cancelled: true
            }
        );
    }

    /// Once the code was exchanged the token and keys are being saved (the claim of the exit fails): the program never
    /// cuts that short, and does not even claim the "Cancelled." line (the command finishes by itself).
    #[test]
    fn the_grace_never_forces_an_exit_while_the_login_is_being_saved() {
        let mut claimed = false;
        let grace = decide(
            false,
            || false,
            || {
                claimed = true;
                true
            },
        );
        assert_eq!(grace, Grace::Wait);
        assert!(!claimed);
    }

    /// A command that returned is left alone: the exit is not even claimed.
    #[test]
    fn a_finished_command_is_never_claimed() {
        let mut claimed = false;
        let grace = decide(
            true,
            || {
                claimed = true;
                true
            },
            || true,
        );
        assert_eq!(grace, Grace::Wait);
        assert!(!claimed);
    }

    /// The watcher's claim holds: after the grace the exit stays claimed (a later save could not begin).
    #[test]
    fn the_grace_claims_the_exit_before_ending() {
        let interrupt = Interrupt::new();
        interrupt.trigger();
        assert!(matches!(after_grace(&interrupt, false), Grace::Exit { .. }));
        assert!(interrupt.claim_exit());
        assert!(!interrupt.is_committing());
    }

    #[test]
    fn the_grace_says_cancelled_only_when_the_command_has_not() {
        let interrupt = Interrupt::new();
        interrupt.trigger();
        assert!(interrupt.claim_cancelled_line(), "the command wrote it");
        assert_eq!(
            after_grace(&interrupt, false),
            Grace::Exit {
                say_cancelled: false
            }
        );
    }

    #[test]
    fn the_grace_leaves_a_finished_command_alone() {
        let interrupt = Interrupt::new();
        interrupt.trigger();
        assert_eq!(after_grace(&interrupt, true), Grace::Wait);
        // And the line was not claimed.
        assert!(interrupt.claim_cancelled_line());
    }

    #[test]
    fn decide_covers_every_state() {
        assert_eq!(
            decide(false, || true, || true),
            Grace::Exit {
                say_cancelled: true
            }
        );
        assert_eq!(
            decide(false, || true, || false),
            Grace::Exit {
                say_cancelled: false
            }
        );
        assert_eq!(decide(false, || false, || true), Grace::Wait);
        assert_eq!(decide(true, || true, || true), Grace::Wait);
    }
}
