use std::sync::Arc;

use kixel_net::transport::CloseKind;
use kuic::{LimitsError, TransportErrorCode, connection::Error as ConnectionError};

/// Errors that can occur during QMux session and stream operations.
#[derive(Debug, thiserror::Error, Clone)]
#[non_exhaustive]
pub enum Error {
	/// The stream already finished or was reset.
	#[error("stream closed")]
	StreamClosed,

	/// The session ended with an application close: the peer's APPLICATION_CLOSE, or our
	/// own [`close`](kixel_net::transport::poll::Session::close).
	#[error("application closed: {code}: {reason}")]
	ApplicationClosed {
		/// Application-defined close code.
		code: u64,
		/// Explanation supplied by the application that closed the session.
		reason: String,
	},

	/// The peer sent a CONNECTION_CLOSE: it detected a protocol violation or transport
	/// error. Unlike [`ApplicationClosed`](Self::ApplicationClosed), it does *not* surface as
	/// an application close.
	#[error("connection reset: {code}: {reason}")]
	ConnectionReset {
		/// QUIC transport error code reported by the peer.
		code: u64,
		/// The peer's explanation of the transport error.
		reason: String,
	},

	/// The peer reset the stream with this code.
	///
	/// A lease that wanted more than the bytes left before the reset fails with this too, and a smaller one still takes them.
	#[error("stream reset: {0}")]
	StreamReset(u64),

	/// The peer asked us to stop sending on the stream with this code.
	#[error("stream stop: {0}")]
	StreamStop(u64),

	/// A record or frame exceeded its size limit.
	#[error("frame too large")]
	FrameTooLarge,

	/// The peer sent more than its flow control credit allowed.
	#[error("flow control error")]
	FlowControlError,

	/// A frame was malformed on the wire, QUIC's FRAME_ENCODING_ERROR.
	#[error("frame encoding error")]
	FrameEncoding,

	/// The peer broke a protocol rule, QUIC's PROTOCOL_VIOLATION.
	#[error("protocol violation")]
	ProtocolViolation,

	/// A transport parameter carried an illegal value, QUIC's TRANSPORT_PARAMETER_ERROR.
	#[error("transport parameter error")]
	TransportParameter,

