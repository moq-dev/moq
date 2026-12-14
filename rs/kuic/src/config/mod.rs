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
	/// The maximum UDP payload size is outside 1200 to 65527 bytes
	#[error("max UDP payload size out of range")]
	MaxUdpPayloadSize,
	/// A path limit is set where multipath cannot run ([RFC 10069] section 2): the endpoint issues
	/// empty connection IDs, its TLS provider cannot protect packets per path, or a client also
	/// asks for receive timestamps, which its ClientHello would send before it knows whether the
	/// server takes multipath
	///
	/// [RFC 10069]: https://www.rfc-editor.org/rfc/rfc10069
	#[error(
		"multipath needs non-empty connection IDs, a TLS provider with per-path packet protection, and on a client no receive timestamps"
	)]
	Multipath,
	/// The crypto provider lacks a cipher suite the endpoint needs
	#[error("the crypto provider lacks {0:?}")]
	MissingSuite(rustls::CipherSuite),
	/// The endpoint's crypto provider is not the one its server config's TLS runs on
	///
	/// Compared by handle: build both from the same `Arc`.
	#[error("the server config's crypto provider is not the endpoint's")]
	ProviderMismatch,
	/// The maximum ACK delay is under a millisecond, or 2^14 milliseconds or more (RFC 9000
	/// section 18.2)
	#[error("max ACK delay out of range")]
	MaxAckDelay,
}
