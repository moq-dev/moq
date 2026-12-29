//! The poll transport interface re-exported from [`kixel_net::transport`], with the MoQ
//! setup window and session adapters.

pub(crate) use kixel_net::transport::micros;
#[doc(inline)]
pub use kixel_net::transport::{
	Address, CloseKind, Error, Limits, LimitsError, Liveness, MIN_RECEIVE_WINDOW, Metrics, Probe, ReceiveWindow, Wire,
	WireSource, memory, poll,
};

pub(crate) mod boxed;
pub(crate) mod open;
#[cfg(feature = "_web")]
pub mod web;

/// The framing before a message: a type and a size prefix, each a varint of at most 8 bytes.
const PREFIXES: u64 = 16;

/// The largest units a session assembles fit the smallest window a leasing transport offers.
///
/// A frame returns its credit a segment at a time, so its size never matters here, and a
/// legacy announcement set is capped to fit the same segment.
const _: () = {
	let message = <crate::lite::AnnounceInit as crate::lite::Message>::MAX_SIZE as u64 + PREFIXES;
	assert!(message <= MIN_RECEIVE_WINDOW);
	assert!(crate::frame::SEGMENT as u64 <= MIN_RECEIVE_WINDOW);
};

/// The connection receive window a server offers before it admits the session.
///
/// It fits the SETUP and one in-band AUTH, each with its framing, which is all a client
/// sends before the reply. Credit cannot be withdrawn, so a session that started with
/// its full window could bank it and spend it after a lower window or a bitrate cap
/// arrives; the server opens the full window only once it admits the session.
pub const SETUP_RECEIVE_WINDOW: u64 = {
	let setup = crate::setup::MAX_SETUP_SIZE as u64 + PREFIXES;
	let auth = <crate::lite::Auth as crate::lite::Message>::MAX_SIZE as u64 + PREFIXES;
	setup + auth
};
