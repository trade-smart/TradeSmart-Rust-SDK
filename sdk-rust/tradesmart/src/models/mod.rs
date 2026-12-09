//! Response models and wire enums (contract §7, `specifications/models.md`), generated from
//! `specifications/models.json` by `genmodels` (`cargo run -p genmodels` from `sdk-rust/`), with the shared parsing
//! engine in `support`.

// Generated files are formatted by the generator (prettyplease), not by rustfmt.
#[rustfmt::skip]
pub(crate) mod enums_gen;
#[rustfmt::skip]
pub(crate) mod models_gen;
mod oco_readers;
pub(crate) mod support;

pub use enums_gen::*;
pub use models_gen::*;
pub use oco_readers::OcoSide;

#[cfg(test)]
#[allow(
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::panic,
    clippy::indexing_slicing
)]
mod generate_tests;
#[cfg(test)]
#[allow(
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::panic,
    clippy::indexing_slicing
)]
pub(crate) mod tests;
