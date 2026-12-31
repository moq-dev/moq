//! Errors returned across the UniFFI boundary.
//!
//! Protocol failures carry the peer's session or stream code verbatim. Transport and
//! internal failures stay in their own variants, so a binding can tell a wire code from
//! a local mistake.

use std::fmt;

/// Which registry a protocol code belongs to. Session and stream codes are disjoint, so
/// the same integer is a different failure in each.
#[derive(Debug, Clone, Copy, PartialEq, Eq, uniffi::Enum)]
pub enum MoqErrorScope {
	/// A session close code.
	Session,
	/// A stream reset or stop code.
	Stream,
}

/// A recognized protocol kind, or [`Self::App`] / [`Self::Unknown`] when the code is not
/// one of the named ones. Pair with [`MoqErrorScope`]: `Cancel` is 0 on a session and 1
/// on a stream.
#[derive(Debug, Clone, Copy, PartialEq, Eq, uniffi::Enum)]
pub enum MoqProtocolKind {
	/// Ending normally, with no error. Session 0, stream 1.
	Cancel,
	/// Something went wrong that isn't worth a dedicated code. Session 1, stream 0.
	Internal,
	/// The peer's token does not grant the requested path or operation. Session 2, stream 0x3B.
	Unauthorized,
	/// The peer broke a protocol rule; the session is unusable.
	ProtocolViolation,
	/// The peer did not close within the GOAWAY drain deadline.
	GoawayTimeout,
	/// A control message took too long.
	Timeout,
	/// No version could be negotiated.
	Version,
	/// The content missed its delivery deadline.
	DeliveryTimeout,
	/// The session is going away (a GOAWAY was received).
	GoingAway,
	/// The reader fell too far behind and content was dropped to catch up.
	TooFarBehind,
	/// The track's content could not be parsed.
	MalformedTrack,
	/// The requested broadcast or track does not exist at the peer.
	NotFound,
	/// The broadcast is neither announced nor served, so there is no route to it.
	Unroutable,
	/// The group was superseded by a newer group and dropped.
	Old,
	/// The group was dropped under memory pressure.
	Evicted,
	/// A frame's payload length disagreed with its declared size.
	WrongSize,
	/// A frame declared a payload larger than the receiver accepts.
	FrameTooLarge,
	/// A frame's timestamp doesn't match its track's negotiated timescale.
	TimestampMismatch,
	/// An application-chosen code, offset into the 64+ range on the wire.
	App,
	/// A code moq-lite does not name, such as one only moq-transport defines;
	/// [`MoqProtocolError::code`] is the value.
	Unknown,
	/// The session exceeded its announcement or subscription cap.
	TooManyRequests,
	/// The authorization token expired and can be refreshed. Session 0x18.
	Expired,
	/// The peer could not parse an authorization token.
	MalformedAuthToken,
	/// The peer cannot support the requested feature, token, or grant. Session 0x30 or
	/// stream 0x30.
	Unsupported,
	/// A control request took too long to be answered. Stream only; the session
	/// counterpart is [`Self::Timeout`].
	ControlTimeout,
	/// A peer aborted a group it could not make room for.
	GroupTooLarge,
	/// The publisher declared that no group will ever exist at these starts.
	Skip,
}

/// A protocol failure a peer sent (or this side will send): scope, verbatim code, kind,
/// and a diagnostic message.
#[derive(Debug, Clone, PartialEq, Eq, uniffi::Record)]
pub struct MoqProtocolError {
	/// Whether this code is from the session or stream registry.
	pub scope: MoqErrorScope,
	/// The integer on the wire, kept verbatim. Do not re-derive this from [`Self::kind`]:
	/// App and Unknown each cover many codes, and the same kind is a different integer in each scope.
	pub code: u32,
	/// The known kind when the code is recognized, otherwise [`MoqProtocolKind::App`] or
	/// [`MoqProtocolKind::Unknown`].
	pub kind: MoqProtocolKind,
	/// Human-readable reason, for logs. Do not parse this.
	pub message: String,
}

impl fmt::Display for MoqProtocolError {
	fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
		f.write_str(&self.message)
	}
}

impl MoqProtocolError {
	/// Build from a received or to-be-sent session error, carrying its code verbatim.
	pub(crate) fn from_session(err: &moq_net::SessionError) -> Self {
		Self {
			scope: MoqErrorScope::Session,
			code: err.to_code(),
			kind: session_kind(err),
			message: err.to_string(),
		}
	}

	/// Build from a received or to-be-sent stream error, carrying its code verbatim.
	pub(crate) fn from_stream(err: &moq_net::StreamError) -> Self {
		Self {
			scope: MoqErrorScope::Stream,
			code: err.to_code(),
			kind: stream_kind(err),
			message: err.to_string(),
		}
	}
}

// scan:allow(error-branch, edge): maps errors to the bindings' errors
fn session_kind(err: &moq_net::SessionError) -> MoqProtocolKind {
	match err {
		moq_net::SessionError::Cancel => MoqProtocolKind::Cancel,
		moq_net::SessionError::Internal => MoqProtocolKind::Internal,
		moq_net::SessionError::Unauthorized => MoqProtocolKind::Unauthorized,
		moq_net::SessionError::Expired => MoqProtocolKind::Expired,
		moq_net::SessionError::ProtocolViolation => MoqProtocolKind::ProtocolViolation,
		moq_net::SessionError::GoawayTimeout => MoqProtocolKind::GoawayTimeout,
		moq_net::SessionError::Timeout => MoqProtocolKind::Timeout,
		moq_net::SessionError::Version => MoqProtocolKind::Version,
		moq_net::SessionError::TooManyRequests => MoqProtocolKind::TooManyRequests,
		moq_net::SessionError::MalformedAuthToken => MoqProtocolKind::MalformedAuthToken,
		moq_net::SessionError::Unsupported => MoqProtocolKind::Unsupported,
		moq_net::SessionError::App(_) => MoqProtocolKind::App,
		moq_net::SessionError::Unknown(_) => MoqProtocolKind::Unknown,
		_ => MoqProtocolKind::Unknown,
	}
}

