//! The options of [`AsyncTradeSmart::option_greeks`](crate::AsyncTradeSmart::option_greeks).

use crate::price::Price;

/// The optional inputs of [`AsyncTradeSmart::option_greeks`](crate::AsyncTradeSmart::option_greeks) (and of the
/// blocking [`TradeSmart::option_greeks`](crate::TradeSmart::option_greeks)); the default is every default. Nothing
/// is read or requested before they are checked, in this order: the rate and the dividend yield, the prices, the
/// expiry time.
///
/// A price is used as the `f64` of its decimal text: text outside the decimal grammar is refused with an
/// [`Error::Value`](crate::Error::Value) naming the parameter (`option_price`, `underlying_price`, `spot_price`), never
/// the text; a NaN or infinite [`Price::from_f64`], or decimal text beyond `f64`'s range, counts as no price (the
/// result's status is then `no_price`).
///
/// ```
/// use tradesmart::{OptionGreeksOptions, Price};
///
/// let options = OptionGreeksOptions::default()
///     .rate(0.07)
///     .dividend_yield(0.012)
///     .option_price(Price::text("85.50"))
///     .expiry_time("15:30");
/// # let _ = options;
/// ```
#[non_exhaustive]
#[derive(Debug, Clone, Default)]
pub struct OptionGreeksOptions {
    /// The annual risk-free rate, continuously compounded (0.065 is 6.5 %); `None` is
    /// [`DEFAULT_RATE`](crate::greeks::DEFAULT_RATE). NaN or an infinity is refused. A float on purpose: an input of
    /// the Greeks, not a price.
    pub rate: Option<f64>,
    /// The continuous annual dividend yield (for a currency option, the foreign interest rate); `None` is
    /// [`DEFAULT_DIVIDEND_YIELD`](crate::greeks::DEFAULT_DIVIDEND_YIELD). Black-Scholes-Merton uses it on the spot, and
    /// Black-76 to carry a future of another expiry to the option's expiry. NaN or an infinity is refused. A float on
    /// purpose, as `rate`.
    pub dividend_yield: Option<f64>,
    /// The option's traded price; `None` quotes the option (unless it has expired).
    pub option_price: Option<Price>,
    /// The future's price for Black-76; `None` selects the underlying future from the script master and quotes it.
    pub underlying_price: Option<Price>,
    /// The spot price: given, the model is Black-Scholes-Merton and no future is quoted. Giving both `spot_price` and
    /// `underlying_price` is refused.
    pub spot_price: Option<Price>,
    /// The expiry's time of day in IST, `HH:MM` or `HH:MM:SS` (24-hour, two digits each); `None` is the exchange's close
    /// (NFO and BFO 15:30, CDS and BCD 12:30, MCX 23:30). Other text, a blank one included, is refused.
    pub expiry_time: Option<String>,
}

impl OptionGreeksOptions {
    /// Sets [`OptionGreeksOptions::rate`].
    #[must_use]
    pub fn rate(mut self, rate: f64) -> Self {
        self.rate = Some(rate);
        self
    }

    /// Sets [`OptionGreeksOptions::dividend_yield`].
    #[must_use]
    pub fn dividend_yield(mut self, dividend_yield: f64) -> Self {
        self.dividend_yield = Some(dividend_yield);
        self
    }

    /// Sets [`OptionGreeksOptions::option_price`].
    #[must_use]
    pub fn option_price(mut self, price: impl Into<Price>) -> Self {
        self.option_price = Some(price.into());
        self
    }

    /// Sets [`OptionGreeksOptions::underlying_price`].
    #[must_use]
    pub fn underlying_price(mut self, price: impl Into<Price>) -> Self {
        self.underlying_price = Some(price.into());
        self
    }

    /// Sets [`OptionGreeksOptions::spot_price`].
    #[must_use]
    pub fn spot_price(mut self, price: impl Into<Price>) -> Self {
        self.spot_price = Some(price.into());
        self
    }

    /// Sets [`OptionGreeksOptions::expiry_time`].
    #[must_use]
    pub fn expiry_time(mut self, time: impl Into<String>) -> Self {
        self.expiry_time = Some(time.into());
        self
    }
}
