//! Errors for the RTMP ingest gateway.

use std::sync::Arc;

/// Errors produced while ingesting RTMP into MoQ.
#[derive(Debug, Clone, thiserror::Error)]
#[non_exhaustive]
pub enum Error {
	/// Error from the underlying moq-net transport (e.g. publishing into the origin).
	#[error("moq: {0}")]
	Moq(#[from] moq_net::Error),

	/// Muxing or demuxing FLV failed.
	#[error("mux: {0}")]
	Mux(#[from] moq_mux::Error),

	/// I/O error from the RTMP listener or a connection.
	#[error("io: {0}")]
	Io(Arc<std::io::Error>),

	/// The RTMP handshake or session state machine failed.
	#[error("rtmp session: {0}")]
	Session(String),

	/// The RTMP peer cannot receive the broadcast's codecs.
	#[error("unsupported: {0}")]
	Unsupported(String),

	/// The dial policy refused the destination. Do not retry this URL.
	#[error("dial refused by policy")]
	DialRefused,
}

impl From<std::io::Error> for Error {
	fn from(err: std::io::Error) -> Self {
		Error::Io(Arc::new(err))
	}
}

impl Error {
	/// An RTMP connection or call on it that failed.
	pub(crate) fn rtmp(err: kodecs_rtmp::Error) -> Self {
		Error::Session(err.to_string())
	}

	/// A session failure, from the internal error that describes it.
	pub(crate) fn session(err: anyhow::Error) -> Self {
		Error::Session(err.to_string())
	}
}

/// Result alias for the RTMP ingest gateway.
pub type Result<T> = std::result::Result<T, Error>;
