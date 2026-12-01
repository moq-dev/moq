//! Cryptography the MoQ crates share: the provider and the DIT guard.
//!
//! [`provider`] picks the rustls provider the native transports run on: the process default,
//! installing rind's when none is, with QUIC packet keys that also seal per path as multipath QUIC
//! needs. [`cpu`] re-exports rind's DIT guard.
//!
//! Both are off by default: `provider` gates the rustls provider and enables `cpu`, which needs
//! only rind.

#![warn(missing_docs)]

#[cfg(feature = "cpu")]
pub mod cpu;
#[cfg(feature = "provider")]
mod multipath;
#[cfg(feature = "provider")]
pub mod provider;
