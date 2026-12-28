/// Errors produced by the WebRTC <-> MoQ gateway.
#[derive(Debug, Clone, thiserror::Error)]
#[non_exhaustive]
pub enum Error {
	/// An SDP offer or answer failed to parse or was missing something required.
	#[error("invalid SDP: {0}")]
	InvalidSdp(String),

	/// The negotiated payload used a codec this gateway can't bridge to MoQ.
	#[error("unsupported codec: {0}")]
	UnsupportedCodec(String),

	/// ICE never connected before the establishment deadline, or before the DTLS
	/// handshake gave up waiting for it.
	#[error("ICE did not connect in time")]
	IceTimeout,

	/// A broadcast did not produce a catalog before the negotiation deadline.
	#[error("catalog did not arrive before the negotiation deadline")]
	CatalogTimeout,

	/// The catalog track closed before publishing its first snapshot.
	#[error("catalog closed before its first snapshot")]
	CatalogClosed,

	/// The catalog has no rendition this gateway can send over WebRTC.
	#[error("catalog has no WebRTC-compatible renditions")]
	NoRenditions,

	/// The WebRTC engine produced no SDP changes for an offer.
	#[error("no SDP changes to apply")]
	NoSdpChanges,

	/// I/O error on the media socket (bind, send, or receive).
	#[error("io error: {0}")]
	Io(#[source] std::sync::Arc<std::io::Error>),

	/// The request named a broadcast path that is not a valid [`moq_net::Path`].
	#[error("invalid path: {0}")]
	InvalidPath(#[from] moq_net::path::Error),

	/// Error from the underlying moq-net transport.
	#[error("moq error: {0}")]
	Moq(#[from] moq_net::Error),

	/// Error from the moq-mux import/export layer bridging RTP and MoQ.
	#[error("mux error: {0}")]
	Mux(#[from] moq_mux::Error),

	/// HTTP transport failed while dialing a WHIP or WHEP endpoint.
	///
	/// Opaque, so the HTTP client is not part of this crate's API.
	#[error("http error: {0}")]
	Http(std::sync::Arc<dyn std::error::Error + Send + Sync>),

	/// A WHIP or WHEP endpoint rejected the HTTP request.
	#[error("HTTP endpoint returned status {0}")]
	HttpStatus(u16),

	/// Error from the WebRTC engine (SDP negotiation, DTLS, media state).
	#[error("rtc error: {0}")]
	Rtc(String),

	/// A capped WHIP publisher sent media past its cap plus burst, ignoring the steering
	/// toward it. `cap` is the sustained rate it exceeded.
	#[error("media exceeded the {} bps cap plus burst", cap.as_bps())]
	RateLimited {
		/// The cap's sustained rate.
		cap: moq_net::bandwidth::Rate,
	},

	/// An internal video bridge could not be initialized.
	#[error("video bridge initialization failed")]
	BridgeFailed,

	/// A WHEP request's references resolve through an origin rooted elsewhere than its subscriber.
	#[error("the reference origin has another root than the subscriber")]
	ReferenceRoot,

	/// The server has no room for the session: it holds
	/// [`server::Config::max_sessions`](crate::server::Config::max_sessions), or a newer offer took
	/// the place of this one before its ICE connected. Try again later.
	#[error("the server has no room for the session")]
	SessionLimit,

	/// The dial policy refused the destination. Do not retry this URL.
	#[error("dial refused by policy")]
	DialRefused,

	/// A bearer token was empty, or held a character other than printable ASCII without spaces.
	#[error("invalid bearer token")]
	InvalidBearerToken,
}

impl From<std::io::Error> for Error {
	fn from(err: std::io::Error) -> Self {
		Self::Io(std::sync::Arc::new(err))
	}
}

#[cfg(feature = "client")]
impl Error {
	/// An HTTP failure, kept opaque so the HTTP client stays out of this crate's API.
	pub(crate) fn http(err: reqwest::Error) -> Self {
		use std::error::Error as _;
		let mut source = err.source();
		while let Some(cause) = source {
			if cause.downcast_ref::<crate::client::Refused>().is_some() {
				return Self::DialRefused;
			}
			if cause.downcast_ref::<crate::client::CrossOrigin>().is_some() {
				return Self::Http(std::sync::Arc::new(crate::client::CrossOrigin));
			}
			source = cause.source();
		}
		// reqwest prints the full URL in its error, and a dialed URL routinely
		// carries the auth token in its query, or userinfo.
		Self::Http(std::sync::Arc::new(err.without_url()))
	}
}

impl Error {
	pub(crate) fn rtc(err: impl std::fmt::Display) -> Self {
		Self::Rtc(err.to_string())
	}
}

/// Convenience alias for results from the WebRTC <-> MoQ gateway.
pub type Result<T> = std::result::Result<T, Error>;
