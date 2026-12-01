use thiserror::Error;

use crate::LimitsError;

pub mod client;
pub(crate) mod endpoint;
pub mod server;
pub mod transport;

/// Errors in the configuration of an endpoint or a connection
#[derive(Debug, Error, Clone, PartialEq, Eq)]
#[non_exhaustive]
pub enum ConfigError {
	/// The flow-control limits are ones a peer would refuse
	#[error("invalid limits: {0}")]
	Limits(#[from] LimitsError),
	/// The idle timeout is under a millisecond, or does not fit a QUIC varint in milliseconds
	#[error("idle timeout out of range")]
	IdleTimeout,
	/// The PING interval is zero
	#[error("zero ping interval")]
	PingInterval,
	/// An MTU is outside 1200 to 65527 bytes, or MTU discovery's minimum change is zero
	#[error("mtu out of range")]
	Mtu,
	/// The maximum UDP payload size is outside 1200 to 65527 bytes
	#[error("max UDP payload size out of range")]
	MaxUdpPayloadSize,
	/// [`max_paths`](transport::Config::max_paths) is set, but the endpoint issues empty
	/// connection IDs or its TLS provider cannot protect packets per path (RFC 10069 section 2)
	#[error("multipath needs non-empty connection IDs and a TLS provider with per-path packet protection")]
	Multipath,
	/// The crypto provider lacks a cipher suite the endpoint needs
	#[error("the crypto provider lacks {0:?}")]
	MissingSuite(rustls::CipherSuite),
	/// The endpoint's crypto provider is not the one its server config's TLS runs on
	///
	/// Compared by handle: build both from the same `Arc`.
	#[error("the server config's crypto provider is not the endpoint's")]
	ProviderMismatch,
}
