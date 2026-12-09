//! The Rust SDK's live-order driver (`specifications/live-driver.md`, protocol 2): the child process the shared
//! live-order harness starts to make the matrix's state-changing calls with this SDK. JSON lines in on stdin, JSON
//! lines out on stdout (nothing else is ever written there), masked logs on stderr.
//!
//! The driver never holds or re-implements a gate (every gate stays in the harness), never logs in, never sends a call
//! it was not asked for, never sends two calls for one request, never retries, batches or looks an order up after an
//! ambiguous reply. An unclear outcome of a state-changing call is `OrderStatusUnknownError`, never a guess.
//!
//! The one seam into the library is the response tap (`tradesmart::livedriver_tap`), compiled only with
//! `--cfg tradesmart_livedriver`: a successful write returns only its id, and the harness acts on the wire body, so
//! the driver reads every body the client receives through it. Without that flag the crate still compiles, and
//! [`protocol::serve`] refuses every client (no tap).
//!
//! Modules: [`plan`] (the start-up refusal and the environment), [`protocol`] (the loop), [`values`] (the value
//! encoding, JSON in and out, the arguments), [`errors`] (the error replies and the masking).

pub mod errors;
mod models;
pub mod plan;
pub mod protocol;
pub mod values;
