//! The HTTP/1.1 connection layer: an own connection pool over hyper's client connections, the TCP and
//! TLS connector with the environment's HTTPS proxy, the rustls client configuration, and the transport the client
//! sends through, with its failure mapping.

pub(crate) mod connect;
pub(crate) mod failure;
pub(crate) mod pool;
pub(crate) mod proxy;
mod tls;
pub(crate) mod transport;

#[cfg(test)]
mod resend_tests;
#[cfg(test)]
mod transport_tests;
