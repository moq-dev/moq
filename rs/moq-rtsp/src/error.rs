//! Errors for the RTSP ingest.

/// Errors produced while pulling an RTSP session into a broadcast.
#[derive(Debug, Clone, thiserror::Error)]
#[non_exhaustive]
pub enum Error {
	/// Error from the moq-net transport, such as creating a track.
	#[error("moq: {0}")]
	Moq(#[from] moq_net::Error),

	/// Error from a moq-mux importer.
	#[error("mux: {0}")]
	Mux(#[from] moq_mux::Error),

	/// Error from the RTSP session: connecting, negotiating, or depacketizing.
	#[error("rtsp: {0}")]
	Rtsp(String),

	/// The URL is not one an RTSP session can dial.
	#[error("invalid RTSP URL: {0}")]
	InvalidUrl(String),

	/// The server refused access: the credentials are wrong or missing (401), or lack
	/// permission for the stream (403).
	#[error("RTSP server refused access: {0}")]
	Unauthorized(String),

	/// A request went unanswered, or the session sent no frame, for this long.
	#[error("RTSP session stalled for {0:?}")]
	Stalled(std::time::Duration),

	/// The session offers no stream the stack can publish.
	#[error("no H.264, H.265, or AAC stream in the session (found {0})")]
	NoSupportedStream(String),
}

impl Error {
	/// Whether redialing with the same URL cannot recover from this failure.
	pub fn is_final(&self) -> bool {
		match self {
			Self::InvalidUrl(_) | Self::Unauthorized(_) | Self::NoSupportedStream(_) => true,
			Self::Moq(_) | Self::Mux(_) | Self::Rtsp(_) | Self::Stalled(_) => false,
		}
	}
}

impl From<retina::Error> for Error {
	fn from(err: retina::Error) -> Self {
		match err.status_code() {
			Some(401 | 403) => Self::Unauthorized(err.to_string()),
			_ => Self::Rtsp(err.to_string()),
		}
	}
}

/// Result alias for the RTSP ingest.
pub type Result<T> = std::result::Result<T, Error>;

#[cfg(test)]
mod tests {
	use std::time::Duration;

	use super::Error;

	#[test]
	fn session_failure_finality() {
		assert!(Error::InvalidUrl("expected the rtsp scheme".into()).is_final());
		assert!(Error::Unauthorized("401".into()).is_final());
		assert!(Error::NoSupportedStream("audio/pcmu".into()).is_final());
		assert!(!Error::Rtsp("connection reset".into()).is_final());
		assert!(!Error::Stalled(Duration::from_secs(10)).is_final());
	}
}
