use crate::{Timestamp, Usable, coding};

/// A code sent when terminating the session.
///
/// moq-lite's session registry, which reuses moq-transport's value for each code the two
/// share; 64+ are the application's. The stream registry is [`StreamError`] and the two
/// are disjoint, so the same integer means different things in each.
///
/// Every variant is a code moq-lite assigns, and round-trips through
/// [`to_code`](Self::to_code) and [`from_code`](Self::from_code). A code moq-lite does not
/// assign, including those only moq-transport defines, is [`Unknown`](Self::Unknown) with
/// its number. Codes 32 through 47 are reserved and have no assigned meaning.
#[derive(thiserror::Error, Debug, Clone, PartialEq, Eq)]
#[non_exhaustive]
pub enum SessionError {
	/// Ending the session normally, with no error.
	#[error("no error")]
	Cancel,

	/// Something went wrong that isn't worth a dedicated code.
	#[error("internal error")]
	Internal,

	/// The peer's token does not grant the requested path or operation. Retrying with the
	/// same credentials will fail again.
	#[error("unauthorized")]
	Unauthorized,

	/// The peer's token has expired. Retrying with refreshed credentials may succeed.
	#[error("authorization token expired")]
	Expired,

	/// The peer broke a protocol rule; the session is unusable.
	#[error("protocol violation")]
	ProtocolViolation,

	/// The peer went past what the session allows, such as more announcements than its
	/// `crate::session::Limits`.
	#[error("too many requests")]
	TooManyRequests,

	/// The peer did not close within the GOAWAY drain deadline.
	#[error("goaway timeout")]
	GoawayTimeout,

	/// A control message took too long.
	#[error("control message timeout")]
	Timeout,

	/// No version could be negotiated.
	#[error("version negotiation failed")]
	Version,

	/// The peer's token could not be parsed. Retrying with the same token will fail again.
	#[error("malformed auth token")]
	MalformedAuthToken,

	/// An application-chosen code, offset into the 64+ range on the wire.
	#[error("app code={0}")]
	App(u16),

	/// A code moq-lite does not assign, kept verbatim: one this version does not recognize,
	/// or one only moq-transport defines.
	#[error("unknown code={0}")]
	Unknown(u32),

	/// The peer cannot support the requested feature, token, or grant.
	#[error("not supported")]
	Unsupported,
}

impl SessionError {
	/// The code moq-lite sends for this error.
	// scan:allow(error-branch, wire): the registered code each error is sent as
	pub fn to_code(&self) -> u32 {
		match self {
			Self::Cancel => 0x0,
			Self::Internal => 0x1,
			Self::Unauthorized => 0x2,
			Self::Expired => 0x18,
			Self::ProtocolViolation => 0x3,
			Self::TooManyRequests => 0x7,
			Self::GoawayTimeout => 0x10,
			Self::Timeout => 0x11,
			Self::Version => 0x15,
			Self::MalformedAuthToken => 0x16,
			Self::Unsupported => 0x30,
			Self::App(app) => *app as u32 + 64,
			Self::Unknown(code) => *code,
		}
	}

	/// Decode a code from moq-lite's registry.
	///
	/// Unlike a raw peer code, the registered ones are specified, so decoding them is a
	/// wire contract rather than an assumption. Anything unregistered stays
	/// [`Self::Unknown`], including the reserved 32-47 and the codes only moq-transport
	/// defines.
	pub fn from_code(code: u32) -> Self {
		match code {
			0x0 => Self::Cancel,
			0x1 => Self::Internal,
			0x2 => Self::Unauthorized,
			0x18 => Self::Expired,
			0x3 => Self::ProtocolViolation,
			0x7 => Self::TooManyRequests,
			0x10 => Self::GoawayTimeout,
			0x11 => Self::Timeout,
			0x15 => Self::Version,
			0x16 => Self::MalformedAuthToken,
			0x30 => Self::Unsupported,
			code @ 64.. => match u16::try_from(code - 64) {
				Ok(app) => Self::App(app),
				Err(_) => Self::Unknown(code),
			},
			code => Self::Unknown(code),
		}
	}
}