// scan:allow(error-branch, edge): maps errors to the bindings' errors
fn stream_kind(err: &moq_net::StreamError) -> MoqProtocolKind {
	match err {
		moq_net::StreamError::Internal => MoqProtocolKind::Internal,
		moq_net::StreamError::Cancel => MoqProtocolKind::Cancel,
		moq_net::StreamError::DeliveryTimeout => MoqProtocolKind::DeliveryTimeout,
		moq_net::StreamError::NotSupported => MoqProtocolKind::Unsupported,
		moq_net::StreamError::ControlTimeout => MoqProtocolKind::ControlTimeout,
		moq_net::StreamError::GoingAway => MoqProtocolKind::GoingAway,
		moq_net::StreamError::TooFarBehind => MoqProtocolKind::TooFarBehind,
		moq_net::StreamError::MalformedTrack => MoqProtocolKind::MalformedTrack,
		moq_net::StreamError::NotFound => MoqProtocolKind::NotFound,
		moq_net::StreamError::Unroutable => MoqProtocolKind::Unroutable,
		moq_net::StreamError::Old => MoqProtocolKind::Old,
		moq_net::StreamError::Evicted => MoqProtocolKind::Evicted,
		moq_net::StreamError::WrongSize => MoqProtocolKind::WrongSize,
		moq_net::StreamError::FrameTooLarge => MoqProtocolKind::FrameTooLarge,
		moq_net::StreamError::GroupTooLarge => MoqProtocolKind::GroupTooLarge,
		moq_net::StreamError::Skip => MoqProtocolKind::Skip,
		moq_net::StreamError::TimestampMismatch => MoqProtocolKind::TimestampMismatch,
		moq_net::StreamError::Unauthorized => MoqProtocolKind::Unauthorized,
		moq_net::StreamError::App(_) => MoqProtocolKind::App,
		moq_net::StreamError::Unknown(_) => MoqProtocolKind::Unknown,
		_ => MoqProtocolKind::Unknown,
	}
}

/// Error returned by all UniFFI-exported functions.
///
/// Exports `Display`, which the bindings surface as the error's string form.
/// Diagnostic payloads are named `reason`; structured protocol failures use `details`.
#[derive(Debug, Clone, thiserror::Error, uniffi::Error)]
#[uniffi::export(Display)]
#[non_exhaustive]
pub enum MoqError {
	/// A protocol failure carrying the peer's session or stream code.
	#[error("{details}")]
	Protocol {
		/// The protocol registry, wire code, and diagnostic message.
		details: MoqProtocolError,
	},

	/// The underlying QUIC/WebTransport connection failed.
	#[error("transport: {reason}")]
	Transport {
		/// A diagnostic message describing the failure.
		reason: String,
	},

	/// A local failure without a session or stream code.
	#[error("internal: {reason}")]
	Internal {
		/// A diagnostic message describing the failure.
		reason: String,
	},

	/// The media catalog or container could not be processed.
	#[error("{reason}")]
	Media {
		/// A diagnostic message describing the failure.
		reason: String,
	},

	/// Media could not be imported or exported.
	#[error("{reason}")]
	Mux {
		/// A diagnostic message describing the failure.
		reason: String,
	},

	/// A JSON track could not be processed.
	#[error("{reason}")]
	JsonTrack {
		/// A diagnostic message describing the failure.
		reason: String,
	},

	// Native codec errors.
	/// An audio codec operation failed.
	#[error("{reason}")]
	Audio {
		/// A diagnostic message describing the failure.
		reason: String,
	},

	/// A video codec operation failed.
	#[error("{reason}")]
	Video {
		/// A diagnostic message describing the failure.
		reason: String,
	},

	/// The connection URL could not be parsed.
	#[error("url: {reason}")]
	Url {
		/// A diagnostic message describing the failure.
		reason: String,
	},

	/// A timestamp value or scale is outside the supported range, or the scale is zero.
	#[error("timestamp overflow")]
	TimeOverflow,

	/// The requested log level is invalid.
	#[error("log level: {reason}")]
	LogLevel {
		/// A diagnostic message describing the failure.
		reason: String,
	},

	/// An owned native task panicked; cancellation is reported separately.
	#[error("task: {reason}")]
	Task {
		/// A diagnostic message describing the failure.
		reason: String,
	},

	/// JSON could not be parsed or encoded.
	#[error("json: {reason}")]
	Json {
		/// A diagnostic message describing the failure.
		reason: String,
	},

	/// The operation was cancelled.
	#[error("cancelled")]
	Cancelled,

	/// The handle or connection is closed, or the session behind it ended, here or at a peer.
	#[error("closed")]
	Closed,

	/// The producer was dropped without finishing, so the content is incomplete,
	/// with no cause to report. Asking again may find a producer that serves it.
	#[error("dropped without finishing")]
	Dropped,

	/// A call lost the race with an in-flight async operation, such as handing off a group
	/// while a read is pending.
	///
	/// The handle is still live: wait for the operation, then try again. A
	/// cancelled handle is [`Self::Cancelled`] instead.
	#[error("busy")]
	Busy,

	/// A connection could not be established this time; dialing again may succeed. A failure
	/// every later dial repeats is [`Self::Refused`].
	#[error("connect: {reason}")]
	Connect {
		/// A diagnostic message describing the failure.
		reason: String,
	},

	/// The local server socket could not be bound.
	#[error("bind: {reason}")]
	Bind {
		/// A diagnostic message describing the failure.
		reason: String,
	},

	/// The request has already been accepted or rejected.
	#[error("already responded")]
	AlreadyResponded,

	/// Codec configuration or bitstream parsing failed.
	#[error("codec: {reason}")]
	Codec {
		/// A diagnostic message describing the failure.
		reason: String,
	},

	/// Authorization is required or invalid.
	#[error("unauthorized")]
	Unauthorized,

