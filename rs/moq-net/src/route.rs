//! Re-exports the sans-IO path-vector router from [`kixel_net::route`] with MoQ-specific helpers.

#![cfg_attr(
	not(feature = "async"),
	allow(dead_code, unused_imports, reason = "only the async session drives it")
)]

pub(crate) use kixel_net::route::*;

/// How a session this error closes counts in its stats.
pub(crate) fn close(err: Error) -> crate::stats::RouteClose {
	use crate::stats::RouteClose;
	match err {
		Error::Malformed | Error::Nested | Error::UnknownPrefix => RouteClose::Malformed,
		Error::Role | Error::Partial => RouteClose::Role,
		Error::Unasked | Error::Unrouted => RouteClose::Unasked,
		Error::ZeroCost | Error::UnknownNeighbor | Error::Duplicate => RouteClose::Other,
		_ => RouteClose::Other,
	}
}

/// The lite-06 hop a relay travels as, so a relay translating a claim for a lite-06
/// peer recognizes it coming back.
pub(crate) fn hop(relay: Id) -> Option<crate::Hop> {
	std::num::NonZeroU64::new(relay).map(crate::Hop::from)
}