/// A code sent when resetting a stream, or refusing to receive one.
///
/// The counterpart to [`SessionError`], and a disjoint space: a stream reset of 0 is
/// [`Internal`](Self::Internal), not a cancellation ([`Cancel`](Self::Cancel) is 1).
///
/// Conditions the shared codes don't cover are assigned in moq-lite's own 48-63 range and
/// round-trip like any other registered code. 32 through 47 is reserved: nothing is sent
/// there and a received one stays [`Unknown`](Self::Unknown).
#[derive(thiserror::Error, Debug, Clone, PartialEq, Eq)]
#[non_exhaustive]
pub enum StreamError {
	/// The session ended, taking this stream with it.
	///
	/// The specific [`SessionError`] is local only: the two registries are disjoint, so
	/// this encodes to a single `SESSION_CLOSED` and the peer learns the reason from the
	/// session close itself.
	#[error("session closed: {0}")]
	Session(#[from] SessionError),

	/// Something went wrong that isn't worth a dedicated code.
	#[error("internal error")]
	Internal,

	/// The sender is done with this stream, not failing. A routine unsubscribe.
	#[error("cancelled")]
	Cancel,

	/// The content missed its delivery deadline.
	#[error("delivery timeout")]
	DeliveryTimeout,

	/// The request asks what the publisher can't serve on this track.
	#[error("not supported")]
	NotSupported,

	/// A control request took too long to be answered. The stream counterpart to
	/// [`SessionError::Timeout`], which covers the same condition at session scope.
	#[error("control timeout")]
	ControlTimeout,

	/// The session is going away (a GOAWAY was received).
	#[error("going away")]
	GoingAway,

	/// The reader fell too far behind and content was dropped to catch up.
	#[error("too far behind")]
	TooFarBehind,

	/// The track's content could not be parsed, or a track asked for again was accepted with
	/// info other than what its readers already hold.
	#[error("malformed track")]
	MalformedTrack,

	/// The requested broadcast or track does not exist at the peer.
	#[error("not found")]
	NotFound,

	/// The broadcast is neither announced nor served, so there is no route to it.
	#[error("unroutable")]
	Unroutable,

	/// The group was superseded by a newer group and dropped.
	#[error("old")]
	Old,

	/// The group, or the frames a reader still needed from its front, was dropped under
	/// memory pressure. Unlike [`Old`](Self::Old) it was still current, so it can be
	/// re-fetched.
	#[error("evicted")]
	Evicted,

	/// A frame's payload length disagreed with its declared size.
	#[error("wrong frame size")]
	WrongSize,

	/// A frame declared a payload larger than the receiver accepts.
	#[error("frame too large")]
	FrameTooLarge,

	/// A peer aborted a group it could not make room for. A group here always makes room
	/// by shedding its front, since each frame's size is checked alone.
	#[error("group too large")]
	GroupTooLarge,

	/// A frame's timestamp doesn't fit its track: missing on a timed track, present on an
	/// untimed one, out of range for the track's timescale, or starting a group earlier
	/// than the group before it.
	#[error("frame timestamp doesn't fit its track")]
	TimestampMismatch,

	/// The publisher declared that no group will ever exist at these starts.
	///
	/// A Group Stream reset code. On lite-07 `SUBSCRIBE_SKIP`, which carries no code, declares the
	/// same verdict: final, cacheable emptiness that ends no reader.
	#[error("skipped")]
	Skip,

	/// The grant does not cover this subscription, fetch, or announcement, or no longer
	/// does. Unlike [`SessionError::Unauthorized`], the session stays up.
	#[error("unauthorized")]
	Unauthorized,

	/// An application-chosen code, offset into the 64+ range on the wire.
	#[error("app code={0}")]
	App(u16),

	/// A code this version does not recognize, kept verbatim.
	#[error("unknown code={0}")]
	Unknown(u32),
}

impl StreamError {
	/// The integer sent on the wire.
	// scan:allow(error-branch, wire): the registered code each error is sent as
	pub fn to_code(&self) -> u32 {
		match self {
			Self::Internal => 0x0,
			Self::Cancel => 0x1,
			Self::DeliveryTimeout => 0x2,
			// Flattened: the session registry is disjoint, so the specific reason
			// doesn't fit here and travels on the session close instead.
			Self::Session(_) => 0x3,
			Self::GoingAway => 0x4,
			Self::TooFarBehind => 0x5,
			Self::MalformedTrack => 0x12,
			Self::ControlTimeout => 0x31,
			Self::GroupTooLarge => 0x32,
			Self::NotFound => 0x33,
			Self::Old => 0x34,
			Self::Evicted => 0x35,
			Self::Unroutable => 0x36,
			Self::WrongSize => 0x37,
			Self::FrameTooLarge => 0x38,
			Self::NotSupported => 0x30,
			Self::TimestampMismatch => 0x39,
			Self::Skip => 0x3a,
			Self::Unauthorized => 0x3b,
			Self::App(app) => *app as u32 + 64,
			Self::Unknown(code) => *code,
		}
	}