	/// Authorization does not permit the requested operation.
	#[error("forbidden")]
	Forbidden,

	/// The authorization token expired; refresh it before retrying.
	#[error("authorization token expired")]
	Expired,

	/// The requested track or group is not available.
	#[error("not found")]
	NotFound,

	/// The requested operation is not supported.
	///
	/// A statement about this build or this peer, not about the call: the feature is
	/// unavailable however the caller asks for it. Caller misuse gets its own error, so
	/// that a binding can tell "MoQ can't do this here" from "you held it wrong".
	#[error("unsupported")]
	Unsupported,

	/// A group is already committed to another reader, such as a raw or media group consumer.
	/// Read through a second group handle if both views are needed.
	#[error("already committed to another way of reading")]
	AlreadyCommitted,

	/// A path prefix had an empty segment, a malformed escape, too many segments, or a `*`.
	#[error("{reason}")]
	InvalidPrefix {
		/// A diagnostic message describing the failure.
		reason: String,
	},

	/// An identity was empty or longer than 256 UTF-8 bytes.
	#[error("{reason}")]
	InvalidIdentity {
		/// A diagnostic message describing the failure.
		reason: String,
	},

	/// A catalog rendition named another broadcast, but this consumer came from a standalone
	/// broadcast rather than an origin, so there is nothing to resolve the reference against.
	#[error("unresolvable broadcast reference: {reason}")]
	UnresolvableBroadcast {
		/// A diagnostic message describing the failure.
		reason: String,
	},

	/// The logger could not be initialized.
	#[error("log: {reason}")]
	Log {
		/// A diagnostic message describing the failure.
		reason: String,
	},

	/// A configuration record held a value the constructor cannot use.
	#[error("config: {reason}")]
	Config {
		/// A diagnostic message describing the failure.
		reason: String,
	},

	/// A catalog needs a newer moq-hang draft than this build reads; upgrade to read it.
	#[error("unsupported catalog version {version}")]
	UnsupportedCatalog {
		/// The catalog version this build cannot read.
		version: u64,
	},
	/// The rendition's codec, layout, or description was refused during setup; another rendition may work.
	/// Decoder faults keep `MoqError::Audio` or `MoqError::Video`.
	#[error("unsupported configuration: {reason}")]
	UnsupportedConfig {
		/// A diagnostic message describing the refusal.
		reason: String,
	},
	/// A number was outside the range the call accepts, such as viewer ceilings summing
	/// above what a PROBE target carries.
	#[error("out of range: {reason}")]
	OutOfRange {
		/// A diagnostic message describing the refusal.
		reason: String,
	},
	/// A connection could not be established, and dialing again repeats the failure: no enabled
	/// transport dials the URL, a GOAWAY redirect was refused, or the server settled on an HTTP
	/// status such as 404. Fix the URL or the configuration instead of redialing. Refused
	/// credentials are [`Self::Unauthorized`] or [`Self::Forbidden`].
	#[error("refused: {reason}")]
	Refused {
		/// A diagnostic message describing the failure.
		reason: String,
	},
	/// A local call passed a timestamp that does not fit its track: a group start at or before
	/// the newest group, a frame below the one before it or below the previous group, or one whose timedness or range the
	/// track's timescale does not hold. The reason names the fix. A peer's frame that does not
	/// fit its track is [`Self::Protocol`] of kind [`MoqProtocolKind::TimestampMismatch`].
	#[error("{reason}")]
	Invalid {
		/// A diagnostic message describing the refusal and the fix.
		reason: String,
	},
	/// The broadcast already has a track of this name. Pick another name, or close the track
	/// holding it.
	#[error("the broadcast already has a track of this name")]
	Duplicate,
}

/// What to do after a request failed, as [`moq_error_retry`] answers it. Mirrors
/// moq-net's `Retry` and js/net's `retry`.
///
/// It judges the request, not the session: a session closed with any code, an auth refusal
/// included, answers [`Self::Same`], since whether the session comes back is the
/// connection's call. A caller deciding whether to reconnect checks [`moq_error_is_auth`]
/// first.
#[derive(Debug, Clone, Copy, PartialEq, Eq, uniffi::Enum)]
pub enum MoqRetry {
	/// The source failed to deliver rather than judging the request, so asking it again may
	/// succeed: its connection dropped, its session ended, or it is going away.
	Same,
	/// The source lost its route to the content, so only another route continues it.
	Reroute,
	/// The answer judged the request or what it carried, so it repeats on every attempt:
	/// refused, not found, malformed, or a local mistake.
	Never,
}

impl MoqError {
	/// What to do after a request failed with this error: moq-net's `Error::retry` verdict.
	///
	/// Rebuilds the moq-net error this one came from, so moq-net's table decides. Any other
	/// local failure, [`Self::Internal`], [`Self::Refused`], [`Self::Invalid`], and
	/// [`Self::Duplicate`] included, repeats on every attempt, except a dial that failed for now
	/// ([`Self::Connect`]), a transport failure before the session existed, and [`Self::Busy`], which asks
	/// the caller to try again. A session close answers [`MoqRetry::Same`] whatever its code,
	/// so a caller deciding whether to reconnect checks [`Self::is_auth`] first.
	// scan:allow(error-branch, edge): maps errors to the bindings' errors
	pub fn retry(&self) -> MoqRetry {
		let err = match self {
			Self::Protocol { details } => match details.scope {
				MoqErrorScope::Session => moq_net::Error::Session(moq_net::SessionError::from_code(details.code)),
				MoqErrorScope::Stream => moq_net::Error::Stream(moq_net::StreamError::from_code(details.code)),
			},
			Self::Transport { .. } | Self::Connect { .. } | Self::Busy => return MoqRetry::Same,
			Self::Closed => moq_net::Error::Closed,
			Self::Dropped => moq_net::Error::Dropped,
			Self::Cancelled => moq_net::Error::Stream(moq_net::StreamError::Cancel),
			_ => return MoqRetry::Never,
		};
		match err.retry() {
			moq_net::Retry::Same => MoqRetry::Same,
			moq_net::Retry::Reroute => MoqRetry::Reroute,
			_ => MoqRetry::Never,
		}
	}

