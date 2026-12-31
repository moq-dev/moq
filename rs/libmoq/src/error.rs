use std::sync::Arc;

use crate::ffi;

// Keep these public constants as the single source for both Rust's return mapping and the
// generated C header. -1, -11, -12, -21 through -28, -32, and -39 are retired and remain reserved.
/// The MoQ protocol operation failed.
pub const MOQ_ERROR_MOQ: i32 = -2;
/// The URL could not be parsed.
pub const MOQ_ERROR_URL: i32 = -3;
/// The input is not valid UTF-8.
pub const MOQ_ERROR_UTF8: i32 = -4;
/// The connection could not be established.
pub const MOQ_ERROR_CONNECT: i32 = -5;
/// A required pointer is null or invalid.
pub const MOQ_ERROR_INVALID_POINTER: i32 = -6;
/// The resource handle is invalid.
pub const MOQ_ERROR_INVALID_ID: i32 = -7;
/// The handle or requested resource was not found.
pub const MOQ_ERROR_NOT_FOUND: i32 = -8;
/// The media format is not recognized.
pub const MOQ_ERROR_UNKNOWN_FORMAT: i32 = -9;
/// Initialization failed.
pub const MOQ_ERROR_INIT_FAILED: i32 = -10;
/// The timestamp is outside the supported range.
pub const MOQ_ERROR_TIMESTAMP_OVERFLOW: i32 = -13;
/// The requested log level is invalid.
pub const MOQ_ERROR_LEVEL: i32 = -14;
/// The enum value or error code is invalid.
pub const MOQ_ERROR_INVALID_CODE: i32 = -15;
/// A Rust task panicked.
pub const MOQ_ERROR_PANIC: i32 = -16;
/// The origin is offline.
pub const MOQ_ERROR_OFFLINE: i32 = -17;
/// The media catalog or container could not be processed.
pub const MOQ_ERROR_HANG: i32 = -18;
/// The requested rendition index is out of range.
pub const MOQ_ERROR_NO_INDEX: i32 = -19;
/// A string contains an unexpected NUL byte.
pub const MOQ_ERROR_NUL: i32 = -20;
/// Media could not be imported or exported.
pub const MOQ_ERROR_MUX: i32 = -29;
/// An audio codec operation failed.
pub const MOQ_ERROR_AUDIO: i32 = -30;
/// The importer did not consume the complete input buffer.
pub const MOQ_ERROR_BUFFER_NOT_CONSUMED: i32 = -31;
/// The native transport helper failed.
pub const MOQ_ERROR_NATIVE: i32 = -33;
/// Authorization is required or invalid.
pub const MOQ_ERROR_UNAUTHORIZED: i32 = -34;
/// Authorization does not permit the requested operation.
pub const MOQ_ERROR_FORBIDDEN: i32 = -35;
/// A video codec operation failed.
pub const MOQ_ERROR_VIDEO: i32 = -36;
/// JSON could not be parsed or encoded.
pub const MOQ_ERROR_JSON: i32 = -37;
/// A JSON track could not be processed.
pub const MOQ_ERROR_JSON_TRACK: i32 = -38;
/// The configuration contains an invalid value.
pub const MOQ_ERROR_INVALID_CONFIG: i32 = -40;
/// A standalone consumer cannot resolve a rendition in another broadcast.
pub const MOQ_ERROR_UNRESOLVABLE_BROADCAST: i32 = -41;
/// The authorization token expired.
pub const MOQ_ERROR_EXPIRED: i32 = -42;
/// The catalog requires a newer moq-hang version than this build supports.
pub const MOQ_ERROR_UNSUPPORTED_CATALOG: i32 = -43;
/// The rendition's codec, layout, or description was refused during setup; another rendition may work.
pub const MOQ_ERROR_UNSUPPORTED_CONFIG: i32 = -44;
/// A number is outside the range the call accepts.
pub const MOQ_ERROR_OUT_OF_RANGE: i32 = -45;
/// The session or peer does not support the requested operation.
pub const MOQ_ERROR_UNSUPPORTED: i32 = -46;

/// Whether a protocol code is from the session or stream registry.
#[repr(C)]
#[expect(non_camel_case_types, reason = "C ABI type names match moq.h")]
#[derive(Clone, Copy, Debug)]
pub enum moq_error_scope {
	/// A session close code.
	MOQ_ERROR_SCOPE_SESSION = 0,
	/// A stream reset or stop code.
	MOQ_ERROR_SCOPE_STREAM = 1,
}