	/// Decode a code received off the wire.
	///
	/// Only the registered codes decode; anything else, the reserved 32-47 range included,
	/// stays [`Unknown`](Self::Unknown) rather than being given a meaning the draft does
	/// not assign.
	///
	/// `SESSION_CLOSED` decodes to `Session(SessionError::Internal)`: the peer's actual
	/// session code is not on this stream, so the specific reason is unknown here.
	pub fn from_code(code: u32) -> Self {
		match code {
			0x0 => Self::Internal,
			0x1 => Self::Cancel,
			0x2 => Self::DeliveryTimeout,
			0x3 => Self::Session(SessionError::Internal),
			0x4 => Self::GoingAway,
			0x5 => Self::TooFarBehind,
			0x12 => Self::MalformedTrack,
			0x30 => Self::NotSupported,
			0x31 => Self::ControlTimeout,
			0x32 => Self::GroupTooLarge,
			0x33 => Self::NotFound,
			0x34 => Self::Old,
			0x35 => Self::Evicted,
			0x36 => Self::Unroutable,
			0x37 => Self::WrongSize,
			0x38 => Self::FrameTooLarge,
			0x39 => Self::TimestampMismatch,
			0x3a => Self::Skip,
			0x3b => Self::Unauthorized,
			code @ 64.. => match u16::try_from(code - 64) {
				Ok(app) => Self::App(app),
				Err(_) => Self::Unknown(code),
			},
			code => Self::Unknown(code),
		}
	}
}

/// Why a track refused the timestamp of a local write, wrapped by [`Error::Timestamp`].
///
/// The write changed nothing, except that a streamed frame
/// ([`group::Producer::create_frame`](crate::group::Producer::create_frame)) or an end
/// ([`group::Producer::finish_at`](crate::group::Producer::finish_at)) takes its group with it.
/// Every timestamp is in the track's timescale, so one built at a finer scale reads as the
/// tick it rounded down to.
#[derive(thiserror::Error, Debug, Clone, PartialEq, Eq)]
#[non_exhaustive]
pub enum TimestampError {
	/// A group starts at or before the newest group, or inside the span of the group below it.
	/// Two reads of a clock can land on one tick of a coarse timescale.
	#[error(
		"a group can't start at {start:?}{}: stamp it at or after {}",
		.newest.map(|newest| format!(", with the newest group at {newest:?}")).unwrap_or_default(),
		Usable(*.lowest)
	)]
	Start {
		/// The refused start.
		start: Timestamp,
		/// The start of the newest group the write had to follow, or `None` when the track only
		/// skipped starts.
		newest: Option<Timestamp>,
		/// The lowest start an append still takes. For a group created out of order, the lowest
		/// one past the group below.
		lowest: Timestamp,
	},

	/// A frame is below the frame before it. A group's timestamps never decrease, so a stream
	/// with B-frames stamps decode time.
	#[error("a frame can't go back to {timestamp:?}: stamp it at or after the previous frame's {}", Usable(*.latest))]
	Frame {
		/// The refused timestamp.
		timestamp: Timestamp,
		/// The previous frame's timestamp.
		latest: Timestamp,
	},

	/// A group's end is below its start or its latest frame.
	#[error("a group can't end at {end:?}: end it at or after {}", Usable(*.latest))]
	End {
		/// The refused end.
		end: Timestamp,
		/// The group's latest frame, or its start when it holds none.
		latest: Timestamp,
	},

	/// A frame, start, or end runs into the group above it, whose start bounds the groups below.
	#[error("{timestamp:?} runs into the next group: stay below its start at {next:?}")]
	Next {
		/// The refused timestamp.
		timestamp: Timestamp,
		/// The start of the group above.
		next: Timestamp,
	},

	/// A frame is not at its group's key: the first frame of a group created by key, or any
	/// frame of a group on an untimed track.
	#[error("a frame at {timestamp:?} doesn't match its group's key: stamp it at {}", Usable(*.key))]
	Key {
		/// The refused timestamp.
		timestamp: Timestamp,
		/// The group's key.
		key: Timestamp,
	},

	/// The timestamp has a scale, but the track has none.
	#[error("the track is untimed: use an unscaled timestamp, or create the track with a timescale")]
	Untimed,

	/// The timestamp has no scale, but the track has one.
	#[error("the track is timed: use a timestamp with a scale, or create the track without a timescale")]
	Unscaled,

	/// The track's timescale can't hold the timestamp.
	#[error("the timestamp is out of range for the track's timescale: use a smaller timestamp or a coarser timescale")]
	Overflow,
}

