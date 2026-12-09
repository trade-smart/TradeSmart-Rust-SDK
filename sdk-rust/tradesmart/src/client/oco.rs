//! The OCO writes (contract §2.9). An OCO is a multi-day exit held on TradeSmart's server: a stop-loss and a target
//! order wait behind their own trigger values; when the last price reaches one, that order is sent and the other is
//! cancelled. A trigger already crossed when the OCO is placed may fire at once. The writes follow the GTT rules:
//! sent at most once, never retried, success only on the observed word with a non-blank `al_id`, `Invalid Oi` on a
//! modify or cancel `Error::OrderRejected`, anything ambiguous `Error::OrderStatusUnknown` (check `pending_gtts()`
//! before acting).

use super::AsyncTradeSmart;
use super::gtt::alert_write;
use super::params::{ModifyOcoParams, PlaceOcoParams};
use super::validation::{cancel_alert_payload, oco_payload};
use crate::error::Error;

impl AsyncTradeSmart {
    /// Places an OCO and returns its alert id (`al_id`). The stop-loss is always sent in the first slot and the target
    /// in the second. **A trigger already crossed may fire at once.** Sent at most once and never retried.
    ///
    /// # Errors
    ///
    /// `Error::RequestValidation` for invalid parameters, the side check included (nothing sent).
    /// `Error::OrderStatusUnknown` when the OCO may have been created (an ambiguous failure after sending, or a reply
    /// that is not exactly `OI created` with an alert id): check `pending_gtts()` before acting, never resend
    /// blindly. `Error::OrderRejected` for a refusal, and every error of a call (contract §4.1).
    pub async fn place_oco(&self, params: PlaceOcoParams) -> Result<String, Error> {
        let payload = oco_payload(self.client_id(), None, &params.0)?;
        self.call(alert_write("PlaceOCOOrder", payload)).await
    }

    /// Changes the OCO `alert_id` (the whole OCO is sent again) and returns the acknowledged alert id, as the server
    /// sent it.
    ///
    /// # Errors
    ///
    /// As [`AsyncTradeSmart::place_oco`]; a blank `alert_id` is `Error::RequestValidation`, and `Invalid Oi` (an
    /// alert that no longer exists) is `Error::OrderRejected`.
    pub async fn modify_oco(
        &self,
        alert_id: &str,
        params: ModifyOcoParams,
    ) -> Result<String, Error> {
        let payload = oco_payload(self.client_id(), Some(alert_id), &params.0)?;
        self.change_alert("ModifyOCOOrder", alert_id, payload).await
    }

    /// Cancels the OCO `alert_id` and returns the acknowledged alert id.
    ///
    /// # Errors
    ///
    /// As [`AsyncTradeSmart::modify_oco`]; a reply that is not exactly `OI deleted` with an alert id (the documented
    /// `Oi delete success` included) is `Error::OrderStatusUnknown`: check `pending_gtts()`.
    pub async fn cancel_oco(&self, alert_id: &str) -> Result<String, Error> {
        let payload = cancel_alert_payload(self.client_id(), alert_id)?;
        self.change_alert("CancelOCOOrder", alert_id, payload).await
    }
}
