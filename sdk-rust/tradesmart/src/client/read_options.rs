//! The options of the read methods that have optional parameters.

use crate::models::Product;
use crate::time_input::TimeInput;

/// The options of [`AsyncTradeSmart::holdings`](crate::AsyncTradeSmart::holdings).
///
/// ```
/// use tradesmart::{HoldingsOptions, Product};
///
/// let options = HoldingsOptions::default().product(Product::Nrml);
/// # let _ = options;
/// ```
#[non_exhaustive]
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct HoldingsOptions {
    /// The product whose holdings are read; `None` (the default) is `Product::Cnc`. A value that is not a member
    /// (`Product::Unknown`) is refused when the call is made (`RequestValidation` on field `prd`).
    pub product: Option<Product>,
}

impl HoldingsOptions {
    /// Sets [`HoldingsOptions::product`].
    #[must_use]
    pub fn product(mut self, product: Product) -> Self {
        self.product = Some(product);
        self
    }
}

/// The options of [`AsyncTradeSmart::historical_data`](crate::AsyncTradeSmart::historical_data): the time range and
/// the candle interval. Each one left unset is left out of the request.
///
/// ```
/// use tradesmart::{HistoricalDataOptions, TimeInput};
///
/// let options = HistoricalDataOptions::default()
///     .from(TimeInput::text("2026-11-10"))
///     .interval(5);
/// # let _ = options;
/// ```
#[non_exhaustive]
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct HistoricalDataOptions {
    /// The start of the range (wire `st`).
    pub from: Option<TimeInput>,
    /// The end of the range (wire `et`).
    pub to: Option<TimeInput>,
    /// The candle interval in minutes (wire `intrv`): 1, 3, 5, 10, 15, 30, 60, 120 or 240; anything else is
    /// refused when the call is made.
    pub interval: Option<u32>,
}

impl HistoricalDataOptions {
    /// Sets [`HistoricalDataOptions::from`].
    #[must_use]
    pub fn from(mut self, from: impl Into<TimeInput>) -> Self {
        self.from = Some(from.into());
        self
    }

    /// Sets [`HistoricalDataOptions::to`].
    #[must_use]
    pub fn to(mut self, to: impl Into<TimeInput>) -> Self {
        self.to = Some(to.into());
        self
    }

    /// Sets [`HistoricalDataOptions::interval`].
    #[must_use]
    pub fn interval(mut self, minutes: u32) -> Self {
        self.interval = Some(minutes);
        self
    }
}
