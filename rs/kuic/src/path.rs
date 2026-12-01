//! The network paths of a connection that negotiated multipath ([RFC 10069])
//!
//! A path here keeps QUIC's meaning: one route between the two endpoints, with its own packet
//! numbers, loss recovery, congestion controller, and connection IDs. Both ends opt in through
//! [`transport::Config::max_paths`](crate::transport::Config::max_paths); a client then opens
//! paths with [`Connection::open_path`](crate::connection::Connection::open_path), and either
//! end abandons them.
//!
//! [RFC 10069]: https://www.rfc-editor.org/rfc/rfc10069

use std::{fmt, net::SocketAddr};

use thiserror::Error;

use crate::VarInt;

/// Identifies a path within its connection; an abandoned path's ID is never reused
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct Id(pub(crate) u32);

impl Id {
	/// The path the handshake ran on
	pub const ZERO: Self = Self(0);

	/// The path's number on the wire
	pub fn index(self) -> u32 {
		self.0
	}

	/// The ID after this one, if any is left
	pub(crate) fn next(self) -> Option<Self> {
		self.0.checked_add(1).map(Self)
	}

	/// The ID a frame names, or `None` past the 32 bits RFC 10069 section 2.1 allows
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
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq, Hash)]
pub enum Status {
	/// Carries traffic as the scheduler sees fit
	#[default]
	Available,
	/// Carries traffic only while no available path is answering
	Backup,
}

/// The local end of a path: an opaque handle the driver maps to a socket and an interface
///
/// A [`Transmit`](crate::Transmit) names the handle of the path it goes out on. The path the
/// handshake ran on, and every path a peer opened, has none: those go out the way the socket
/// would send them anyway.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct Local(pub u32);

/// A path for [`Connection::open_path`](crate::connection::Connection::open_path) to open
#[derive(Debug, Clone, Copy)]
pub struct Open {
	/// Where it leaves from
	pub local: Local,
	/// Where it goes: the address the handshake reached, unless the server named another
	pub remote: SocketAddr,
	/// How this end wants it used
	pub status: Status,
}

/// Where a path stands
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[non_exhaustive]
pub enum State {
	/// Waiting for its address to validate; it carries nothing but its own probes
	Validating,
	/// Validated, and carrying traffic as its status allows
	Live,
	/// No longer sent on, for this reason; its state is freed a few probe timeouts later
	Abandoned(Reason),
}

/// Why a path was abandoned
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[non_exhaustive]
pub enum Reason {
	/// This end's application abandoned it
	Local,
	/// The peer abandoned it, with this error code
	Remote(VarInt),
	/// Nothing came back on it for the idle timeout
	TimedOut,
	/// Its address never validated
	ValidationFailed,
}

/// A path whose state changed, as [`Connection::poll_path_event`](crate::connection::Connection::poll_path_event)
/// reports it
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[non_exhaustive]
pub struct Event {
	/// The path
	pub id: Id,
	/// Its latest state: changes in between coalesce into this one
	pub state: State,
}

/// Why [`Connection::open_path`](crate::connection::Connection::open_path) opened nothing
#[derive(Debug, Error, Clone, Copy, PartialEq, Eq)]
#[non_exhaustive]
pub enum OpenError {
	/// One end did not set [`transport::Config::max_paths`](crate::transport::Config::max_paths), or the
	/// handshake has not finished
	#[error("multipath was not negotiated")]
	NotNegotiated,
	/// Only a client opens paths (RFC 10069 section 3)
	#[error("only a client opens paths")]
	NotClient,
	/// Every path ID either end allows is in use; one frees as an abandoned path is discarded
	#[error("no path ID is free")]
	Limit,
	/// The server forbids paths to the address the handshake reached, as its
	/// `disable_active_migration` transport parameter says (RFC 10069 section 2.2)
	#[error("the server takes no new path to this address")]
	Forbidden,
	/// The connection is closed
	#[error("the connection is closed")]
	Closed,
}

/// Why [`Connection::set_path_status`](crate::connection::Connection::set_path_status) changed
/// nothing
#[derive(Debug, Error, Clone, Copy, PartialEq, Eq)]
#[non_exhaustive]
pub enum StatusError {
	/// The path does not exist, or is already abandoned
	#[error("no such open path")]
	Unknown,
	/// One end did not set [`transport::Config::max_paths`](crate::transport::Config::max_paths), or the
	/// handshake has not finished, so the peer could not hear it
	#[error("multipath was not negotiated")]
	NotNegotiated,
	/// The connection is closed
	#[error("the connection is closed")]
	Closed,
}

/// Why [`Connection::abandon_path`](crate::connection::Connection::abandon_path) abandoned nothing
#[derive(Debug, Error, Clone, Copy, PartialEq, Eq)]
#[non_exhaustive]
pub enum AbandonError {
	/// The path does not exist, or is already abandoned
	#[error("no such open path")]
	Unknown,
	/// No other path is live to carry the connection; close it instead
	#[error("no other live path")]
	Last,
	/// The connection is closed
	#[error("the connection is closed")]
	Closed,
}
