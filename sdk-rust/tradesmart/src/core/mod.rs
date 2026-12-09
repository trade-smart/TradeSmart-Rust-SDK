//! The sans-IO core: plain functions with no I/O, shared by both clients.

pub(crate) mod classify;
pub(crate) mod decimal;
pub(crate) mod fields;
pub(crate) mod jdata;
pub(crate) mod json;
pub(crate) mod rate_limit;
pub(crate) mod redact;
pub(crate) mod rejection;
pub(crate) mod request_names;
pub(crate) mod retry;
pub(crate) mod slice_plan;
pub(crate) mod success_words;