	/// A [`Config`](crate::Config) value the session cannot run with.
	#[error("invalid config: {0}")]
	InvalidConfig(&'static str),

	/// The flow-control limits are ones a peer would refuse.
	#[error("invalid limits: {0}")]
	Limits(#[from] LimitsError),

	/// The peer opened more streams than it was allowed.
	#[error("stream limit exceeded")]
	StreamLimitExceeded,

	/// The transport ended without a close frame, or the session was dropped. A close
	/// frame ends it as [`ApplicationClosed`](Self::ApplicationClosed) or
	/// [`ConnectionReset`](Self::ConnectionReset) instead.
	#[error("connection lost")]
	Closed,

	/// The peer went silent for the idle timeout.
	#[error("idle timeout")]
	IdleTimeout,

	/// The handshake (TCP, TLS, WebSocket upgrade, and transport parameters) outlasted
	/// [`Config::handshake_timeout`](crate::Config::handshake_timeout).
	#[error("handshake timeout")]
	HandshakeTimeout,

	/// An application protocol name that is not an HTTP token, or an ALPN that names no
	/// QMux version.
	#[error("invalid protocol token: {0:?}")]
	InvalidProtocol(String),

	/// The TLS server name is not a valid DNS name or IP address.
	#[error("invalid server name")]
	InvalidServerName,

	/// The server rejected the handshake with a non-success HTTP status.
	///
	/// Surfaced from the WebSocket upgrade response so callers can distinguish
	/// terminal failures (e.g. 401/403 auth rejections) from transient I/O
	/// errors worth retrying.
	#[error("http error status: {0}")]
	Http(u16),

	// Foreign error sources aren't `Clone`, but `Error` must be (the session
	// fans one terminal error out to every waiter). `Arc` bridges the two while
	// keeping the original error, source chain and all, instead of a string.
	/// The transport's I/O failed.
	#[error(transparent)]
	Io(Arc<std::io::Error>),

	/// The WebSocket failed.
	#[error(transparent)]
	WebSocket(WebSocketError),

	/// Datagrams are disabled on this session, or the peer does not accept them.
	#[error("datagrams not supported")]
	DatagramsUnsupported,

	/// The datagram exceeds [`max_datagram_size`](kixel_net::transport::poll::Session::max_datagram_size).
	#[error("datagram too large")]
	DatagramTooLarge,

	/// Incomplete messages filled the receive window and this stream ranked lowest, so its
	/// buffered bytes were discarded to free it.
	#[error("evicted")]
	Evicted,

	/// The receive window is below the given floor,
	/// [`MIN_RECEIVE_WINDOW`](kixel_net::transport::MIN_RECEIVE_WINDOW).
	#[error("receive_window must be at least {0} bytes to fit the largest message")]
	ReceiveWindowTooSmall(u64),

	/// A lease wanted more than the receive window can ever hold.
	#[error("lease exceeds the receive window")]
	LeaseTooLarge,
}

impl Error {
	/// The terminal error for a connection that ended for `reason`
	// scan:allow(error-branch, wire): maps errors to close codes and transport kinds
	pub(crate) fn lost(reason: ConnectionError) -> Self {
		match reason {
			ConnectionError::ApplicationClosed(close) => Self::ApplicationClosed {
				code: close.error_code.into_inner(),
				reason: close.reason,
			},
			ConnectionError::LocallyClosed { code, reason } => Self::ApplicationClosed {
				code: code.into_inner(),
				reason,
			},
			ConnectionError::ConnectionClosed(close) => Self::ConnectionReset {
				code: close.error_code.into(),
				reason: close.reason,
			},
			ConnectionError::TransportError(err) => match err.code {
				TransportErrorCode::FLOW_CONTROL_ERROR | TransportErrorCode::FINAL_SIZE_ERROR => Self::FlowControlError,
				TransportErrorCode::FRAME_ENCODING_ERROR => Self::FrameEncoding,
				TransportErrorCode::TRANSPORT_PARAMETER_ERROR => Self::TransportParameter,
				TransportErrorCode::STREAM_LIMIT_ERROR => Self::StreamLimitExceeded,
				_ => Self::ProtocolViolation,
			},
			ConnectionError::TimedOut => Self::IdleTimeout,
			ConnectionError::HandshakeTimeout => Self::HandshakeTimeout,
			_ => Self::Closed,
		}
	}
}

impl Error {
	/// The CONNECTION_CLOSE code a peer earns by causing this error, or `None` when the session
	/// just resets.
	// scan:allow(error-branch, wire): maps errors to close codes and transport kinds
	pub(crate) fn close_code(&self) -> Option<TransportErrorCode> {
		match self {
			Self::FrameTooLarge | Self::FrameEncoding => Some(TransportErrorCode::FRAME_ENCODING_ERROR),
			Self::FlowControlError => Some(TransportErrorCode::FLOW_CONTROL_ERROR),
			Self::ProtocolViolation => Some(TransportErrorCode::PROTOCOL_VIOLATION),
			_ => None,
		}
	}
}

// Hand-written rather than `#[from]`: thiserror's `#[from]` would generate
// `From<Arc<std::io::Error>>`, but `?` call sites yield a bare `std::io::Error`.
impl From<std::io::Error> for Error {
	fn from(err: std::io::Error) -> Self {
		Self::Io(Arc::new(err))
	}
}

/// A WebSocket failure, opaque so the WebSocket implementation is not part of this API.
#[derive(Clone, Debug)]
pub struct WebSocketError(Arc<dyn std::error::Error + Send + Sync>);

impl WebSocketError {
	/// Wrap a WebSocket adapter's error, preserving its message and source chain.
	pub fn new(err: impl std::error::Error + Send + Sync + 'static) -> Self {
		Self(Arc::new(err))
	}
}

impl std::fmt::Display for WebSocketError {
	fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
		self.0.fmt(f)
	}
}

impl std::error::Error for WebSocketError {
	fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
		self.0.source()
	}
}

#[cfg(feature = "native")]
impl Error {
	/// Classify a WebSocket failure.
	// scan:allow(error-branch, wire): maps errors to close codes and transport kinds
	pub(crate) fn websocket(err: tokio_tungstenite::tungstenite::Error) -> Self {
		// A non-101 upgrade response carries the HTTP status; surface it as a
		// distinct, transport-agnostic variant so callers can act on terminal
		// rejections (e.g. auth) without downcasting tungstenite.
		if let tokio_tungstenite::tungstenite::Error::Http(response) = &err {
			return Self::Http(response.status().as_u16());
		}
		Self::WebSocket(WebSocketError::new(err))
	}
}

impl kixel_net::transport::Error for Error {
	// scan:allow(error-branch, wire): maps errors to close codes and transport kinds
	fn close_kind(&self) -> CloseKind {
		match self {
			Self::IdleTimeout => CloseKind::IdleTimeout,
			Self::Closed => CloseKind::Closed,
			Self::Evicted => CloseKind::Evicted,
			_ => CloseKind::Transport,
		}
	}

	fn session_error(&self) -> Option<(u32, String)> {
		// scan:allow(error-branch, wire): maps errors to close codes and transport kinds
		match self {
			Self::ApplicationClosed { code, reason } => Some(((*code).try_into().ok()?, reason.clone())),
			_ => None,
		}
	}

	// scan:allow(error-branch, wire): maps errors to close codes and transport kinds
	fn stream_error(&self) -> Option<u32> {
		match self {
			Self::StreamReset(code) | Self::StreamStop(code) => (*code).try_into().ok(),
			_ => None,
		}
	}
}

#[cfg(test)]
mod test;
