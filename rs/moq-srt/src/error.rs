//! Errors for the SRT ingest gateway.

use std::sync::Arc;

/// Errors produced while ingesting SRT into MoQ.
#[derive(Debug, Clone, thiserror::Error)]
#[non_exhaustive]
pub enum Error {
	/// Error from the underlying moq-net transport (e.g. publishing into the origin).
	#[error("moq: {0}")]
	Moq(#[from] moq_net::Error),

	/// Error from the moq-mux muxer/demuxer (TS demux on ingest, TS mux on egress).
	#[error("mux: {0}")]
	Mux(#[from] moq_mux::Error),

	/// I/O error from the SRT listener or socket.
	#[error("io: {0}")]
	Io(Arc<std::io::Error>),

	/// The remote resource contains delimiters reserved by the SRT stream-id syntax, or makes a
	/// stream id longer than SRT's 512 bytes.
	#[error("invalid SRT resource: {0}")]
	InvalidResource(String),

	/// A passphrase of this many bytes, outside the 10 to 79 SRT takes.
	#[error("an SRT passphrase is 10 to 79 bytes, not {0}")]
	InvalidPassphrase(usize),

	/// The caller encrypts, but was accepted without a passphrase, so it was refused.
	#[deprecated(
		note = "never returned: the listener refuses a mismatched caller during the handshake, and accept fails with `Error::Io`"
	)]
	#[error("the SRT caller encrypts, but no passphrase was given")]
	Encrypted,
}

impl From<std::io::Error> for Error {
	fn from(err: std::io::Error) -> Self {
		Error::Io(Arc::new(err))
	}
}

/// Result alias for the SRT ingest gateway.
pub type Result<T> = std::result::Result<T, Error>;
