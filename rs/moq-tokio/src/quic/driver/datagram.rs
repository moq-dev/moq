//! Errors from sending a datagram.

use std::io;

use thiserror::Error;

use crate::quic::driver::connection::Error as ConnectionError;

/// Why a datagram could not be sent
#[derive(Debug, Error, Clone, PartialEq, Eq)]
#[non_exhaustive]
pub enum Error {
	/// The datagram is larger than the connection can send
	#[error("datagram too large")]
	TooLarge,
	/// Datagrams are disabled locally or unsupported by the peer
	#[error("datagrams unsupported")]
	Unsupported,
	/// The connection was lost
	#[error("connection lost: {0}")]
	Connection(#[from] ConnectionError),
}

impl From<Error> for io::Error {
	fn from(x: Error) -> Self {
		let kind = match x {
			Error::TooLarge => io::ErrorKind::InvalidInput,
			Error::Unsupported => io::ErrorKind::Unsupported,
			Error::Connection(_) => io::ErrorKind::NotConnected,
		};
		Self::new(kind, x)
	}
}
