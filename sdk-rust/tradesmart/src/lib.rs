#![doc = include_str!("../README.md")]
// docs.rs (nightly rustdoc, `--cfg docsrs`): every feature-gated item shows the feature it needs.
#![cfg_attr(docsrs, feature(doc_cfg))]

mod net;
mod version;
pub use version::VERSION;

pub mod analytics;
mod auth;
#[cfg(feature = "cli")]
pub mod cli;
pub use auth::{AccessToken, build_authorize_url, compute_checksum};
#[cfg(feature = "blocking")]
pub mod blocking;
#[cfg(feature = "blocking")]
pub use blocking::{TradeSmart, TradeSmartStream};
mod client;
pub use client::{
    AsyncTradeSmart, ClientOptions, FromEnvOptions, HistoricalDataOptions, HoldingsOptions,
    OptionGreeksOptions, RequestOptions,
};
pub use client::{
    ModifyGttParams, ModifyOcoParams, ModifyOrderParams, OcoLeg, OrderMarginParams, PlaceGttParams,
    PlaceOcoParams, PlaceOrderParams, PlaceSlicedOrderParams, SlicedOrderResult,
};
mod config;
pub use config::{
    ClientConfig, ConfigValue, RateLimitMode, SANDBOX_AUTHORIZE_URL, SANDBOX_BASE_URL,
    SANDBOX_SCRIPT_MASTER_BASE_URL, SANDBOX_WS_URL,
};
mod environments;
pub use environments::Environment;
mod core;
pub use core::rejection::{RejectionKind, rejection_kind};
mod env;
mod error;
pub mod greeks;
pub use error::{
    ApiError, ConfigurationError, Error, FieldError, OrderStatusUnknownError, RateLimitError,
    RequestValidationError, ResponseParseError, SubscriptionLimitError, TradeSmartError,
    TransportErrorInfo, ValueError,
};
mod instruments;
pub use instruments::{DownloadInstrumentsOptions, InstrumentRow, InstrumentsOptions};
mod log;
mod models;
pub use models::*;
mod payload;
pub use payload::{Payload, Value};
mod price;
pub use price::Price;
mod raw;
pub use raw::{NumberText, RawObject, RawValue};
mod round;
pub use round::{InvalidInput, round_to_tick};
mod secret;
mod shell;
pub use secret::Secret;
mod stream;
pub use stream::*;
mod text;
pub use text::Text;
mod os;
#[cfg(any(test, feature = "cli"))]
mod signup;
mod time_input;
pub use time_input::{IST, TimeInput};
#[cfg(feature = "testing")]
pub mod testing;

/// The guide's testing page, compiled and run as a doctest with the offline broker
/// (`cargo test -p tradesmart --features testing --doc`); every other guide page is compiled by the `examples` crate.
#[cfg(all(doctest, feature = "testing"))]
#[doc = include_str!("../../docs/guide/testing.md")]
pub struct GuideTesting;
mod token;

/// The live-order driver's response tap (`livedriver/`, built only with `--cfg tradesmart_livedriver`); not part of the
/// API.
#[cfg(all(tradesmart_livedriver, feature = "blocking"))]
#[doc(hidden)]
pub mod livedriver_tap;

/// The benchmark seam (`benches/`, built only with `--cfg tradesmart_bench`); not part of the API.
#[cfg(tradesmart_bench)]
#[doc(hidden)]
#[path = "bench_api.rs"]
pub mod __bench;

#[cfg(test)]
#[allow(
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::panic,
    clippy::indexing_slicing
)]
mod alloc_budget_tests;
#[cfg(test)]
mod conformance;
#[cfg(test)]
mod environments_tests;
#[cfg(test)]
mod testsupport;
