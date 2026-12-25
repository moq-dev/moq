//! 1:1 datagram flows, dialed by path: the [`Service::Datagram`] service of a [`link`](crate::link).
//!
//! An end dials a path, and whichever end claims the longest prefix of it answers. Relays pass
//! each datagram on as sent, over a datagram of the next link, and never send one again: it may be
//! lost, reordered, or duplicated as on any network. It suits what already copes with that, such
//! as a UDP proxy or the packets of a VPN. What many read belongs on a MoQ datagram track, and what
//! must arrive in a [`stream`](crate::stream).
//!
//! It is dialed, granted, and answered as a stream is, so it shares that module's [`Dial`],
//! [`Claim`](crate::stream::Claim), [`Role`](crate::stream::Role), and [`Error`]. Claims are not
//! shared: what is accepted at a [`stream::Switch`](crate::stream::Switch) serves no flow.
//!
//! A [`Switch`] holds what an end or relay accepts and where its links lead. [`Switch::attach`]
//! runs the service on one link, [`Switch::accept`] claims a prefix, and [`Port::dial`] or
//! [`Switch::poll_dial`] opens a flow.
//!
//! # Bounds
//!
//! Nothing waits for room. Past [`Limits::buffer`] a flow loses its oldest datagrams, so one that
//! nobody reads costs the others nothing. On the wire a link's flows share what one neutral group
//! of its other services would get, in the order sent: on a link too slow for them all, one that
//! sends too much delays the others and has some of theirs dropped.

mod driver;
mod flow;
mod switch;

pub use driver::{Config, Driver, Limits};
pub use flow::Flow;
pub use switch::{Acceptor, Dialing, Incoming, Port, Switch};

#[cfg(doc)]
use crate::{
	link::Service,
	stream::{Dial, Error},
};

#[cfg(test)]
mod tests;
