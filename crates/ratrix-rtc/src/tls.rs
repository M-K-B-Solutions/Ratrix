//! Ensures `rustls` installs a single unambiguous `CryptoProvider` (`aws_lc_rs`) before any
//! `matrix-sdk`, `reqwest`, or `livekit` TLS handshake runs (Guard 2).

use std::sync::Once;

static RUSTLS_INIT: Once = Once::new();

/// Installs `rustls::crypto::aws_lc_rs::default_provider()` if no default provider is set yet.
///
/// Both `aws-lc-rs` (via `matrix-sdk`) and `ring` (transitive crates) can appear in `Cargo.lock`
/// under `rustls 0.23`; calling this once prevents runtime panics in `rustls::ClientConfig::builder()`.
pub fn ensure_rustls_crypto_provider() {
    RUSTLS_INIT.call_once(|| {
        if rustls::crypto::CryptoProvider::get_default().is_none() {
            let _ = rustls::crypto::aws_lc_rs::default_provider().install_default();
        }
    });
}
