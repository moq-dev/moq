//! 1:1 byte-stream tunnels, dialed by path: the [`Service::Stream`] service of a [`link`](crate::link).
//!
//! An end dials a path, and whichever end claims the longest prefix of it answers. Relays pass
//! the bytes on as sent: they neither frame, cache, nor copy them to anyone else. It suits what
//! two ends say to each other, such as a request, a shell, or a TCP connection. What many read
//! belongs on a MoQ track.
//!
//! A [`Switch`] holds what an end or relay accepts and where its links lead. [`Switch::attach`]
//! runs the service on one link, [`Switch::accept`] claims a prefix, and [`Port::dial`] or
//! [`Switch::poll_dial`] opens a tunnel.
//!
//! # Pools
//!
//! Several ends may claim one prefix. Of those that rank alike, by whether they drain, by priority,
//! and by cost, a dial goes to one of two at random, the one with fewer tunnels from that switch.
//! While an end answers that it has [no room](RefuseCode::NO_CAPACITY), the switch that chose it
//! tries the next, up to 16 in all, and for ten seconds asks that end only after the others, unless
//! a tunnel it took or a change to its claims says sooner that it may have room. It stops once the dialer sent more than [`Limits::buffer`],
//! since it could not start over. A dial that names an [`Identity`](Dial::identity) has one end.
//!
//! # Answers
//!
//! The dialer's bytes leave with the dial, so a round trip carries both a request and its reply.
//! They wait nowhere but in the buffers on the way, so an acceptor may read them all before it
//! answers. It must not act on them until it [accepts](Incoming::accept): a dial refused for want
//! of room may be sent elsewhere, bytes and all.
//!
//! A refusal ([`Error::Refused`]) comes ahead of any byte back and says the tunnel never opened.
//! A reset can come at any time, and leaves open whether the acceptor saw the bytes.
//!
//! # Whose word it is
//!
//! The path, the protocol, the [`Metadata`], and the answer are what the relays on the way
//! report. Ends that need more must prove it to each other inside the tunnel, once it is accepted,
//! as TLS does over TCP. Each end sees the path below its own grant's root, so the two may differ.

mod driver;
mod flow;
mod metadata;
mod pipe;
mod switch;

pub(crate) use driver::Trace;
pub use driver::{Config, Driver, Limits, Lookup, Role};
pub use metadata::{InvalidMetadata, Metadata};
pub use pipe::{Chunks, RecvStream, SendStream};
pub use switch::{Acceptor, Answer, Claim, Dial, Dialed, Incoming, Port, Switch, Timers};
pub(crate) use switch::{Awaited, BACKLOG, Judge, Load, Loads, Verdict, answer};

#[cfg(doc)]
use crate::link::Service;
use crate::{link::ResetCode, transport};

/// Why an end refused a tunnel, or a relay on the way did.
///
/// Codes below `0x40` are the protocol's; the rest are the application's. One nobody knows says
/// no more than [`Self::REFUSED`].
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct RefuseCode(pub u32);

impl RefuseCode {
	/// Refused, and no more said.
	pub const REFUSED: Self = Self(0x0);
	/// The dialer may not reach the path, or said who dials where a relay is to say it.
	pub const UNAUTHORIZED: Self = Self(0x1);
	/// Nothing reachable claims the path.
	pub const UNROUTABLE: Self = Self(0x2);
	/// The refusing end has no room for another tunnel now.
	pub const NO_CAPACITY: Self = Self(0x3);
	/// The acceptor does not speak the protocol the dial names.
	pub const UNSUPPORTED_PROTOCOL: Self = Self(0x4);
	/// The metadata is malformed or too large.
	pub const INVALID_METADATA: Self = Self(0x5);
}

/// Why a tunnel, or a stream of one, failed.
#[derive(Clone, Copy, Debug, PartialEq, Eq, thiserror::Error)]
#[non_exhaustive]
pub enum Error {
	/// The tunnel never opened.
	#[error("tunnel refused: code={:#x}", _0.0)]
	Refused(RefuseCode),
	/// The far end reset the stream, or a link on the way was lost.
	#[error("tunnel reset: code={:#x}", _0.0)]
	Reset(ResetCode),
	/// The far end stopped reading, or a link on the way was lost.
	#[error("tunnel stopped: code={:#x}", _0.0)]
	Stopped(ResetCode),
	/// This side already finished, reset, or stopped it.
	#[error("the stream is closed")]
	Closed,
	/// The caller asked for what no tunnel can do.
	#[error("invalid: {0}")]
	Invalid(&'static str),
}

impl transport::Error for Error {
	/// Losing a link resets the tunnels over it, which outlive it otherwise.
	fn session_error(&self) -> Option<(u32, String)> {
		None
	}

	// scan:allow(error-branch, wire): maps errors to close codes and transport kinds
	fn stream_error(&self) -> Option<u32> {
		match self {
			Self::Reset(code) | Self::Stopped(code) => Some(code.0),
			Self::Refused(_) | Self::Closed | Self::Invalid(_) => None,
		}
	}
}

#[cfg(test)]
mod tests;
