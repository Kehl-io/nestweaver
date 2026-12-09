#[cfg(feature = "acme")]
pub mod acme;
pub mod auth;
// nw-484: main-thread reload channel, off-write-gate artifact seeding, and
// bounded background auto-repair for the local embedding model cache.
// `pub(crate)` only — `server` is its sole external consumer (the
// `embed`/`plan_embed` RPC handlers and `run_server`).
mod embedding_repair;
// Compiled for tests on every platform so the gc plan is unit-testable off
// macOS; the launchctl-calling code paths are only exercised on a Mac.
#[cfg(any(target_os = "macos", test))]
pub mod launchd;
pub mod lifecycle;
pub mod safeguards;
pub mod server;
pub mod webhook;

pub use lifecycle::*;
pub use safeguards::*;
pub use server::*;

/// Keep the daemon's TLS and ACME listeners on the same ring provider.
#[allow(deprecated)] // rustls 0.23.48 deprecated ring because it lacks post-quantum algorithms.
fn ring_crypto_provider() -> rustls::crypto::CryptoProvider {
    rustls::crypto::ring::default_provider()
}