/// A recognized protocol kind. Pair with [`moq_error_scope`]: `CANCEL` is 0 on a session
/// and 1 on a stream. `APP` and `UNKNOWN` keep the numeric code in [`moq_protocol_error`].
#[repr(C)]
#[expect(non_camel_case_types, reason = "C ABI type names match moq.h")]
#[derive(Clone, Copy, Debug)]
pub enum moq_protocol_kind {
	/// Cancel.
	MOQ_PROTOCOL_KIND_CANCEL = 0,
	/// Internal.
	MOQ_PROTOCOL_KIND_INTERNAL = 1,
	/// Unauthorized.
	MOQ_PROTOCOL_KIND_UNAUTHORIZED = 2,
	/// Protocol violation.
	MOQ_PROTOCOL_KIND_PROTOCOL_VIOLATION = 3,
	/// Goaway timeout.
	MOQ_PROTOCOL_KIND_GOAWAY_TIMEOUT = 5,
	/// Timeout.
	MOQ_PROTOCOL_KIND_TIMEOUT = 6,
	/// Version.
	MOQ_PROTOCOL_KIND_VERSION = 7,
	// 4 and 8 through 10 are unassigned; the values that follow stay put for compiled consumers.
	/// Delivery timeout.
	MOQ_PROTOCOL_KIND_DELIVERY_TIMEOUT = 11,
	/// Session closed.
	MOQ_PROTOCOL_KIND_SESSION_CLOSED = 12,
	/// Going away.
	MOQ_PROTOCOL_KIND_GOING_AWAY = 13,
	/// Too far behind.
	MOQ_PROTOCOL_KIND_TOO_FAR_BEHIND = 14,
	/// Malformed track.
	MOQ_PROTOCOL_KIND_MALFORMED_TRACK = 15,
	/// Not found.
	MOQ_PROTOCOL_KIND_NOT_FOUND = 16,
	/// Unroutable.
	MOQ_PROTOCOL_KIND_UNROUTABLE = 17,
	/// Old.
	MOQ_PROTOCOL_KIND_OLD = 18,
	/// Evicted.
	MOQ_PROTOCOL_KIND_EVICTED = 19,
	/// Wrong size.
	MOQ_PROTOCOL_KIND_WRONG_SIZE = 20,
	/// Frame too large.
	MOQ_PROTOCOL_KIND_FRAME_TOO_LARGE = 21,
	/// Timestamp mismatch.
	MOQ_PROTOCOL_KIND_TIMESTAMP_MISMATCH = 22,
	/// App.
	MOQ_PROTOCOL_KIND_APP = 23,
	/// A code moq-lite does not name, such as one only moq-transport defines.
	MOQ_PROTOCOL_KIND_UNKNOWN = 24,
	/// The session exceeded its announcement or subscription cap.
	MOQ_PROTOCOL_KIND_TOO_MANY_REQUESTS = 25,
	/// The authorization token expired and can be refreshed.
	MOQ_PROTOCOL_KIND_EXPIRED = 26,
	/// The peer could not parse an authorization token.
	MOQ_PROTOCOL_KIND_MALFORMED_AUTH_TOKEN = 28,
	/// The peer cannot support the requested feature, token, or grant.
	MOQ_PROTOCOL_KIND_UNSUPPORTED = 29,
	/// A control request took too long to be answered; the stream counterpart to `TIMEOUT`.
	MOQ_PROTOCOL_KIND_CONTROL_TIMEOUT = 30,
	/// A peer aborted a group it could not make room for.
	MOQ_PROTOCOL_KIND_GROUP_TOO_LARGE = 31,
	/// The publisher declared that no group will ever exist at these starts.
	MOQ_PROTOCOL_KIND_SKIP = 32,
}

/// What to do after a request failed, as [`crate::moq_error_retry`] answers it. Mirrors
/// moq-net's `Retry` and js/net's `retry`. moq-ffi's `MoqRetry` agrees except for a dial that can
/// never work, which it still answers `SAME`.
///
/// It judges the request, not the session: a session closed with any code, an unauthorized
/// close included, answers `SAME`, since whether the session comes back is the connection's
/// call. A dial refused as `MOQ_ERROR_UNAUTHORIZED` or `MOQ_ERROR_FORBIDDEN` answers `NEVER`, as
/// does one that can never work: a URL none of the client's transports dials, a GOAWAY redirect
/// the connection refuses, or an HTTP status the server settled on (such as `404`; `408`, `429`,
/// `502`, `503`, and `504` answer `SAME`).
#[repr(C)]
#[expect(non_camel_case_types, reason = "C ABI type names match moq.h")]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum moq_retry {
	/// The source failed to deliver rather than judging the request, so asking it again may
	/// succeed: its connection dropped, its session ended, or it is going away.
	MOQ_RETRY_SAME = 1,
	/// The source lost its route to the content, so only another route continues it.
	MOQ_RETRY_REROUTE = 2,
	/// The answer judged the request or what it carried, so it repeats on every attempt:
	/// refused, not found, malformed, or a local mistake.
	MOQ_RETRY_NEVER = 3,
}

