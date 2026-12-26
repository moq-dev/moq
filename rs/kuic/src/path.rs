//! The network paths of a connection that negotiated multipath ([RFC 10069]), and the path IDs
//! and statuses its frames and transport parameter carry
//!
//! A path here keeps QUIC's meaning: one route between the two endpoints, with its own packet
//! numbers, loss recovery, congestion controller, and connection IDs. Crate-private until the
//! public path API lands (`quest/0.23/quic-multipath/path-api.md`), in the shapes it
//! publishes.
//!
//! [RFC 10069]: https://www.rfc-editor.org/rfc/rfc10069
#![cfg_attr(
	not(any(test, feature = "_fuzz")),
	expect(dead_code, reason = "crate-private until the public path API lands")
)]

use std::{fmt, net::SocketAddr};

use thiserror::Error;

use crate::{TransportErrorCode, VarInt};

/// Identifies a path within its connection: 32 bits, since RFC 10069 section 2.4 folds it into
/// the AEAD nonce. An abandoned path's ID is never reused. Its default is path 0.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub(crate) struct Id(pub(crate) u32);

impl Id {
	/// The path the handshake ran on, which every connection has
	pub(crate) const ZERO: Self = Self(0);

	/// The ID after this one, if any is left
	pub(crate) fn next(self) -> Option<Self> {
		self.0.checked_add(1).map(Self)
	}

	/// The ID a peer sent, or `None` past the 32 bits RFC 10069 section 2.1 allows
	pub(crate) fn from_varint(x: VarInt) -> Option<Self> {
		u32::try_from(x.into_inner()).ok().map(Self)
	}
}

impl From<Id> for VarInt {
	fn from(id: Id) -> Self {
		Self::from_u32(id.0)
	}
}

impl fmt::Display for Id {
	fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
		write!(f, "path {}", self.0)
	}
}

/// How an endpoint wants a path used, which it tells its peer
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Status {
	/// Carries traffic as the scheduler sees fit
	Available,
	/// Carries traffic only while no available path is answering
	Backup,
}

/// The local end of a path: an opaque handle the driver maps to a socket and an interface
///
/// Each transmit names the handle of the path it goes out on. The path the handshake ran on, and
/// every path a peer opened, has none: those go out the way the socket would send them anyway.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub(crate) struct Local(pub(crate) u32);

/// A path for [`Connection::open_path`](crate::Connection::open_path) to open
#[derive(Debug, Clone, Copy)]
pub(crate) struct Open {
	/// Where it leaves from
	pub(crate) local: Local,
	/// Where it goes: the address the handshake reached, unless the server named another
	pub(crate) remote: SocketAddr,
	/// How this end wants it used from the start, which the peer hears once the path may send
	pub(crate) status: Status,
}

impl Open {
	/// An available path from `local` to `remote`
	#[cfg_attr(
		not(any(test, feature = "_fuzz")),
		expect(dead_code, reason = "crate-private until the public path API lands")
	)]
	pub(crate) fn new(local: Local, remote: SocketAddr) -> Self {
		Self {
			local,
			remote,
			status: Status::Available,
		}
	}
}

/// Where a path stands: a closed lifecycle, so a new phase breaks every match on it
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum State {
	/// Waiting for its address to validate; it carries nothing but its own probes
	Validating,
	/// Validated, and able to carry traffic
	Live,
	/// No longer sent on, for this reason; its state is freed a few probe timeouts later
	Abandoned(Reason),
}

/// Why a path was abandoned
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Reason {
	/// This end's application abandoned it
	Local,
	/// The peer abandoned it, with this error code
	Remote(TransportErrorCode),
	/// Nothing came back on it for the idle timeout
	TimedOut,
	/// Its address never validated
	ValidationFailed,
}

/// A path whose state changed, as [`Connection::poll_path_event`](crate::Connection::poll_path_event)
/// reports it
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct Event {
	/// The path
	pub(crate) id: Id,
	/// Its latest state: changes in between coalesce into this one
	pub(crate) state: State,
}

/// Why opening, abandoning, or setting the status of a path did nothing
#[derive(Debug, Error, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Error {
	/// One end did not set a path limit, or the handshake has not completed
	#[error("multipath was not negotiated")]
	NotNegotiated,
	/// Only a client opens paths (RFC 10069 section 3)
	#[error("only a client opens paths")]
	NotClient,
	/// Every path ID both ends allow is in use; one frees as an abandoned path is discarded
	#[error("no path ID is free")]
	Limit,
	/// The server forbids paths to the address the handshake reached, as its
	/// `disable_active_migration` transport parameter says (RFC 10069 section 2.2)
	#[error("the server takes no new path to this address")]
	Forbidden,
	/// The path does not exist, or is already abandoned
	#[error("no such open path")]
	Unknown,
	/// No other path can take over: none is live at both ends, answers, and holds a connection ID
	/// of the peer's; close the connection instead
	#[error("no other live path")]
	Last,
	/// The connection was lost or closed
	#[error("the connection was lost")]
	ConnectionLost,
}
