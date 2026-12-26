//! Why a connection ended.

use std::io;

use thiserror::Error;

use crate::{
	TransportError, VarInt,
	frame::{self, Close},
};

/// Reasons why a connection might be lost
#[derive(Debug, Error, Clone, PartialEq, Eq)]
#[non_exhaustive]
pub enum Error {
	/// The peer doesn't implement any supported version
	#[error("peer doesn't implement any supported version")]
	VersionMismatch,
	/// The peer violated the QUIC specification as understood by this implementation
	#[error(transparent)]
	TransportError(#[from] TransportError),
	/// The peer's QUIC stack aborted the connection automatically
	#[error("aborted by peer: {0}")]
	ConnectionClosed(frame::ConnectionClose),
	/// The peer closed the connection
	#[error("closed by peer: {0}")]
	ApplicationClosed(frame::ApplicationClose),
	/// The peer is unable to continue processing this connection, usually due to having restarted
	#[error("reset by peer")]
	Reset,
	/// Communication with the peer has lapsed for longer than the negotiated idle timeout
	///
	/// A reachable peer answers our PINGs, so this means the path or the peer went away. See also
	/// [`transport::Config::idle_timeout`](crate::transport::Config::idle_timeout) and [`Limits::ping_interval`](crate::Limits::ping_interval).
	#[error("timed out")]
	TimedOut,
	/// The handshake did not finish within [`transport::Config::handshake_timeout`](crate::transport::Config::handshake_timeout)
	#[error("handshake timed out")]
	HandshakeTimeout,
	/// The local application closed the connection
	#[error("closed locally: {reason} (code {code})")]
	LocallyClosed {
		/// The application error code the close sent
		code: VarInt,
		/// The reason the close sent
		reason: String,
	},
	/// The connection could not be created because not enough of the CID space is available
	///
	/// Try using longer connection IDs.
	#[error("CIDs exhausted")]
	CidsExhausted,
}

impl From<Close> for Error {
	fn from(x: Close) -> Self {
		match x {
			Close::Connection(reason) => Self::ConnectionClosed(reason),
			Close::Application(reason) => Self::ApplicationClosed(reason),
		}
	}
}

// For compatibility with API consumers
impl From<Error> for io::Error {
	fn from(x: Error) -> Self {
		use Error::*;
		let kind = match x {
			TimedOut | HandshakeTimeout => io::ErrorKind::TimedOut,
			Reset => io::ErrorKind::ConnectionReset,
			ApplicationClosed(_) | ConnectionClosed(_) => io::ErrorKind::ConnectionAborted,
			TransportError(_) | VersionMismatch | LocallyClosed { .. } | CidsExhausted => io::ErrorKind::Other,
		};
		Self::new(kind, x)
	}
}
