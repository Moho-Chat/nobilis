//! The one place nobilis names rustls's `ring` provider.
//!
//! rustls 0.23.49 deprecates `rustls::crypto::ring::default_provider` ("no support for post-quantum algorithms") and
//! `ClientConfig::builder`, which leans on a process default. The daemon is built on the ring provider on purpose (its
//! root store, its Tor and proxy transports and its pinning verifier were all written against it), and moving every TLS
//! user to another provider is a change of its own, so the deprecation is allowed here, once, instead of at fifty call
//! sites.

use std::sync::Arc;

use rustls::crypto::CryptoProvider;

/// The ring provider, as rustls's own `default_provider` makes it.
#[allow(deprecated)]
pub fn ring_provider() -> CryptoProvider {
    rustls::crypto::ring::default_provider()
}

/// The ring provider as an `Arc`, for `ClientConfig::builder_with_provider`.
pub fn ring_provider_arc() -> Arc<CryptoProvider> {
    Arc::new(ring_provider())
}

/// Makes ring the process-wide provider. A provider already installed is left as it is (that is not an error).
pub fn install_ring_default() {
    let _ = ring_provider().install_default();
}
