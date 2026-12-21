//! The user guide's pages, compiled. Each guide page is the documentation of one item here, so `cargo test --doc`
//! builds every Rust code block of every page (a block that connects is `no_run`; none is `ignore`d). The runnable
//! programs are in `src/bin/`. The testing page alone is compiled by the `tradesmart` crate itself, with its `testing`
//! feature (the offline broker), so that no workspace build here pulls in the broker's HTTP server side.
#![allow(non_camel_case_types, clippy::upper_case_acronyms)]

#[cfg(doctest)]
#[doc = include_str!("../../docs/guide/README.md")]
pub struct GuideREADME;

#[cfg(doctest)]
#[doc = include_str!("../../docs/guide/analytics.md")]
pub struct GuideAnalytics;

#[cfg(doctest)]
#[doc = include_str!("../../docs/guide/architecture.md")]
pub struct GuideArchitecture;

#[cfg(doctest)]
#[doc = include_str!("../../docs/guide/async-blocking-and-cancellation.md")]
pub struct GuideAsyncBlockingAndCancellation;

#[cfg(doctest)]
#[doc = include_str!("../../docs/guide/configuration.md")]
pub struct GuideConfiguration;

#[cfg(doctest)]
#[doc = include_str!("../../docs/guide/deviations.md")]
pub struct GuideDeviations;

#[cfg(doctest)]
#[doc = include_str!("../../docs/guide/errors.md")]
pub struct GuideErrors;

#[cfg(doctest)]
#[doc = include_str!("../../docs/guide/getting-started.md")]
pub struct GuideGettingStarted;

#[cfg(doctest)]
#[doc = include_str!("../../docs/guide/greeks.md")]
pub struct GuideGreeks;

#[cfg(doctest)]
#[doc = include_str!("../../docs/guide/instruments.md")]
pub struct GuideInstruments;

#[cfg(doctest)]
#[doc = include_str!("../../docs/guide/latency.md")]
pub struct GuideLatency;

#[cfg(doctest)]
#[doc = include_str!("../../docs/guide/logging.md")]
pub struct GuideLogging;

#[cfg(doctest)]
#[doc = include_str!("../../docs/guide/login.md")]
pub struct GuideLogin;

#[cfg(doctest)]
#[doc = include_str!("../../docs/guide/orders.md")]
pub struct GuideOrders;

#[cfg(doctest)]
#[doc = include_str!("../../docs/guide/reference.md")]
pub struct GuideReference;

#[cfg(doctest)]
#[doc = include_str!("../../docs/guide/sandbox.md")]
pub struct GuideSandbox;

#[cfg(doctest)]
#[doc = include_str!("../../docs/guide/streaming.md")]
pub struct GuideStreaming;

#[cfg(doctest)]
#[doc = include_str!("../../docs/guide/versioning.md")]
pub struct GuideVersioning;