/// A protocol failure a peer sent: scope, verbatim wire code, and recognized kind.
///
/// Filled by [`crate::moq_error_protocol`] after a call returned a negative code. Do not parse
/// [`crate::moq_error`] for this; that string is diagnostics only.
#[repr(C)]
#[derive(Clone, Copy, Debug)]
pub struct moq_protocol_error {
	/// [`moq_error_scope`] discriminant.
	pub scope: u32,
	/// The integer on the wire, kept verbatim.
	pub code: u32,
	/// [`moq_protocol_kind`] discriminant.
	pub kind: u32,
}

/// Status code returned by FFI functions.
///
/// Negative values indicate errors, zero indicates success,
/// and positive values are valid resource handles.
pub type Status = i32;

/// Error types that can occur in the FFI layer.
///
/// Each error variant maps to a specific negative error code
/// returned to C callers.
#[derive(Debug, thiserror::Error, Clone)]
#[non_exhaustive]
pub enum Error {
	/// The rendition's codec, layout, or description was refused before decoding started.
	#[error("unsupported configuration: {0}")]
	UnsupportedConfig(String),

	/// Error from the underlying MoQ protocol layer.
	#[error("moq error: {0}")]
	Moq(#[from] moq_net::Error),

	/// Error from the native helper layer (moq-tokio).
	#[error("native error: {0}")]
	Native(#[from] moq_tokio::Error),

	/// URL parsing error.
	#[error("url error: {0}")]
	Url(String),

	/// UTF-8 string validation error.
	#[error("utf8 error: {0}")]
	Utf8(#[from] std::str::Utf8Error),

	/// Connection establishment error.
	#[error("connect error: {0}")]
	Connect(Arc<anyhow::Error>),

	/// Null or invalid pointer passed from C.
	#[error("invalid pointer")]
	InvalidPointer,

	/// Invalid resource ID.
	#[error("invalid id")]
	InvalidId,

	/// Resource not found.
	#[error("not found")]
	NotFound,

	/// Session task not found.
	#[error("session not found")]
	SessionNotFound,

	/// Origin producer not found.
	#[error("origin not found")]
	OriginNotFound,

	/// Announcement not found.
	#[error("announcement not found")]
	AnnouncementNotFound,

	/// Broadcast not found.
	#[error("broadcast not found")]
	BroadcastNotFound,

	/// Catalog not found.
	#[error("catalog not found")]
	CatalogNotFound,

	/// Media decoder not found.
	#[error("media not found")]
	MediaNotFound,

	/// Track task not found.
	#[error("track not found")]
	TrackNotFound,

	/// Group producer not found.
	#[error("group not found")]
	GroupNotFound,

	/// Frame not found.
	#[error("frame not found")]
	FrameNotFound,

	/// Unknown media format specified.
	#[error("unknown format: {0}")]
	UnknownFormat(String),

	/// Initialization failed (e.g. logging setup).
	#[error("init failed: {0}")]
	InitFailed(Arc<anyhow::Error>),

	/// Buffer was not fully consumed.
	#[error("buffer was not fully consumed")]
	BufferNotConsumed,

	/// Timestamp value overflow.
	#[error("timestamp overflow")]
	TimestampOverflow(#[from] moq_net::TimeOverflow),

	/// Log level parsing error.
	#[error("level error: {0}")]
	Level(String),

	/// Invalid error code conversion.
	#[error("invalid code")]
	InvalidCode,

	/// Panic occurred in Rust code.
	#[error("panic")]
	Panic,

	/// Session is offline.
	#[error("offline")]
	Offline,

	/// Connection was rejected as unauthorized by the server.
	#[error("unauthorized")]
	Unauthorized,

	/// Connection was forbidden by the server.
	#[error("forbidden")]
	Forbidden,

	/// Error from the hang media layer.
	#[error("hang error: {0}")]
	Hang(hang::Error),

	/// Error from the moq-mux consumer layer.
	#[error("mux error: {0}")]
	Mux(#[from] moq_mux::Error),

	/// Index out of bounds.
	#[error("no index")]
	NoIndex,

	/// Null byte found in C string.
	#[error("nul error")]
	NulError(#[from] std::ffi::NulError),

	/// Error from the moq-audio codec layer.
	#[error("audio error: {0}")]
	Audio(#[source] Arc<moq_audio::Error>),

	/// Error from the moq-video codec layer.
	#[error("video error: {0}")]
	Video(#[source] Arc<moq_video::Error>),

	/// Invalid JSON passed for a catalog section.
	#[error("json error: {0}")]
	Json(String),

	/// Error from the moq-json snapshot/stream layer.
	#[error("json track error: {0}")]
	JsonTrack(Arc<moq_json::Error>),

	/// A client configuration value could not be parsed or initialized.
	#[error("invalid config: {0}")]
	InvalidConfig(String),

	/// A catalog rendition named another broadcast, but the broadcast it came from was not
	/// resolved through an origin, so there is nothing to resolve the reference against.
	#[error("unresolvable broadcast reference: {0}")]
	UnresolvableBroadcast(String),

	/// A number was outside the range the call accepts, such as viewer ceilings summing
	/// above what a PROBE target carries.
	#[error("out of range: {0}")]
	OutOfRange(String),

	/// The session or peer does not support the requested operation.
	#[error("unsupported: {0}")]
	Unsupported(String),
}

// A lost track reports the transport code every other consumer does, not a hang failure.
impl From<hang::Error> for Error {
	fn from(err: hang::Error) -> Self {
		match err {
			hang::Error::Moq(e) => Error::Moq(e),
			e => Error::Hang(e),
		}
	}
}

impl From<moq_json::Error> for Error {
	fn from(err: moq_json::Error) -> Self {
		match err {
			moq_json::Error::Net(e) => Error::Moq(e),
			e => Error::JsonTrack(Arc::new(e)),
		}
	}
}

// Dependency errors are flattened to their message so their crates stay out of this crate's
// public API.
impl From<serde_json::Error> for Error {
	fn from(err: serde_json::Error) -> Self {
		Error::Json(err.to_string())
	}
}

impl From<moq_net::InvalidPrefix> for Error {
	fn from(err: moq_net::InvalidPrefix) -> Self {
		Error::InvalidConfig(err.to_string())
	}
}

impl From<url::ParseError> for Error {
	fn from(err: url::ParseError) -> Self {
		Error::Url(err.to_string())
	}
}

// A codec error wrapping a lower layer's reports that layer's code, so a lost track carries its
// protocol code and retry verdict like every other consumer's.
impl From<moq_audio::Error> for Error {
	fn from(err: moq_audio::Error) -> Self {
		match err {
			moq_audio::Error::UnsupportedConfig(reason) => Error::UnsupportedConfig(reason),
			moq_audio::Error::Net(err) => Error::Moq(err),
			moq_audio::Error::Mux(err) => Error::Mux(err),
			moq_audio::Error::Hang(err) => err.into(),
			moq_audio::Error::TimeOverflow(err) => Error::TimestampOverflow(err),
			err => Error::Audio(Arc::new(err)),
		}
	}
}

impl From<moq_video::Error> for Error {
	fn from(err: moq_video::Error) -> Self {
		match err {
			moq_video::Error::UnsupportedConfig(reason) => Error::UnsupportedConfig(reason),
			moq_video::Error::Net(err) => Error::Moq(err),
			moq_video::Error::Mux(err) => Error::Mux(err),
			moq_video::Error::TimeOverflow(err) => Error::TimestampOverflow(err),
			err => Error::Video(Arc::new(err)),
		}
	}
}

impl From<tracing::metadata::ParseLevelError> for Error {
	fn from(err: tracing::metadata::ParseLevelError) -> Self {
		Error::Level(err.to_string())
	}
}

impl Error {
	/// Structured protocol details when this is a session or stream code, not a local failure.
	pub(crate) fn protocol(&self) -> Option<moq_protocol_error> {
		self.net().and_then(protocol_of_net)
	}

	/// What to do after a request failed with this error: moq-net's `Error::retry` verdict.
	///
	/// A failed dial keeps moq-tokio's verdict, so one that can never work (a URL no transport
	/// dials, a refused redirect) gives up. A session not yet up asks again; any other local
	/// failure repeats on every attempt.
	// scan:allow(error-branch, edge): maps errors to the C API's codes and kinds
	pub(crate) fn retry(&self) -> moq_retry {
		let retry = match self {
			Error::Connect(err) => err.downcast_ref::<moq_tokio::Error>().map(moq_tokio::Error::retry),
			_ => self.net().map(moq_net::Error::retry),
		};
		match retry {
			Some(moq_net::Retry::Same) => moq_retry::MOQ_RETRY_SAME,
			Some(moq_net::Retry::Reroute) => moq_retry::MOQ_RETRY_REROUTE,
			Some(_) => moq_retry::MOQ_RETRY_NEVER,
			None if matches!(self, Error::Connect(_) | Error::Offline) => moq_retry::MOQ_RETRY_SAME,
			None => moq_retry::MOQ_RETRY_NEVER,
		}
	}

	/// The moq-net error this one carries, at any depth.
	// scan:allow(error-branch, edge): maps errors to the C API's codes and kinds
	fn net(&self) -> Option<&moq_net::Error> {
		// moq-tokio forwards its moq-net error transparently, which hides it from `source`.
		if let Error::Native(moq_tokio::Error::MoqNet(err)) = self {
			return Some(err);
		}
		std::iter::successors(Some(self as &(dyn std::error::Error + 'static)), |err| err.source())
			.find_map(|err| err.downcast_ref::<moq_net::Error>())
	}
}

// scan:allow(error-branch, edge): maps errors to the C API's codes and kinds
fn protocol_of_net(err: &moq_net::Error) -> Option<moq_protocol_error> {
	match err {
		moq_net::Error::Transport(_) => None,
		moq_net::Error::Session(err) => Some(from_session(err)),
		moq_net::Error::Stream(err) => Some(from_stream(err)),
		// A local write's own refusal, reported as the code a peer's frame would get.
		moq_net::Error::Timestamp(_) => Some(from_stream(&moq_net::StreamError::from(err))),
		_ => None,
	}
}

fn from_session(err: &moq_net::SessionError) -> moq_protocol_error {
	moq_protocol_error {
		scope: moq_error_scope::MOQ_ERROR_SCOPE_SESSION as u32,
		code: err.to_code(),
		kind: session_kind(err) as u32,
	}
}

fn from_stream(err: &moq_net::StreamError) -> moq_protocol_error {
	moq_protocol_error {
		scope: moq_error_scope::MOQ_ERROR_SCOPE_STREAM as u32,
		code: err.to_code(),
		kind: stream_kind(err) as u32,
	}
}

// scan:allow(error-branch, edge): maps errors to the C API's codes and kinds
fn session_kind(err: &moq_net::SessionError) -> moq_protocol_kind {
	use moq_protocol_kind::*;
	match err {
		moq_net::SessionError::Cancel => MOQ_PROTOCOL_KIND_CANCEL,
		moq_net::SessionError::Internal => MOQ_PROTOCOL_KIND_INTERNAL,
		moq_net::SessionError::Unauthorized => MOQ_PROTOCOL_KIND_UNAUTHORIZED,
		moq_net::SessionError::Expired => MOQ_PROTOCOL_KIND_EXPIRED,
		moq_net::SessionError::ProtocolViolation => MOQ_PROTOCOL_KIND_PROTOCOL_VIOLATION,
		moq_net::SessionError::GoawayTimeout => MOQ_PROTOCOL_KIND_GOAWAY_TIMEOUT,
		moq_net::SessionError::Timeout => MOQ_PROTOCOL_KIND_TIMEOUT,
		moq_net::SessionError::Version => MOQ_PROTOCOL_KIND_VERSION,
		moq_net::SessionError::TooManyRequests => MOQ_PROTOCOL_KIND_TOO_MANY_REQUESTS,
		moq_net::SessionError::MalformedAuthToken => MOQ_PROTOCOL_KIND_MALFORMED_AUTH_TOKEN,
		moq_net::SessionError::Unsupported => MOQ_PROTOCOL_KIND_UNSUPPORTED,
		moq_net::SessionError::App(_) => MOQ_PROTOCOL_KIND_APP,
		moq_net::SessionError::Unknown(_) => MOQ_PROTOCOL_KIND_UNKNOWN,
		_ => MOQ_PROTOCOL_KIND_UNKNOWN,
	}
}

// scan:allow(error-branch, edge): maps errors to the C API's codes and kinds
fn stream_kind(err: &moq_net::StreamError) -> moq_protocol_kind {
	use moq_protocol_kind::*;
	match err {
		moq_net::StreamError::Session(_) => MOQ_PROTOCOL_KIND_SESSION_CLOSED,
		moq_net::StreamError::Internal => MOQ_PROTOCOL_KIND_INTERNAL,
		moq_net::StreamError::Cancel => MOQ_PROTOCOL_KIND_CANCEL,
		moq_net::StreamError::DeliveryTimeout => MOQ_PROTOCOL_KIND_DELIVERY_TIMEOUT,
		moq_net::StreamError::ControlTimeout => MOQ_PROTOCOL_KIND_CONTROL_TIMEOUT,
		moq_net::StreamError::GoingAway => MOQ_PROTOCOL_KIND_GOING_AWAY,
		moq_net::StreamError::TooFarBehind => MOQ_PROTOCOL_KIND_TOO_FAR_BEHIND,
		moq_net::StreamError::MalformedTrack => MOQ_PROTOCOL_KIND_MALFORMED_TRACK,
		moq_net::StreamError::NotFound => MOQ_PROTOCOL_KIND_NOT_FOUND,
		moq_net::StreamError::Unroutable => MOQ_PROTOCOL_KIND_UNROUTABLE,
		moq_net::StreamError::Old => MOQ_PROTOCOL_KIND_OLD,
		moq_net::StreamError::Evicted => MOQ_PROTOCOL_KIND_EVICTED,
		moq_net::StreamError::WrongSize => MOQ_PROTOCOL_KIND_WRONG_SIZE,
		moq_net::StreamError::FrameTooLarge => MOQ_PROTOCOL_KIND_FRAME_TOO_LARGE,
		moq_net::StreamError::GroupTooLarge => MOQ_PROTOCOL_KIND_GROUP_TOO_LARGE,
		moq_net::StreamError::TimestampMismatch => MOQ_PROTOCOL_KIND_TIMESTAMP_MISMATCH,
		moq_net::StreamError::Skip => MOQ_PROTOCOL_KIND_SKIP,
		moq_net::StreamError::Unauthorized => MOQ_PROTOCOL_KIND_UNAUTHORIZED,
		moq_net::StreamError::NotSupported => MOQ_PROTOCOL_KIND_UNSUPPORTED,
		moq_net::StreamError::App(_) => MOQ_PROTOCOL_KIND_APP,
		moq_net::StreamError::Unknown(_) => MOQ_PROTOCOL_KIND_UNKNOWN,
		_ => MOQ_PROTOCOL_KIND_UNKNOWN,
	}
}

impl ffi::ReturnCode for Error {
	fn error(&self) -> Option<&Error> {
		Some(self)
	}

	// scan:allow(error-branch, edge): maps errors to the C API's codes and kinds
	fn code(&self) -> i32 {
		match self {
			// A refused request's expiry has no session or stream code, so it gets its own status.
			Error::Moq(moq_net::Error::Expired) => MOQ_ERROR_EXPIRED,
			Error::Moq(moq_net::Error::Stream(moq_net::StreamError::NotSupported)) => MOQ_ERROR_UNSUPPORTED,
			Error::Moq(_) => MOQ_ERROR_MOQ,
			Error::Url(_) => MOQ_ERROR_URL,
			Error::Utf8(_) => MOQ_ERROR_UTF8,
			Error::Connect(_) => MOQ_ERROR_CONNECT,
			Error::InvalidPointer => MOQ_ERROR_INVALID_POINTER,
			Error::InvalidId => MOQ_ERROR_INVALID_ID,
			// Every missing handle shares one code; the message names which.
			Error::NotFound
			| Error::SessionNotFound
			| Error::OriginNotFound
			| Error::AnnouncementNotFound
			| Error::BroadcastNotFound
			| Error::CatalogNotFound
			| Error::MediaNotFound
			| Error::TrackNotFound
			| Error::GroupNotFound
			| Error::FrameNotFound => MOQ_ERROR_NOT_FOUND,
			Error::UnknownFormat(_) => MOQ_ERROR_UNKNOWN_FORMAT,
			Error::InitFailed(_) => MOQ_ERROR_INIT_FAILED,
			Error::TimestampOverflow(_) => MOQ_ERROR_TIMESTAMP_OVERFLOW,
			Error::Level(_) => MOQ_ERROR_LEVEL,
			Error::InvalidCode => MOQ_ERROR_INVALID_CODE,
			Error::Panic => MOQ_ERROR_PANIC,
			Error::Offline => MOQ_ERROR_OFFLINE,
			// A catalog needing a newer reader is an upgrade, not a broken publisher.
			Error::Hang(hang::Error::UnsupportedVersion(_))
			| Error::Mux(moq_mux::Error::Hang(hang::Error::UnsupportedVersion(_))) => MOQ_ERROR_UNSUPPORTED_CATALOG,
			Error::Hang(_) => MOQ_ERROR_HANG,
			Error::NoIndex => MOQ_ERROR_NO_INDEX,
			Error::NulError(_) => MOQ_ERROR_NUL,
			Error::Mux(_) => MOQ_ERROR_MUX,
			Error::Audio(_) => MOQ_ERROR_AUDIO,
			Error::UnsupportedConfig(_) => MOQ_ERROR_UNSUPPORTED_CONFIG,
			Error::BufferNotConsumed => MOQ_ERROR_BUFFER_NOT_CONSUMED,
			Error::Native(moq_tokio::Error::Panic) => MOQ_ERROR_PANIC,
			Error::Native(_) => MOQ_ERROR_NATIVE,
			Error::Unauthorized => MOQ_ERROR_UNAUTHORIZED,
			Error::Forbidden => MOQ_ERROR_FORBIDDEN,
			Error::Video(_) => MOQ_ERROR_VIDEO,
			Error::Json(_) => MOQ_ERROR_JSON,
			Error::JsonTrack(_) => MOQ_ERROR_JSON_TRACK,
			Error::InvalidConfig(_) => MOQ_ERROR_INVALID_CONFIG,
			Error::UnresolvableBroadcast(_) => MOQ_ERROR_UNRESOLVABLE_BROADCAST,
			Error::OutOfRange(_) => MOQ_ERROR_OUT_OF_RANGE,
			Error::Unsupported(_) => MOQ_ERROR_UNSUPPORTED,
		}
	}
}

#[cfg(test)]
mod tests {
	#[test]
	fn setup_refusals_are_distinct_from_later_codec_failures() {
		use crate::ffi::ReturnCode;
		let setup = super::Error::from(moq_audio::Error::UnsupportedConfig("layout".into()));
		assert_eq!(setup.code(), super::MOQ_ERROR_UNSUPPORTED_CONFIG);
		let later = super::Error::from(moq_audio::Error::Unsupported("duration".into()));
		assert_eq!(later.code(), super::MOQ_ERROR_AUDIO);
		let decode = super::Error::from(moq_audio::Error::Decode("packet".into()));
		assert_eq!(decode.code(), super::MOQ_ERROR_AUDIO);
		let setup = super::Error::from(moq_video::Error::UnsupportedConfig("description".into()));
		assert_eq!(setup.code(), super::MOQ_ERROR_UNSUPPORTED_CONFIG);
		let gone = super::Error::from(moq_video::Error::CodecGone("worker".into()));
		assert_eq!(gone.code(), super::MOQ_ERROR_VIDEO);
	}

	#[test]
	fn unsupported_catalog_has_its_own_code() {
		use crate::ffi::ReturnCode;

		let hang = hang::Error::UnsupportedVersion(5);
		assert_eq!(
			super::Error::Hang(hang.clone()).code(),
			super::MOQ_ERROR_UNSUPPORTED_CATALOG
		);
		assert_eq!(
			super::Error::Mux(moq_mux::Error::Hang(hang)).code(),
			super::MOQ_ERROR_UNSUPPORTED_CATALOG
		);
	}

	/// A local write's refused timestamp keeps the kind C callers match.
	#[test]
	fn a_refused_timestamp_keeps_its_protocol_kind() {
		use super::{Error, moq_error_scope, moq_protocol_kind};

		for err in [
			moq_net::Error::from(moq_net::TimestampError::Untimed),
			moq_net::Error::Stream(moq_net::StreamError::TimestampMismatch),
		] {
			let protocol = Error::from(err).protocol().expect("a protocol error");
			assert_eq!(protocol.scope, moq_error_scope::MOQ_ERROR_SCOPE_STREAM as u32);
			assert_eq!(protocol.code, moq_net::StreamError::TimestampMismatch.to_code());
			assert_eq!(
				protocol.kind,
				moq_protocol_kind::MOQ_PROTOCOL_KIND_TIMESTAMP_MISMATCH as u32
			);
		}
	}

	#[test]
	fn named_session_codes_keep_a_known_kind() {
		use super::moq_protocol_kind::*;
		for (code, kind) in [
			(0x0, MOQ_PROTOCOL_KIND_CANCEL),
			(0x1, MOQ_PROTOCOL_KIND_INTERNAL),
			(0x2, MOQ_PROTOCOL_KIND_UNAUTHORIZED),
			(0x3, MOQ_PROTOCOL_KIND_PROTOCOL_VIOLATION),
			(0x7, MOQ_PROTOCOL_KIND_TOO_MANY_REQUESTS),
			(0x10, MOQ_PROTOCOL_KIND_GOAWAY_TIMEOUT),
			(0x11, MOQ_PROTOCOL_KIND_TIMEOUT),
			(0x15, MOQ_PROTOCOL_KIND_VERSION),
			(0x16, MOQ_PROTOCOL_KIND_MALFORMED_AUTH_TOKEN),
			(0x18, MOQ_PROTOCOL_KIND_EXPIRED),
			// Only moq-transport defines these, so they are no kind of ours.
			(0x4, MOQ_PROTOCOL_KIND_UNKNOWN),
			(0x6, MOQ_PROTOCOL_KIND_UNKNOWN),
			(0x8, MOQ_PROTOCOL_KIND_UNKNOWN),
			(0x13, MOQ_PROTOCOL_KIND_UNKNOWN),
			(0x17, MOQ_PROTOCOL_KIND_UNKNOWN),
			(0x19, MOQ_PROTOCOL_KIND_UNKNOWN),
			(0x1b, MOQ_PROTOCOL_KIND_UNKNOWN),
		] {
			let error = super::from_session(&moq_net::SessionError::from_code(code));
			assert_eq!(error.scope, super::moq_error_scope::MOQ_ERROR_SCOPE_SESSION as u32);
			assert_eq!(error.code, code);
			assert_eq!(error.kind, kind as u32, "session code {code:#x}");
		}
	}

	/// Every kind moq-net names reaches C as itself, not `UNKNOWN`.
	#[test]
	fn newer_codes_keep_a_known_kind() {
		use super::moq_protocol_kind::*;
		let session = super::from_session(&moq_net::SessionError::Unsupported);
		assert_eq!(session.kind, MOQ_PROTOCOL_KIND_UNSUPPORTED as u32);
		for (err, kind) in [
			(moq_net::StreamError::ControlTimeout, MOQ_PROTOCOL_KIND_CONTROL_TIMEOUT),
			(moq_net::StreamError::GroupTooLarge, MOQ_PROTOCOL_KIND_GROUP_TOO_LARGE),
			(moq_net::StreamError::Skip, MOQ_PROTOCOL_KIND_SKIP),
			(moq_net::StreamError::NotSupported, MOQ_PROTOCOL_KIND_UNSUPPORTED),
		] {
			assert_eq!(super::from_stream(&err).kind, kind as u32, "{err:?}");
		}
	}

	/// A codec error wrapping a transport failure reports the transport's code, protocol, and
	/// retry verdict, as a raw consumer's would.
	#[test]
	fn codec_errors_unwrap_lower_layers() {
		use crate::ffi::ReturnCode;
		let lost = || moq_net::Error::from(moq_net::StreamError::GoingAway);
		for err in [
			super::Error::from(moq_audio::Error::Net(lost())),
			super::Error::from(moq_video::Error::Net(lost())),
		] {
			assert_eq!(err.code(), super::MOQ_ERROR_MOQ);
			let protocol = err.protocol().expect("a stream code");
			assert_eq!(
				protocol.kind,
				super::moq_protocol_kind::MOQ_PROTOCOL_KIND_GOING_AWAY as u32
			);
			assert_eq!(err.retry(), super::moq_retry::MOQ_RETRY_SAME);
		}
		let muxed = super::Error::from(moq_audio::Error::Mux(moq_mux::Error::Moq(lost())));
		assert_eq!(muxed.code(), super::MOQ_ERROR_MUX);
		assert!(muxed.protocol().is_some(), "found through the mux error's source");
		let hang = super::Error::from(moq_audio::Error::Hang(hang::Error::Moq(lost())));
		assert_eq!(hang.code(), super::MOQ_ERROR_MOQ);
		let overflow = super::Error::from(moq_video::Error::TimeOverflow(moq_net::TimeOverflow));
		assert_eq!(overflow.code(), super::MOQ_ERROR_TIMESTAMP_OVERFLOW);
	}

	/// The verdict is moq-net's wherever its error sits, a dial follows moq-tokio's verdict, and
	/// any other local failure repeats.
	#[test]
	fn retry_follows_moq_net() {
		use super::moq_retry::*;
		for (err, retry) in [
			(
				super::Error::Moq(moq_net::Error::Stream(moq_net::StreamError::Unroutable)),
				MOQ_RETRY_REROUTE,
			),
			(
				super::Error::Moq(moq_net::Error::Stream(moq_net::StreamError::NotFound)),
				MOQ_RETRY_NEVER,
			),
			(
				super::Error::Moq(moq_net::SessionError::Unauthorized.into()),
				MOQ_RETRY_SAME,
			),
			(
				super::Error::Native(moq_net::Error::Stream(moq_net::StreamError::Cancel).into()),
				MOQ_RETRY_SAME,
			),
			(
				super::Error::Connect(std::sync::Arc::new(anyhow::anyhow!("dial"))),
				MOQ_RETRY_SAME,
			),
			(
				super::Error::Connect(std::sync::Arc::new(moq_tokio::Error::ConnectFailed.into())),
				MOQ_RETRY_SAME,
			),
			(
				super::Error::Connect(std::sync::Arc::new(
					moq_tokio::Error::Undialable {
						scheme: "ftp".into(),
						missing: moq_tokio::client::Missing::Transport,
					}
					.into(),
				)),
				MOQ_RETRY_NEVER,
			),
			(
				super::Error::Connect(std::sync::Arc::new(moq_tokio::Error::PinnedRedirect.into())),
				MOQ_RETRY_NEVER,
			),
			(
				super::Error::Connect(std::sync::Arc::new(
					moq_tokio::Error::RefusedRedirect("cross-host".into()).into(),
				)),
				MOQ_RETRY_NEVER,
			),
			(super::Error::Offline, MOQ_RETRY_SAME),
			(super::Error::InvalidPointer, MOQ_RETRY_NEVER),
			(super::Error::Unauthorized, MOQ_RETRY_NEVER),
		] {
			assert_eq!(err.retry(), retry, "{err:?}");
		}
	}

	#[test]
	fn session_limit_has_a_known_kind() {
		let error = super::from_session(&moq_net::SessionError::TooManyRequests);
		assert_eq!(error.scope, super::moq_error_scope::MOQ_ERROR_SCOPE_SESSION as u32);
		assert_eq!(error.code, moq_net::SessionError::TooManyRequests.to_code());
		assert_eq!(
			error.kind,
			super::moq_protocol_kind::MOQ_PROTOCOL_KIND_TOO_MANY_REQUESTS as u32
		);
	}

	/// A relay that found its upstream malformed says so, apart from a relay bug's INTERNAL_ERROR.
	#[test]
	fn received_malformed_track_keeps_its_kind() {
		let error = super::Error::Moq(moq_net::StreamError::MalformedTrack.into())
			.protocol()
			.expect("a stream code");
		assert_eq!(error.scope, super::moq_error_scope::MOQ_ERROR_SCOPE_STREAM as u32);
		assert_eq!(error.code, 0x12);
		assert_eq!(
			error.kind,
			super::moq_protocol_kind::MOQ_PROTOCOL_KIND_MALFORMED_TRACK as u32
		);
	}
}
