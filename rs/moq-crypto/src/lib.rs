//! Cryptography the MoQ crates share: the provider, the DIT guard, and TLS configs.
//!
//! [`provider`] picks the rustls provider the native transports run on: the process default,
//! installing rind's when none is. [`cpu`] re-exports rind's DIT guard. [`tls`] builds the
//! rustls client and server configs the transports use, with no QUIC stack or async runtime.
//!
//! All are off by default: `provider` gates the rustls provider and enables `cpu`, which needs
//! only rind; `tls` enables `provider`; and `watch` reloads TLS files when they change.

#![warn(missing_docs)]

#[cfg(feature = "tls")]
pub mod cli;
#[cfg(feature = "cpu")]
pub mod cpu;
#[cfg(feature = "provider")]
pub mod provider;
#[cfg(feature = "tls")]
pub mod tls;