	/// Whether the credentials were refused: HTTP 401 or 403, an expired or malformed token,
	/// a session closed as unauthorized, or a track's access revoked. Retrying without new
	/// credentials won't help.
	// scan:allow(error-branch, edge): maps errors to the bindings' errors
	pub fn is_auth(&self) -> bool {
		match self {
			Self::Unauthorized | Self::Forbidden | Self::Expired => true,
			Self::Protocol { details } => matches!(
				details.kind,
				MoqProtocolKind::Unauthorized | MoqProtocolKind::Expired | MoqProtocolKind::MalformedAuthToken
			),
			_ => false,
		}
	}

	/// Why a local publish failed: a track name the broadcast already holds is
	/// [`Self::Duplicate`].
	///
	/// For the calls that create a track, since moq-net raises the same error for a fill stream
	/// a peer repeats, which stays [`Self::Internal`].
	// scan:allow(error-branch, edge): maps errors to the bindings' errors
	pub(crate) fn publishing(err: moq_video::Error) -> Self {
		match err {
			moq_video::Error::Net(moq_net::Error::Duplicate) => Self::Duplicate,
			err => err.into(),
		}
	}

	/// Why a write of a frame the caller stamped failed: a timestamp its track refuses, or one
	/// below the previous group's start, is [`Self::Invalid`].
	///
	/// For writes only, since a consumer raises the same rewind for a peer's frame, which stays
	/// [`Self::Mux`].
	// scan:allow(error-branch, edge): maps errors to the bindings' errors
	pub(crate) fn writing(err: moq_mux::Error) -> Self {
		match err {
			moq_mux::Error::TimestampRewind(err) => Self::Invalid {
				reason: format!("{err}: stamp it later, or start a new broadcast if the source restarted"),
			},
			moq_mux::Error::InvalidEnd(err) => Self::Invalid {
				reason: err.to_string(),
			},
			err => err.into(),
		}
	}

	/// [`writing`](Self::writing) for raw audio.
	// scan:allow(error-branch, edge): maps errors to the bindings' errors
	pub(crate) fn writing_audio(err: moq_audio::Error) -> Self {
		match err {
			moq_audio::Error::Mux(err) => Self::writing(err),
			err => err.into(),
		}
	}

	/// [`writing`](Self::writing) for raw video.
	// scan:allow(error-branch, edge): maps errors to the bindings' errors
	pub(crate) fn writing_video(err: moq_video::Error) -> Self {
		match err {
			moq_video::Error::Mux(err) => Self::writing(err),
			err => err.into(),
		}
	}

	/// Whether this is the expected end of a graceful shutdown, [`Self::Cancelled`] or
	/// [`Self::Closed`], rather than a failure.
	// scan:allow(error-branch, edge): maps errors to the bindings' errors
	pub fn is_shutdown(&self) -> bool {
		matches!(self, Self::Cancelled | Self::Closed)
	}
}

/// What to do after a request failed with `err`: ask the same source again, find another
/// route, or give up. A session close answers `Same` whatever its code, so check
/// [`moq_error_is_auth`] first before reconnecting.
#[uniffi::export]
pub fn moq_error_retry(err: MoqError) -> MoqRetry {
	err.retry()
}

/// Whether `err` refused the credentials, so retrying without new ones won't help.
#[uniffi::export]
pub fn moq_error_is_auth(err: MoqError) -> bool {
	err.is_auth()
}

/// Whether `err` is the expected end of a graceful shutdown rather than a failure.
#[uniffi::export]
pub fn moq_error_is_shutdown(err: MoqError) -> bool {
	err.is_shutdown()
}

impl From<moq_net::Error> for MoqError {
	fn from(err: moq_net::Error) -> Self {
		match err {
			moq_net::Error::Transport(message) => Self::Transport { reason: message },
			moq_net::Error::IdleTimeout => Self::Transport {
				reason: "transport idle timeout".into(),
			},
			moq_net::Error::Stream(moq_net::StreamError::NotFound | moq_net::StreamError::Skip) => Self::NotFound,
			moq_net::Error::Dropped => Self::Dropped,
			// The session behind a track or group ended, here or at a peer: a clean session
			// close, or a SESSION_CLOSED reset, which carries no reason to report.
			moq_net::Error::Closed
			| moq_net::Error::GoingAway
			| moq_net::Error::Session(moq_net::SessionError::Cancel)
			| moq_net::Error::Stream(moq_net::StreamError::Session(_)) => Self::Closed,
			moq_net::Error::Stream(moq_net::StreamError::Unauthorized) => Self::Unauthorized,
			moq_net::Error::Expired => Self::Expired,
			moq_net::Error::Stream(moq_net::StreamError::NotSupported) | moq_net::Error::Version => Self::Unsupported,
			// The session's own close code, which this side sends when the drain runs out.
			moq_net::Error::Session(moq_net::SessionError::GoawayTimeout) => Self::Protocol {
				details: MoqProtocolError::from_session(&moq_net::SessionError::GoawayTimeout),
			},
			moq_net::Error::Timestamp(err) => Self::Invalid {
				reason: err.to_string(),
			},
			moq_net::Error::Session(err) => Self::Protocol {
				details: MoqProtocolError::from_session(&err),
			},
			moq_net::Error::Stream(err) => Self::Protocol {
				details: MoqProtocolError::from_stream(&err),
			},
			other => {
				// Local stream conditions have a defined outgoing code. A failure without
				// one stays local instead of inventing an INTERNAL_ERROR from either registry.
				let stream = moq_net::StreamError::from(&other);
				if matches!(
					stream,
					moq_net::StreamError::Internal | moq_net::StreamError::Session(_)
				) {
					Self::Internal {
						reason: other.to_string(),
					}
				} else {
					Self::Protocol {
						details: MoqProtocolError::from_stream(&stream),
					}
				}
			}
		}
	}
}