/// Failures in this crate, both local conditions and codes received off the wire.
///
/// A condition a registry names is [`Self::Session`] or [`Self::Stream`], whichever side
/// found it: a cancelled read and a peer's CANCELLED reset are both
/// `Stream(StreamError::Cancel)`. A clean close, whichever side closed it, is
/// `Session(SessionError::Cancel)` from `Session::closed`, and a stream reads it as
/// `Stream(StreamError::Session(SessionError::Cancel))`: to the stream that is the session
/// failing under it.
/// The flat variants are conditions only this side can find, such as [`Self::Lagged`],
/// which is distinct from a peer’s TOO_FAR_BEHIND reset. A routed reader can recover either.
/// So is [`Self::Timestamp`], a local write its track refused: a peer's frame that doesn't fit
/// its track is `Stream(StreamError::TimestampMismatch)`, as is what readers of the group see.
/// [`Self::Remote`] is an unrecognized request-rejection code (the IETF request registry),
/// not a session or stream unknown.
///
/// The two registries are the wire. Mapping a local condition onto a code is
/// [`SessionError::from`] / [`StreamError::from`].
#[derive(thiserror::Error, Debug, Clone)]
#[non_exhaustive]
pub enum Error {
	/// The underlying QUIC/WebTransport connection failed; carries the backend's message.
	#[error("transport: {0}")]
	Transport(String),

