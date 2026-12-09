//! The rustls client configuration: the `ring` provider passed explicitly (never the process
//! default, and no global `CryptoProvider` is installed), TLS 1.2 and 1.3, trust from the operating system's store
//! through `rustls-platform-verifier` built with that same provider, and ALPN `http/1.1` only.

use std::sync::Arc;

use rustls::ClientConfig;
use rustls::crypto::CryptoProvider;
use rustls::pki_types::CertificateDer;
use rustls_platform_verifier::Verifier;

/// The `ring` crypto provider. rustls 0.23.48 marks `ring::default_provider` deprecated ("no support for
/// post-quantum algorithms": ring has no ML-KEM key exchange) and offers no other way to build it; the SDK chose
/// ring over `aws-lc-rs` (no CMake or NASM in any user's build), so the warning is allowed here, in one place.
#[allow(deprecated)]
pub(crate) fn ring_provider() -> Arc<CryptoProvider> {
    Arc::new(rustls::crypto::ring::default_provider())
}

/// The client configuration of one connector. `extra_roots` adds trusted certificates to the operating system's
/// store; only tests pass any (a loopback server's test certificate).
pub(crate) fn client_config(
    extra_roots: &[CertificateDer<'static>],
) -> Result<Arc<ClientConfig>, rustls::Error> {
    let provider = ring_provider();
    let verifier = if extra_roots.is_empty() {
        Verifier::new(provider.clone())?
    } else {
        Verifier::new_with_extra_roots(extra_roots.iter().cloned(), provider.clone())?
    };
    let mut config = ClientConfig::builder_with_provider(provider)
        .with_protocol_versions(&[&rustls::version::TLS13, &rustls::version::TLS12])?
        .dangerous()
        .with_custom_certificate_verifier(Arc::new(verifier))
        .with_no_client_auth();
    config.alpn_protocols = vec![b"http/1.1".to_vec()];
    Ok(Arc::new(config))
}
