//! The GTT writes (contract §2.8). A GTT is an alert held on TradeSmart's server: when the value its alert type
//! watches crosses the trigger value, the server sends the order to the exchange; a GTT whose condition is already
//! true fires at once. The writes are sent at most once and never retried; success is only the observed word with a
//! non-blank `al_id` (contract §4.2.1), `Invalid Oi` on a modify or cancel is `Error::OrderRejected`, and anything
//! ambiguous is `Error::OrderStatusUnknown` (check `pending_gtts()` before acting, never resend).

use super::AsyncTradeSmart;
use super::engine::{CallSpec, Reply};
use super::orders::write_spec;
use super::params::{ModifyGttParams, PlaceGttParams};
use super::validation::{cancel_alert_payload, gtt_payload};
use crate::core::fields::py_strip;
use crate::core::success_words::ALERT_ID_FIELD;
use crate::error::Error;
use crate::log::{SafeText, ts_debug};
use crate::payload::Payload;
use crate::raw::RawValue;

/// The call of a GTT or OCO write whose result is the acknowledged alert id, as received.
pub(super) fn alert_write(endpoint: &str, payload: Payload) -> CallSpec<'static, String> {
    write_spec(endpoint, payload, |reply: Reply<'_>| {
        if let Some(RawValue::Object(o)) = &reply.value {
            if let Some(RawValue::String(id)) = o.get(ALERT_ID_FIELD) {
                if !py_strip(id).is_empty() {
                    return Ok(id.clone());
                }
            }
        }
        // Not reached: the classification accepts the success word only with a non-blank al_id.
        Err(reply.unreadable("the acknowledgement carried no alert id"))
    })
}

impl AsyncTradeSmart {
    /// Runs a modify or cancel of `alert_id` and returns the acknowledged alert id as the server sent it; when it
    /// differs from `alert_id`, one DEBUG line on `tradesmart` says so, without the ids.
    pub(super) async fn change_alert(
        &self,
        endpoint: &str,
        alert_id: &str,
        payload: Payload,
    ) -> Result<String, Error> {
        let id = self.call(alert_write(endpoint, payload)).await?;
        if id != alert_id {
            ts_debug!(
                T_ROOT,
                SafeText::owned(format!(
                    "{endpoint}: the acknowledged alert id differs from the one sent"
                ))
            );
        }
        Ok(id)
    }

    /// Places a GTT and returns its alert id (`al_id`). **A GTT whose condition is already true fires at once**,
    /// placing a real order. Sent at most once and never retried.
    ///
    /// # Errors
    ///
    /// `Error::RequestValidation` for invalid parameters (nothing sent). `Error::OrderStatusUnknown` when the GTT
    /// may have been created (an ambiguous failure after sending, or a reply that is not exactly `Oi created` with an
    /// alert id): look it up by its tag in `pending_gtts()` before acting, never resend blindly.
    /// `Error::OrderRejected` for a refusal, and every error of a call (contract §4.1).
    pub async fn place_gtt(&self, params: PlaceGttParams) -> Result<String, Error> {
        let payload = gtt_payload(self.client_id(), None, &params.0)?;
        self.call(alert_write("PlaceGTTOrder", payload)).await
    }

    /// Changes the GTT `alert_id` (every field is sent again) and returns the acknowledged alert id, as the server
    /// sent it. A modify that makes the condition true fires the GTT at once.
    ///
    /// # Errors
    ///
    /// As [`AsyncTradeSmart::place_gtt`]; a blank `alert_id` is `Error::RequestValidation`, and `Invalid Oi` (an
    /// alert that no longer exists) is `Error::OrderRejected`.
    pub async fn modify_gtt(
        &self,
        alert_id: &str,
        params: ModifyGttParams,
    ) -> Result<String, Error> {
        let payload = gtt_payload(self.client_id(), Some(alert_id), &params.0)?;
        self.change_alert("ModifyGTTOrder", alert_id, payload).await
    }

    /// Cancels the GTT `alert_id` (one that has not triggered) and returns the acknowledged alert id.
    ///
    /// # Errors
    ///
    /// As [`AsyncTradeSmart::modify_gtt`]; a reply that is not exactly `OI deleted` with an alert id (the documented
    /// `Oi delete success` included) is `Error::OrderStatusUnknown`: check `pending_gtts()`.
    pub async fn cancel_gtt(&self, alert_id: &str) -> Result<String, Error> {
        let payload = cancel_alert_payload(self.client_id(), alert_id)?;
        self.change_alert("CancelGTTOrder", alert_id, payload).await
    }
}
