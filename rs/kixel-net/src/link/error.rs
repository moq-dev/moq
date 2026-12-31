use std::borrow::Cow;

use crate::{auth, goaway, route, transport};

/// Why a link closed, as its transport's session close carries it.
///
/// Codes below `0x40` are the protocol's; the rest are the application's.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct CloseCode(pub u32);

impl CloseCode {
	/// A clean close.
	pub const NO_ERROR: Self = Self(0x0);
	/// The closing end failed.
	pub const INTERNAL_ERROR: Self = Self(0x1);
	/// The peer may not use the link, or no longer the way it does.
	pub const UNAUTHORIZED: Self = Self(0x2);
	/// The peer broke the protocol.
	pub const PROTOCOL_VIOLATION: Self = Self(0x3);
	/// The peer made the closing end hold more than it allows.
	pub const TOO_MANY_REQUESTS: Self = Self(0x7);
	/// The peer outstayed a GOAWAY.
	pub const GOAWAY_TIMEOUT: Self = Self(0x10);
	/// The peer left a control message unanswered or unread for too long.
	pub const CONTROL_MESSAGE_TIMEOUT: Self = Self(0x11);
	/// The credential could not be read.
	pub const MALFORMED_CREDENTIAL: Self = Self(0x16);
	/// The credential expired, so a fresh one may do.
	pub const EXPIRED_CREDENTIAL: Self = Self(0x18);
	/// The closing end does not support what the peer needs.
	pub const NOT_SUPPORTED: Self = Self(0x30);
}

/// Why one stream of a link was reset or stopped. A separate registry from [`CloseCode`].
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct ResetCode(pub u32);

impl ResetCode {
	/// The resetting end failed.
	pub const INTERNAL_ERROR: Self = Self(0x0);
	/// The resetting end no longer wants the stream.
	pub const CANCELLED: Self = Self(0x1);
	/// The link is closing.
	pub const SESSION_CLOSED: Self = Self(0x3);
	/// A grant that covered the stream no longer does.
	pub const UNAUTHORIZED: Self = Self(0x3b);
	/// The resetting end does not know the stream's type, or runs no service for it.
	pub const NOT_SUPPORTED: Self = Self(0x30);
}

/// Why a link, or something asked of it, failed.
#[derive(Clone, Debug, thiserror::Error)]
#[non_exhaustive]
pub enum Error {
	/// Either end closed the link.
	#[error("link closed: code={:#x} reason={reason:?}", code.0)]
	#[non_exhaustive]
	Closed {
		/// Why it closed.
		code: CloseCode,
		/// What the closing end said of it.
		reason: String,
	},
	/// The transport failed.
	#[error("transport failed: {0}")]
	Transport(String),
	/// The peer broke the protocol, which closed the link.
	#[error("protocol violation: {0}")]
	Protocol(Cow<'static, str>),
	/// The peer made this side hold more than [`Limits`](super::Limits) allow, which closed the
	/// link.
	#[error("the peer sent too many {0}")]
	TooMany(&'static str),
	/// The peer took too long, which closed the link.
	#[error("timed out waiting for the peer: {0}")]
	Timeout(&'static str),
	/// The two ends exchange routes, and a grant no longer covers the whole tree, which closed
	/// the link.
	#[error("a grant no longer covers the routes the link carries")]
	Unauthorized,
	/// The driver was dropped before the link closed.
	#[error("the link's driver was dropped")]
	Cancelled,
	/// The peer does not run the service.
	#[error("the peer does not run this service")]
	NotSupported,
	/// The caller asked for something the protocol cannot carry.
	#[error("invalid: {0}")]
	Invalid(&'static str),
	/// The GOAWAY cannot be sent.
	#[error("goaway: {0}")]
	Goaway(#[from] goaway::Error),
	/// The route node refused the caller's edit or configuration.
	#[error("route: {0}")]
	Route(#[from] crate::route::Error),
}

impl Error {
	/// The code a link that fails this way closes with.
	// scan:allow(error-branch, wire): maps errors to close codes and transport kinds
	pub fn code(&self) -> CloseCode {
		match self {
			Self::Closed { code, .. } => *code,
			Self::Protocol(_) => CloseCode::PROTOCOL_VIOLATION,
			Self::TooMany(_) => CloseCode::TOO_MANY_REQUESTS,
			Self::Timeout(_) => CloseCode::CONTROL_MESSAGE_TIMEOUT,
			Self::Unauthorized => CloseCode::UNAUTHORIZED,
			Self::Cancelled => CloseCode::NO_ERROR,
			Self::NotSupported => CloseCode::NOT_SUPPORTED,
			Self::Transport(_) | Self::Invalid(_) | Self::Goaway(_) | Self::Route(_) => CloseCode::INTERNAL_ERROR,
		}
	}

	pub(super) fn transport(err: &impl transport::Error) -> Self {
		match err.session_error() {
			Some((code, reason)) => Self::Closed {
				code: CloseCode(code),
				reason,
			},
			None => Self::Transport(err.to_string()),
		}
	}
}

pub(super) fn violation(reason: impl Into<Cow<'static, str>>) -> Error {
	Error::Protocol(reason.into())
}

/// Why a Route Stream ends its link.
#[derive(Debug)]
pub(super) enum Fault {
	/// The peer's doing on the route layer, which the service's stats count.
	Route(route::Close, Error),
	/// Anything else, such as the transport, a grant, or this end.
	Link(Error),
}

impl Fault {
	/// The peer sent what no peer may.
	pub fn malformed(reason: impl Into<Cow<'static, str>>) -> Self {
		Self::Route(route::Close::Malformed, violation(reason))
	}

	/// The peer sent what its role never sends.
	pub fn role(reason: &'static str) -> Self {
		Self::Route(route::Close::Role, violation(reason))
	}

	/// The peer sent what it was not asked for.
	pub fn unasked(reason: &'static str) -> Self {
		Self::Route(route::Close::Unasked, violation(reason))
	}
}

impl From<Error> for Fault {
	fn from(err: Error) -> Self {
		Self::Link(err)
	}
}

impl From<route::Error> for Fault {
	fn from(err: route::Error) -> Self {
		Self::Route(err.into(), err.into())
	}
}

/// Why a credential earns nothing, or no longer does.
#[derive(Clone, Debug, PartialEq, Eq)]
#[non_exhaustive]
pub struct Refusal {
	/// Why, from the registry a close uses.
	pub code: CloseCode,
	/// What the refusing end said of it.
	pub reason: String,
}

impl Refusal {
	/// A refusal for `code`.
	pub fn new(code: CloseCode, reason: impl Into<String>) -> Self {
		Self {
			code,
			reason: reason.into(),
		}
	}
}

/// What a credential earns.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Verdict {
	/// This grant, until another replaces it.
	Granted(auth::Grant),
	/// Nothing.
	Refused(Refusal),
}