impl From<hang::Error> for MoqError {
	fn from(err: hang::Error) -> Self {
		match err {
			hang::Error::Moq(err) => err.into(),
			hang::Error::UnsupportedVersion(version) => Self::UnsupportedCatalog { version },
			hang::Error::Duplicate(_) => Self::Duplicate,
			err => Self::Media {
				reason: err.to_string(),
			},
		}
	}
}

impl From<moq_mux::Error> for MoqError {
	fn from(err: moq_mux::Error) -> Self {
		match err {
			moq_mux::Error::Moq(err) => err.into(),
			moq_mux::Error::Hang(err) => err.into(),
			moq_mux::Error::Json(err) => err.into(),
			err => std::iter::successors(Some(&err as &(dyn std::error::Error + 'static)), |err| err.source())
				.find_map(|err| err.downcast_ref::<moq_net::Error>())
				.map(|err| err.clone().into())
				.unwrap_or_else(|| Self::Mux {
					reason: err.to_string(),
				}),
		}
	}
}

impl From<moq_json::Error> for MoqError {
	fn from(err: moq_json::Error) -> Self {
		match err {
			moq_json::Error::Net(err) => err.into(),
			err => Self::JsonTrack {
				reason: err.to_string(),
			},
		}
	}
}

impl From<moq_audio::Error> for MoqError {
	fn from(err: moq_audio::Error) -> Self {
		match err {
			moq_audio::Error::UnsupportedConfig(reason) => Self::UnsupportedConfig { reason },
			moq_audio::Error::Net(err) => err.into(),
			moq_audio::Error::Mux(err) => err.into(),
			moq_audio::Error::Hang(err) => err.into(),
			moq_audio::Error::TimeOverflow(err) => err.into(),
			err => Self::Audio {
				reason: err.to_string(),
			},
		}
	}
}

impl From<moq_video::Error> for MoqError {
	fn from(err: moq_video::Error) -> Self {
		match err {
			moq_video::Error::UnsupportedConfig(reason) => Self::UnsupportedConfig { reason },
			moq_video::Error::Net(err) => err.into(),
			moq_video::Error::Mux(err) => err.into(),
			moq_video::Error::TimeOverflow(err) => err.into(),
			err => Self::Video {
				reason: err.to_string(),
			},
		}
	}
}

impl From<moq_net::TimeOverflow> for MoqError {
	fn from(_: moq_net::TimeOverflow) -> Self {
		Self::TimeOverflow
	}
}

// Dependency errors are flattened to their message so their crates stay out of this crate's
// public API.
macro_rules! from_message {
	($($ty:ty => $variant:ident),* $(,)?) => {
		$(
			impl From<$ty> for MoqError {
				fn from(err: $ty) -> Self {
					Self::$variant { reason: err.to_string() }
				}
			}
		)*
	};
}

from_message! {
	url::ParseError => Url,
	tracing::metadata::ParseLevelError => LogLevel,
	serde_json::Error => Json,
	moq_net::InvalidPrefix => InvalidPrefix,
	moq_net::InvalidIdentity => InvalidIdentity,
}

from_message! {
	tokio::task::JoinError => Task,
}

#[cfg(test)]
mod tests {
	use super::*;

	#[test]
	fn named_session_codes_keep_a_known_kind() {
		for (code, kind) in [
			(0x0, MoqProtocolKind::Cancel),
			(0x1, MoqProtocolKind::Internal),
			(0x2, MoqProtocolKind::Unauthorized),
			(0x3, MoqProtocolKind::ProtocolViolation),
			(0x7, MoqProtocolKind::TooManyRequests),
			(0x10, MoqProtocolKind::GoawayTimeout),
			(0x11, MoqProtocolKind::Timeout),
			(0x15, MoqProtocolKind::Version),
			(0x16, MoqProtocolKind::MalformedAuthToken),
			(0x18, MoqProtocolKind::Expired),
			(0x30, MoqProtocolKind::Unsupported),
		] {
			let error = MoqProtocolError::from_session(&moq_net::SessionError::from_code(code));
			assert_eq!(error.scope, MoqErrorScope::Session);
			assert_eq!(error.code, code);
			assert_eq!(error.kind, kind, "session code {code:#x}");
		}
	}

	/// Every code the stream registry names keeps its kind, name, scope, and number; every
	/// other code below the application range stays a raw `Unknown` with its number.
	#[test]
	fn every_stream_code_keeps_its_registry_entry() {
		let named = [
			(0x0, MoqProtocolKind::Internal, "internal error"),
			(0x1, MoqProtocolKind::Cancel, "cancelled"),
			(0x2, MoqProtocolKind::DeliveryTimeout, "delivery timeout"),
			(0x4, MoqProtocolKind::GoingAway, "going away"),
			(0x5, MoqProtocolKind::TooFarBehind, "too far behind"),
			(0x12, MoqProtocolKind::MalformedTrack, "malformed track"),
			(0x30, MoqProtocolKind::Unsupported, "not supported"),
			(0x31, MoqProtocolKind::ControlTimeout, "control timeout"),
			(0x32, MoqProtocolKind::GroupTooLarge, "group too large"),
			(0x33, MoqProtocolKind::NotFound, "not found"),
			(0x34, MoqProtocolKind::Old, "old"),
			(0x35, MoqProtocolKind::Evicted, "evicted"),
			(0x36, MoqProtocolKind::Unroutable, "unroutable"),
			(0x37, MoqProtocolKind::WrongSize, "wrong frame size"),
			(0x38, MoqProtocolKind::FrameTooLarge, "frame too large"),
			(
				0x39,
				MoqProtocolKind::TimestampMismatch,
				"frame timestamp doesn't fit its track",
			),
			(0x3a, MoqProtocolKind::Skip, "skipped"),
			(0x3b, MoqProtocolKind::Unauthorized, "unauthorized"),
		];
		// SESSION_CLOSED: a graceful close, which reads as `Closed` rather than a protocol error.
		const SESSION_CLOSED: u32 = 0x3;

		for code in 0..64 {
			let stream = moq_net::StreamError::from_code(code);
			if code == SESSION_CLOSED {
				let err = MoqError::from(moq_net::Error::from(stream));
				assert!(matches!(err, MoqError::Closed), "{err:?}");
				assert!(err.is_shutdown());
				continue;
			}
			let error = MoqProtocolError::from_stream(&stream);
			assert_eq!(error.scope, MoqErrorScope::Stream);
			assert_eq!(error.code, code);
			match named.iter().find(|(named, ..)| *named == code) {
				Some((_, kind, name)) => {
					assert_eq!(error.kind, *kind, "stream code {code:#x}");
					assert_eq!(error.message, *name, "stream code {code:#x}");
				}
				None => {
					// A code this side does not name must not have a variant it forgot to map.
					assert!(
						matches!(stream, moq_net::StreamError::Unknown(raw) if raw == code),
						"stream code {code:#x} has an unmapped variant {stream:?}"
					);
					assert_eq!(error.kind, MoqProtocolKind::Unknown, "stream code {code:#x}");
				}
			}
		}

		let error = MoqProtocolError::from_stream(&moq_net::StreamError::from_code(64 + 7));
		assert_eq!((error.code, error.kind), (64 + 7, MoqProtocolKind::App));
	}

	/// A codec crate's transport, container, and timestamp failures keep their own variants
	/// rather than reading as a codec fault.
	#[test]
	fn codec_errors_delegate_what_they_wrap() {
		let stream = || moq_net::Error::from(moq_net::StreamError::MalformedTrack);
		for err in [
			MoqError::from(moq_audio::Error::Net(stream())),
			MoqError::from(moq_audio::Error::Mux(moq_mux::Error::Moq(stream()))),
			MoqError::from(moq_audio::Error::Hang(hang::Error::Moq(stream()))),
			MoqError::from(moq_video::Error::Net(stream())),
			MoqError::from(moq_video::Error::Mux(moq_mux::Error::Moq(stream()))),
		] {
			let MoqError::Protocol { details } = err else {
				panic!("lost the protocol code: {err:?}");
			};
			assert_eq!(details.kind, MoqProtocolKind::MalformedTrack);
		}
		assert!(matches!(
			MoqError::from(moq_audio::Error::TimeOverflow(moq_net::TimeOverflow)),
			MoqError::TimeOverflow
		));
		assert!(matches!(
			MoqError::from(moq_video::Error::TimeOverflow(moq_net::TimeOverflow)),
			MoqError::TimeOverflow
		));
		assert!(matches!(
			MoqError::from(moq_video::Error::Net(moq_net::Error::Dropped)),
			MoqError::Dropped
		));
	}

	/// A code only moq-transport defines is no kind of ours, and keeps its number.
	#[test]
	fn moq_transport_session_codes_are_unknown() {
		for code in [0x4, 0x6, 0x8, 0x13, 0x17, 0x19, 0x1b] {
			let error = MoqProtocolError::from_session(&moq_net::SessionError::from_code(code));
			assert_eq!(error.scope, MoqErrorScope::Session);
			assert_eq!(error.code, code);
			assert_eq!(error.kind, MoqProtocolKind::Unknown, "session code {code:#x}");
		}
	}

	#[test]
	fn session_limit_has_a_known_kind() {
		let error = super::MoqProtocolError::from_session(&moq_net::SessionError::TooManyRequests);
		assert_eq!(error.scope, super::MoqErrorScope::Session);
		assert_eq!(error.code, moq_net::SessionError::TooManyRequests.to_code());
		assert_eq!(error.kind, super::MoqProtocolKind::TooManyRequests);
	}

	#[test]
	fn unsupported_catalog_survives_the_mux() {
		let error = moq_mux::Error::Hang(hang::Error::UnsupportedVersion(5));
		assert!(matches!(
			MoqError::from(error),
			MoqError::UnsupportedCatalog { version: 5 }
		));
	}

	#[test]
	fn protocol_codes_survive_container_errors() {
		let error = moq_mux::Error::Cmaf(moq_mux::container::fmp4::Error::Moq(
			moq_net::StreamError::Unknown(31).into(),
		));
		let MoqError::Protocol { details } = MoqError::from(error) else {
			panic!("container error lost the peer's code");
		};
		assert_eq!(details.scope, MoqErrorScope::Stream);
		assert_eq!(details.code, 31);
		assert_eq!(details.kind, MoqProtocolKind::Unknown);
	}

	#[test]
	fn received_known_codes_keep_their_registry() {
		// A clean session close and SESSION_CLOSED read as `Closed` instead, and the stream
		// codes with a variant of their own (not found, unauthorized) as that.
		for code in [1, 2, 3, 6, 0x10, 0x11, 0x15, 0x20, 468, u32::MAX] {
			let MoqError::Protocol { details } =
				MoqError::from(moq_net::Error::from(moq_net::SessionError::from_code(code)))
			else {
				panic!("lost session code {code}")
			};
			assert_eq!(details.scope, MoqErrorScope::Session);
			assert_eq!(details.code, code);
		}
		for code in [0, 2, 4, 5, 0x12, 0x20, 468, u32::MAX] {
			let MoqError::Protocol { details } =
				MoqError::from(moq_net::Error::from(moq_net::StreamError::from_code(code)))
			else {
				panic!("lost stream code {code}")
			};
			assert_eq!(details.scope, MoqErrorScope::Stream);
			assert_eq!(details.code, code);
		}
	}

	#[test]
	fn session_known_code_keeps_scope_and_code() {
		let err = MoqError::from(moq_net::Error::from(moq_net::SessionError::Unauthorized));
		match err {
			MoqError::Protocol { details: protocol } => {
				assert_eq!(protocol.scope, MoqErrorScope::Session);
				assert_eq!(protocol.code, 0x2);
				assert_eq!(protocol.kind, MoqProtocolKind::Unauthorized);
			}
			other => panic!("expected Protocol, got {other}"),
		}
	}

	/// A refused request carries no session code, so it must not claim the session expired.
	#[test]
	fn expired_request_is_not_a_session_close() {
		assert!(matches!(MoqError::from(moq_net::Error::Expired), MoqError::Expired));

		let err = MoqError::from(moq_net::Error::from(moq_net::SessionError::Expired));
		match err {
			MoqError::Protocol { details } => {
				assert_eq!(details.scope, MoqErrorScope::Session);
				assert_eq!(details.code, 0x18);
				assert_eq!(details.kind, MoqProtocolKind::Expired);
			}
			other => panic!("expected Protocol, got {other}"),
		}
	}

	#[test]
	fn session_app_code_is_verbatim() {
		let err = MoqError::from(moq_net::Error::from(moq_net::SessionError::App(404)));
		match err {
			MoqError::Protocol { details: protocol } => {
				assert_eq!(protocol.scope, MoqErrorScope::Session);
				assert_eq!(protocol.code, 64 + 404);
				assert_eq!(protocol.kind, MoqProtocolKind::App);
			}
			other => panic!("expected Protocol, got {other}"),
		}
	}

	#[test]
	fn session_unknown_code_is_verbatim() {
		let err = MoqError::from(moq_net::Error::from(moq_net::SessionError::Unknown(0x1f)));
		match err {
			MoqError::Protocol { details: protocol } => {
				assert_eq!(protocol.scope, MoqErrorScope::Session);
				assert_eq!(protocol.code, 0x1f);
				assert_eq!(protocol.kind, MoqProtocolKind::Unknown);
			}
			other => panic!("expected Protocol, got {other}"),
		}
	}

	/// A stream code naming a condition the bindings have a variant for reads as that
	/// variant, whether this side found it or a peer sent it. A stream's CANCELLED is a
	/// peer's protocol code: `Cancelled` is a binding's own cancel and `Closed` a session's.
	#[test]
	fn named_stream_codes_read_as_their_variant() {
		let read = |err: moq_net::StreamError| MoqError::from(moq_net::Error::Stream(err));
		match read(moq_net::StreamError::Cancel) {
			MoqError::Protocol { details } => {
				assert_eq!(details.scope, MoqErrorScope::Stream);
				assert_eq!(details.code, moq_net::StreamError::Cancel.to_code());
			}
			other => panic!("expected Protocol, got {other}"),
		}
		assert!(matches!(read(moq_net::StreamError::NotFound), MoqError::NotFound));
		assert!(matches!(
			read(moq_net::StreamError::Unauthorized),
			MoqError::Unauthorized
		));
	}

	/// A relay that found its upstream malformed says so, and a binding can tell that
	/// apart from a relay bug's INTERNAL_ERROR.
	#[test]
	fn stream_malformed_track_keeps_its_kind() {
		let err = MoqError::from(moq_net::Error::from(moq_net::StreamError::MalformedTrack));
		match err {
			MoqError::Protocol { details: protocol } => {
				assert_eq!(protocol.scope, MoqErrorScope::Stream);
				assert_eq!(protocol.code, 0x12);
				assert_eq!(protocol.kind, MoqProtocolKind::MalformedTrack);
			}
			other => panic!("expected Protocol, got {other}"),
		}
	}

	#[test]
	fn stream_app_code_is_verbatim() {
		let err = MoqError::from(moq_net::Error::from(moq_net::StreamError::App(7)));
		match err {
			MoqError::Protocol { details: protocol } => {
				assert_eq!(protocol.scope, MoqErrorScope::Stream);
				assert_eq!(protocol.code, 64 + 7);
				assert_eq!(protocol.kind, MoqProtocolKind::App);
			}
			other => panic!("expected Protocol, got {other}"),
		}
	}

	#[test]
	fn reserved_range_received_stays_unknown() {
		// 0x20 sits in the draft's reserved range, so it is never given a kind.
		let err = MoqError::from(moq_net::Error::from(moq_net::SessionError::from_code(0x20)));
		match err {
			MoqError::Protocol { details: protocol } => {
				assert_eq!(protocol.code, 0x20);
				assert_eq!(protocol.kind, MoqProtocolKind::Unknown);
			}
			other => panic!("expected Protocol, got {other}"),
		}
	}

	/// A session ending reads as a shutdown whichever side closed it, while a session that
	/// failed keeps its reason.
	#[test]
	fn a_closed_session_is_closed_on_either_side() {
		for ended in [
			moq_net::Error::from(moq_net::StreamError::Session(moq_net::SessionError::Cancel)),
			moq_net::Error::from(moq_net::StreamError::from_code(0x3)),
			moq_net::Error::from(moq_net::SessionError::Cancel),
			moq_net::Error::from(moq_net::SessionError::from_code(0x0)),
		] {
			assert!(matches!(MoqError::from(ended.clone()), MoqError::Closed), "{ended:?}");
		}

		let failed = moq_net::Error::from(moq_net::SessionError::Unauthorized);
		let MoqError::Protocol { details } = MoqError::from(failed) else {
			panic!("a failed session lost its code");
		};
		assert_eq!(details.scope, MoqErrorScope::Session);
		assert_eq!(details.kind, MoqProtocolKind::Unauthorized);
	}

	#[test]
	fn transport_stays_out_of_protocol() {
		let err = MoqError::from(moq_net::Error::Transport("dial failed".into()));
		assert!(matches!(err, MoqError::Transport { .. }));
	}

	#[test]
	fn local_app_abort_is_a_stream_protocol_error() {
		let err = MoqError::from(moq_net::Error::Stream(moq_net::StreamError::App(404)));
		match err {
			MoqError::Protocol { details: protocol } => {
				assert_eq!(protocol.scope, MoqErrorScope::Stream);
				assert_eq!(protocol.code, 64 + 404);
				assert_eq!(protocol.kind, MoqProtocolKind::App);
			}
			other => panic!("expected Protocol, got {other}"),
		}
	}

	/// Every moq-net error keeps moq-net's own retry verdict across the boundary.
	#[test]
	fn retry_agrees_with_moq_net() {
		use moq_net::{Error, SessionError, StreamError};
		let mut errors = vec![
			Error::Transport("reset".into()),
			Error::IdleTimeout,
			Error::Version,
			Error::ProtocolViolation,
			Error::TooManyRequests,
			Error::UnexpectedStream,
			Error::Duplicate,
			Error::Skipped,
			Error::Timeout,
			Error::InvalidRange,
			Error::WrongSize,
			Error::Expired,
			Error::UnexpectedMessage,
			Error::UnknownAlpn("x".into()),
			Error::Closed,
			Error::GoingAway,
			Error::Lagged,
			Error::Remote(0x7),
			Error::Dropped,
			Error::Timestamp(moq_net::TimestampError::Untimed),
		];
		errors.extend((0..0x50).map(|code| Error::Session(SessionError::from_code(code))));
		errors.extend((0..0x50).map(|code| Error::Stream(StreamError::from_code(code))));
		for err in errors {
			let expected = match err.retry() {
				moq_net::Retry::Same => MoqRetry::Same,
				moq_net::Retry::Reroute => MoqRetry::Reroute,
				_ => MoqRetry::Never,
			};
			assert_eq!(MoqError::from(err.clone()).retry(), expected, "{err:?}");
		}
	}

	/// A timestamp this side got wrong is the caller's to fix, with moq-net's advice, while the
	/// same mismatch from a peer keeps its code.
	#[test]
	fn a_local_timestamp_is_invalid_and_a_peers_is_a_protocol_error() {
		use moq_net::{Error, StreamError, TimestampError};

		let local = TimestampError::Unscaled;
		for err in [
			MoqError::from(Error::from(local.clone())),
			MoqError::from(moq_json::Error::Net(local.clone().into())),
			MoqError::from(moq_mux::Error::Moq(local.clone().into())),
			MoqError::from(moq_audio::Error::Net(local.clone().into())),
			MoqError::from(moq_video::Error::Net(local.clone().into())),
		] {
			assert!(
				matches!(&err, MoqError::Invalid { reason } if *reason == local.to_string()),
				"{err:?}"
			);
			assert_eq!(err.retry(), MoqRetry::Never);
			assert!(!err.is_auth() && !err.is_shutdown());
		}

		let MoqError::Protocol { details } = MoqError::from(Error::Stream(StreamError::TimestampMismatch)) else {
			panic!("a peer's mismatch lost its code");
		};
		assert_eq!(details.scope, MoqErrorScope::Stream);
		assert_eq!(details.kind, MoqProtocolKind::TimestampMismatch);
	}

	/// A rewind is the caller's mistake on a write, while a read of a peer's stays `Mux`.
	#[test]
	fn a_rewind_is_invalid_only_on_a_write() {
		let rewind = || {
			let at = |millis| moq_net::Timestamp::from_millis(millis).unwrap();
			moq_mux::Error::from(moq_mux::container::TimestampRewind {
				timestamp: at(1),
				floor: at(2),
			})
		};
		for err in [
			MoqError::writing(rewind()),
			MoqError::writing_audio(moq_audio::Error::Mux(rewind())),
			MoqError::writing_video(moq_video::Error::Mux(rewind())),
		] {
			assert!(matches!(err, MoqError::Invalid { .. }), "{err:?}");
		}
		assert!(matches!(MoqError::from(rewind()), MoqError::Mux { .. }));
	}

	/// Only a call that creates a track reads a duplicate as the name's: moq-net raises the same
	/// error for a fill stream a peer repeats.
	#[test]
	fn a_duplicate_is_a_track_name_only_where_one_is_created() {
		use moq_net::Error;

		for err in [
			MoqError::publishing(moq_video::Error::Net(Error::Duplicate)),
			MoqError::from(hang::Error::Duplicate("video".into())),
			MoqError::from(moq_mux::Error::Hang(hang::Error::Duplicate("video".into()))),
			MoqError::from(moq_audio::Error::Hang(hang::Error::Duplicate("audio".into()))),
		] {
			assert!(matches!(err, MoqError::Duplicate), "{err:?}");
			assert_eq!(err.retry(), MoqRetry::Never);
			assert!(!err.is_auth() && !err.is_shutdown());
		}
		for err in [
			MoqError::from(Error::Duplicate),
			MoqError::from(moq_video::Error::Net(Error::Duplicate)),
			MoqError::from(moq_mux::Error::Moq(Error::Duplicate)),
		] {
			assert!(matches!(err, MoqError::Internal { .. }), "{err:?}");
		}
	}

	#[test]
	fn auth_covers_http_tokens_and_protocol_refusals() {
		use moq_net::{Error, SessionError, StreamError};
		for err in [
			MoqError::Unauthorized,
			MoqError::Forbidden,
			MoqError::Expired,
			Error::Session(SessionError::Unauthorized).into(),
			Error::Session(SessionError::Expired).into(),
			Error::Session(SessionError::MalformedAuthToken).into(),
			Error::Stream(StreamError::Unauthorized).into(),
		] {
			assert!(err.is_auth(), "{err:?}");
			assert!(!err.is_shutdown(), "{err:?}");
		}
		for err in [
			MoqError::Closed,
			MoqError::NotFound,
			MoqError::Refused {
				reason: "not found".into(),
			},
			Error::Session(SessionError::TooManyRequests).into(),
			Error::Transport("reset".into()).into(),
		] {
			assert!(!err.is_auth(), "{err:?}");
		}
	}

	#[test]
	fn shutdown_is_cancelled_or_closed() {
		assert!(moq_error_is_shutdown(MoqError::Cancelled));
		assert!(moq_error_is_shutdown(moq_net::Error::GoingAway.into()));
		assert!(!moq_error_is_shutdown(MoqError::Busy));
		assert!(!moq_error_is_shutdown(moq_net::Error::Transport("reset".into()).into()));
	}
}
