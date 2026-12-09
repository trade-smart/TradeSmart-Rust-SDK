//! The one rule for a test that cannot run on this host (no symbolic links without the privilege, not root, login
//! variables of the developer's own): Rust's test harness has no runtime skip, so such a test returns early and would
//! count as passed. [`cannot_run`] says why on stderr and returns, unless `TRADESMART_TESTS_MUST_RUN=1` (set by the
//! Docker test services and by every CI job that runs the named tests), when it fails the test instead: a run that must
//! exercise every test never passes one that did not run. Shared with the integration tests through `#[path]`.

use std::ffi::OsStr;

/// The variable that makes a test that cannot run fail instead of returning.
pub(crate) const MUST_RUN_VAR: &str = "TRADESMART_TESTS_MUST_RUN";

/// Reports that the calling test cannot run here, for `reason`; the caller then returns. Panics (failing the test)
/// when `TRADESMART_TESTS_MUST_RUN=1`.
pub(crate) fn cannot_run(reason: &str) {
    cannot_run_with(std::env::var_os(MUST_RUN_VAR).as_deref(), reason);
}

/// [`cannot_run`] with the variable's value given (`None`: unset).
#[allow(clippy::panic, clippy::print_stderr)]
pub(crate) fn cannot_run_with(must_run: Option<&OsStr>, reason: &str) {
    if must_run.is_some_and(|v| v == "1") {
        panic!("this test cannot run here ({reason}), and {MUST_RUN_VAR}=1");
    }
    eprintln!("not run: {reason} (set {MUST_RUN_VAR}=1 to fail instead)");
}
