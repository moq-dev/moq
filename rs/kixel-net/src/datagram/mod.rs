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
//! [`Switch::poll_dial`] opens a flow. Each dial goes to just one end. If it fails for lack of
//! capacity, the switch ranks that end last among tied routes for ten seconds, even if the link
//! was full. A change to its claims, accepting a flow, or releasing an accepted flow clears this
//! early. A dial naming the end can still reach it, as can one for which every end was full.
//!
//! # Bounds
//!
//! No sender waits for room. Past [`Limits::buffer`] a flow loses its oldest datagrams, so one that
//! nobody reads costs the others nothing. On the wire a link's flows share what one neutral group
//! of its other services would get, one datagram each in turn while the transport
//! [has room](crate::transport::poll::Session::poll_datagram_ready): on a link too slow for them
//! all, one that sends too much loses its own, and the others wait a turn. What they all have waiting
//! is bounded too, so once they reach that, the more of them send too much, the less each keeps. Over a transport that
//! cannot tell its room, they share its queue and what that drops.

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