	/// A message off the wire could not be parsed.
	#[error(transparent)]
	Decode(#[from] coding::DecodeError),

	/// A known stream type arrived where this version or state does not allow it. Closes
	/// the session as a protocol violation, or resets just the stream when it can be
	/// refused on its own.
	#[error("unexpected stream type")]
	UnexpectedStream,

	/// An integer was too large for the QUIC varint range.
	#[error(transparent)]
	BoundsExceeded(#[from] coding::BoundsExceeded),

	/// A string is not a valid path, such as one with an empty segment.
	#[error(transparent)]
	Path(crate::path::Error),

	/// A duplicate ID was used
	// The broadcast/track is a duplicate
	#[error("duplicate")]
	Duplicate,

	/// A group was created at a key its track declared skipped: a skip says the
	/// key will never be produced, so it is final. See `group::Producer::skip`.
	#[error("key was skipped")]
	Skipped,

	/// It took too long to open or transmit a stream.
	#[error("timeout")]
	Timeout,

	/// A range is empty, lies beyond the published objects, or ends at the oldest group.
	#[error("invalid fetch range")]
	InvalidRange,

	/// The authorization token has expired and can be refreshed.
	#[error("authorization token expired")]
	Expired,

	/// This side found the peer breaking a protocol rule. Distinct from a session closed with
	/// [`SessionError::ProtocolViolation`]: the session may serve on, so it is never retried.
	#[error("protocol violation")]
	ProtocolViolation,

	/// This side found the peer past its `crate::session::Limits`, such as too many
	/// announcements. Distinct from a session closed with [`SessionError::TooManyRequests`].
	#[error("too many requests")]
	TooManyRequests,

	/// Version negotiation failed, or the negotiated version lacks a requested feature
	/// (e.g. a FETCH against a version without fetch support). Distinct from a session closed
	/// with [`SessionError::Version`].
	#[error("unsupported versions")]
	Version,

	/// This side found a frame's payload length disagreeing with its declared size. Distinct
	/// from a stream the peer reset with [`StreamError::WrongSize`].
	#[error("wrong frame size")]
	WrongSize,

	/// This side could not parse the track's content. Distinct from a stream the peer reset
	/// with [`StreamError::MalformedTrack`], which costs only that stream.
	#[error("malformed track")]
	MalformedTrack,

	/// This session is going away (a GOAWAY was received or sent); new subscribe and
	/// announce-interest requests are rejected while existing subscriptions keep flowing.
	/// Distinct from a request the peer refused with [`StreamError::GoingAway`].
	#[error("going away")]
	GoingAway,

	/// A valid message arrived in a state where it is not allowed.
	#[error("unexpected message")]
	UnexpectedMessage,

	/// A message could not be serialized for the negotiated version.
	#[error(transparent)]
	Encode(#[from] coding::EncodeError),

	/// The peer offered an ALPN this endpoint doesn't recognize, so no version could be
	/// negotiated. A connect-time error.
	#[error("unknown ALPN: {0}")]
	UnknownAlpn(String),

	/// The producer was dropped without finishing, so the content is incomplete,
	/// with no cause to report. A track's reader sees it only when no request handler can serve
	/// the track again, when the producer that served such a request drops too before another
	/// reader joins, or when the next producer could not continue it (a JSON log or window): a
	/// track nobody wants ends cleanly when its last producer drops.
	#[error("dropped without finishing")]
	Dropped,

	/// The handle was already closed by this side.
	#[error("closed")]
	Closed,

	/// The reader asked for a frame the group never held: below
	/// `crate::group::Producer::start_at`. Named from the consumer's side; distinct
	/// from `Stream(StreamError::Evicted)`, for frames the group held but shed from its front or
	/// dropped whole under memory pressure.
	#[error("lagged")]
	Lagged,

	/// A session-scoped protocol error, with its registry and verbatim code.
	///
	/// Produced by [`from_transport`](Self::from_transport) for a session close, and by
	/// converting a [`SessionError`].
	#[error(transparent)]
	Session(SessionError),

	/// A stream-scoped protocol error, with its registry and verbatim code.
	///
	/// The stream counterpart to [`Self::Session`], whether a peer sent it or this side found
	/// it (a cancelled read, a missing track). The two registries are disjoint, so the same
	/// integer is a different failure in each.
	#[error(transparent)]
	Stream(StreamError),

	/// An unrecognized request-rejection code (the IETF request registry).
	///
	/// Session and stream unknowns are [`Self::Session`] / [`Self::Stream`], not this.
	#[error("remote error: code={0}")]
	Remote(u32),
	/// The underlying connection reached its transport idle deadline.
	#[error("transport idle timeout")]
	IdleTimeout,

	/// A lite-07 subscription could not open its streams: bidirectional stream credit, the peer's
	/// or our own, stopped returning because open subscriptions hold it. Other versions wait.
	#[error("insufficient bidirectional stream credit")]
	StreamCredit,

	/// The track refused a local write's timestamp, which says how to fix it. Distinct from
	/// [`StreamError::TimestampMismatch`], a peer's frame that doesn't fit its track.
	#[error(transparent)]
	Timestamp(#[from] TimestampError),
}

impl Error {
	/// The session-scoped protocol error, if this is one.
	pub fn session(&self) -> Option<&SessionError> {
		match self {
			Self::Session(err) => Some(err),
			_ => None,
		}
	}

	/// The stream-scoped protocol error, if this is one, whichever side found it.
	pub fn stream(&self) -> Option<&StreamError> {
		match self {
			Self::Stream(err) => Some(err),
			_ => None,
		}
	}

	/// Convert a transport error into an [Error], decoding session close and stream reset
	/// codes through their respective registries.
	///
	/// The two spaces are disjoint, so which one applies depends on what failed: a session
	/// close decodes via [`SessionError::from_code`], a stream reset via
	/// [`StreamError::from_code`]. Reading a stream reset with the session table (or the
	/// reverse) silently mistranslates, since e.g. 0 is "no error" for a session but an
	/// internal error for a stream.
	///
	/// Without either code, the transport's [`close_kind`](crate::transport::Error::close_kind)
	/// decides: an idle timeout is [`Error::IdleTimeout`], a local close is
	/// `Error::Session(SessionError::Cancel)`, and anything else is [`Error::Transport`].
	pub fn from_transport(err: impl crate::transport::Error) -> Self {
		if let Some((code, _reason)) = err.session_error() {
			return SessionError::from_code(code).into();
		}

		if let Some(code) = err.stream_error() {
			return StreamError::from_code(code).into();
		}

		match err.close_kind() {
			crate::transport::CloseKind::IdleTimeout => Self::IdleTimeout,
			crate::transport::CloseKind::Evicted => Self::Stream(StreamError::Evicted),
			// A connection ending must not become the model's clean end-of-content.
			crate::transport::CloseKind::Closed => SessionError::Cancel.into(),
			_ => Self::Transport(err.to_string()),
		}
	}

	/// What to do after a request failed with this error: ask the same source again, find
	/// another route, or give up. Mirrors `retry` in `js/net/src/error.ts`.
	///
	/// A session closing, whatever its code, is the route failing to deliver: whether the
	/// session comes back is the connection's call, not the request's.
	pub fn retry(&self) -> Retry {
		match self {
			Self::Stream(StreamError::Unroutable) => Retry::Reroute,
			Self::Transport(_)
			| Self::IdleTimeout
			| Self::Session(_)
			| Self::GoingAway
			| Self::Dropped
			| Self::Closed
			| Self::Stream(
				StreamError::Session(_)
				| StreamError::Internal
				| StreamError::Cancel
				| StreamError::GoingAway
				| StreamError::ControlTimeout,
			) => Retry::Same,
			_ => Retry::Never,
		}
	}

	/// Whether the peer closed the session only for lack of capacity
	/// ([`SessionError::TooManyRequests`]), so the same dial may succeed once some frees up. A
	/// reconnect policy backs off on it even before its first session. Mirrors `busy` in
	/// `js/net/src/error.ts`.
	pub fn busy(&self) -> bool {
		matches!(self, Self::Session(SessionError::TooManyRequests))
	}

	/// Whether asking again may succeed, on this route or another.
	pub(crate) fn retryable(&self) -> bool {
		self.retry() != Retry::Never
	}

	/// Whether the session carrying the request is ending, rather than one stream failing on a
	/// session that serves on: only then does another route take over. Mirrors `closing` in
	/// `js/net/src/resume.ts`.
	pub(crate) fn closing(&self) -> bool {
		matches!(
			self,
			Self::Transport(_)
				| Self::IdleTimeout
				| Self::Session(_)
				| Self::GoingAway
				| Self::Stream(StreamError::Session(_) | StreamError::GoingAway)
		)
	}

	/// Whether a source lost its route to the content: only another route continues it.
	pub(crate) fn unroutable(&self) -> bool {
		self.retry() == Retry::Reroute
	}

	/// Whether the peer failed one stream on a session that serves on, so no route change follows.
	/// A request dropped here is not one: its session may be going away.
	pub(crate) fn stream_failed(&self) -> bool {
		matches!(self, Self::Stream(_)) && self.transient() && !self.closing()
	}

	/// This error as the failure of more than one group, such as a subscription's: SKIP is the
	/// publisher's word on a single group ([`StreamError::Skip`]), so passed on by the track it
	/// would name every other group open there as never produced. Mirrors `beyondGroup` in
	/// `js/net/src/error.ts`.
	pub(crate) fn beyond_group(self) -> Self {
		match self {
			Self::Stream(StreamError::Skip) => Self::Stream(StreamError::Internal),
			err => err,
		}
	}

	/// A refused timestamp as the code it has on the wire, for content a peer sent and for the
	/// readers of a group it ends: they see the same error whichever side wrote it.
	pub(crate) fn wire_timestamp(self) -> Self {
		match self {
			Self::Timestamp(_) => Self::Stream(StreamError::TimestampMismatch),
			err => err,
		}
	}

	/// Whether the same source may deliver a fresh copy.
	pub(crate) fn transient(&self) -> bool {
		self.retry() == Retry::Same
	}
}

/// What a caller does after a request fails, as [`Error::retry`] answers it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[non_exhaustive]
pub enum Retry {
	/// The source failed to deliver rather than judging the request, so asking it again may
	/// succeed: its connection dropped, its session ended, or it is going away.
	Same,

	/// The source lost its route to the content, so only another route continues it. Asking
	/// the same source again can only replace the withdrawal's cause with a refusal.
	Reroute,

	/// The answer judged the request or what it carried, so it repeats on every attempt:
	/// refused, not found, or malformed.
	Never,
}

/// Preserve the session registry when carrying a protocol error.
impl From<SessionError> for Error {
	fn from(err: SessionError) -> Self {
		Self::Session(err)
	}
}

/// Preserve the stream registry when carrying a protocol error.
impl From<StreamError> for Error {
	fn from(err: StreamError) -> Self {
		Self::Stream(err)
	}
}

/// Lets an entry point taking `impl TryInto<Path, Error: Into<Error>>` accept a `Path` too.
impl From<std::convert::Infallible> for Error {
	fn from(never: std::convert::Infallible) -> Self {
		match never {}
	}
}

/// Which session code to send for a local error.
///
/// Lossy on purpose: [`Error`] describes what went wrong locally, while the registry is what
/// the peer can act on. A stream code reaching a session close keeps its meaning only for a
/// cancel or a refused grant; anything else stream-scoped there is a bug on our side, so it
/// degrades to [`SessionError::Internal`] rather than inventing a code.
impl From<&Error> for SessionError {
	fn from(err: &Error) -> Self {
		match err {
			Error::Session(err) | Error::Decode(coding::DecodeError::Session(err)) => err.clone(),
			// App codes share the 64+ range in both registries.
			Error::Stream(StreamError::App(app)) => Self::App(*app),
			// Ending a request and losing its grant mean the same to a session.
			Error::Stream(StreamError::Cancel) | Error::Closed | Error::GoingAway => Self::Cancel,
			Error::Stream(StreamError::Unauthorized) => Self::Unauthorized,
			Error::Stream(StreamError::NotSupported) => Self::Unsupported,
			// Any other stream-scoped code has no meaning in this registry; don't forward the number.
			Error::Stream(_) => Self::Internal,
			Error::Expired => Self::Expired,
			Error::Version | Error::UnknownAlpn(_) => Self::Version,
			Error::TooManyRequests => Self::TooManyRequests,
			Error::Timeout => Self::Timeout,
			Error::ProtocolViolation
			| Error::WrongSize
			| Error::UnexpectedMessage
			| Error::UnexpectedStream
			| Error::Duplicate
			| Error::Skipped
			| Error::Decode(_)
			| Error::Encode(_)
			| Error::BoundsExceeded(_)
			| Error::Path(_) => Self::ProtocolViolation,
			// A code we did not recognize, so we cannot say which space it came from.
			// Forwarding it into this one risks landing on a value that IS registered here
			// (a session 0x4 would become the stream's GOING_AWAY), and the draft already
			// says an unrecognized code is an unspecified error. Send that instead.
			Error::Remote(_) => Self::Internal,
			// Our own transport failed: there is no code to say so.
			Error::Transport(_) | Error::IdleTimeout => Self::Internal,
			// Stream-scoped conditions have no session code.
			Error::StreamCredit | Error::Lagged | Error::InvalidRange | Error::MalformedTrack | Error::Timestamp(_) => {
				Self::Internal
			}
			// A local drop has no dedicated wire code.
			Error::Dropped => Self::Internal,
		}
	}
}

/// Which stream code to send for a local error.
///
/// Session-scoped conditions route through [`StreamError::Session`], which flattens to
/// `SESSION_CLOSED` on the wire.
impl From<&Error> for StreamError {
	fn from(err: &Error) -> Self {
		match err {
			Error::Stream(err) => err.clone(),
			// App codes share the 64+ range in both registries.
			Error::Session(SessionError::App(app)) => Self::App(*app),
			// A stream that can still be reset outlived the session that failed, so that was
			// another one: the route this stream was served through. The path lost its route;
			// this session is fine, and the failed session's code means nothing here.
			Error::Session(_) | Error::Transport(_) | Error::IdleTimeout => Self::Unroutable,
			Error::Closed => Self::Cancel,
			Error::Decode(coding::DecodeError::Session(err)) => Self::Session(err.clone()),
			Error::Lagged => Self::TooFarBehind,
			// Losing access ends this stream, not the session. A request can expire on its
			// own (REQUEST_ERROR 0x5), and the stream registry has no expiry code.
			Error::Expired => Self::Unauthorized,
			Error::Timeout => Self::DeliveryTimeout,
			Error::WrongSize => Self::WrongSize,
			Error::Timestamp(_) => Self::TimestampMismatch,
			Error::GoingAway => Self::GoingAway,
			// Our own parse failure is, from the peer's side, a malformed track.
			Error::Decode(_) | Error::BoundsExceeded(_) | Error::Path(_) | Error::MalformedTrack => {
				Self::MalformedTrack
			}
			// See the SessionError impl: an unregistered code carries no registry, so
			// re-sending the number could mistranslate it.
			Error::Remote(_) => Self::Internal,
			// Session-scoped: the peer learns the detail from the session close.
			// A stream refused on its own is not a session failure, so it does not claim
			// SESSION_CLOSED; there is no stream-scoped PROTOCOL_VIOLATION to send instead.
			Error::UnexpectedStream => Self::Internal,
			Error::Version
			| Error::UnknownAlpn(_)
			| Error::TooManyRequests
			| Error::Duplicate
			| Error::Skipped
			| Error::ProtocolViolation
			| Error::UnexpectedMessage => Self::Session(SessionError::from(err)),
			// No stream code says so: a fault on our own side.
			Error::StreamCredit | Error::InvalidRange | Error::Encode(_) => Self::Internal,
			// A local drop has no dedicated wire code.
			Error::Dropped => Self::Internal,
		}
	}
}

impl crate::transport::Error for Error {
	// scan:allow(error-branch, wire): the transport kind each error closes as
	fn close_kind(&self) -> crate::transport::CloseKind {
		match self {
			Self::IdleTimeout => crate::transport::CloseKind::IdleTimeout,
			// Closed also ends model handles and virtual streams, not just connections.
			_ => crate::transport::CloseKind::Transport,
		}
	}
	fn session_error(&self) -> Option<(u32, String)> {
		None
	}
}

/// A [`Result`](std::result::Result) with this crate's [`Error`].
pub type Result<T> = std::result::Result<T, Error>;

#[cfg(test)]
mod tests;
