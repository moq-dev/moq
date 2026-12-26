//! MoQ Tracks pushed to one listener, as a service of a Kixel link ([`kixel_net::link`]).
//!
//! An end that collects tracks [listens](Switch::listen) at a path prefix, and an end that has one
//! to give [publishes](Switch::publish) it to a path. The track goes to whoever listens at the
//! longest prefix that covers the path, over the shortest way there, across any number of relays.
//! Of several that listen at one prefix, the closest gets it, and another once that one leaves.
//!
//! The listener takes or refuses each track by itself, and no group is sent before it does.
//! Relays only pass groups on: they keep none for anyone else, and two tracks of one name stay two.
//! Nothing here is reachable by [subscribing](super::Service), nor what is announced there by
//! listening.
//!
//! Every link of a [`Switch`] runs [`Service::MoqPush`](kixel_net::link::Service::MoqPush) over its
//! [node](Switch::node):
//!
//! ```
//! # fn run<S: moq_net::transport::poll::Boxable>(
//! #     transport: S,
//! #     now: moq_net::clock::Instant,
//! # ) -> Result<(), Box<dyn std::error::Error>> {
//! use kixel_net::link::{self, Attach};
//! use moq_net::link::push;
//!
//! // Poll the timers for as long as the switch is used.
//! let (switch, timers) = push::Switch::new(None, now);
//! let config = link::Config::new()
//!     .with_service(link::Service::MoqPush, Attach::new(switch.node().clone()));
//! let (link, driver) = link::connect(transport, config, now)?;
//! // Poll this beside the link's own driver.
//! let (port, push_driver) = switch.attach(&link, push::Limits::default(), now)?;
//! # Ok(())
//! # }
//! ```

use std::time::Duration;

use crate::{Identity, Path, StreamError, route::NodeName, track};

mod driver;
mod egress;
mod handoff;
mod ingress;
mod streams;
mod switch;

pub use driver::{Driver, Limits};
pub use handoff::{Incoming, Publish, Subscriber};
pub use switch::{Claim, Listener, Port, Switch, Timers};

/// Why a listener refused a track, or a relay on the way did.
///
/// Codes below `0x40` are the protocol's; the rest are the application's. One nobody knows says no
/// more than [`Self::REFUSED`].
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct RefuseCode(pub u32);

impl RefuseCode {
	/// Refused, and no more said.
	pub const REFUSED: Self = Self(0x0);
	/// The publisher may not push to the path.
	pub const UNAUTHORIZED: Self = Self(0x1);
	/// Nobody reachable listens at the path.
	pub const UNROUTABLE: Self = Self(0x2);
	/// The refusing end has no room for another track now.
	pub const NO_CAPACITY: Self = Self(0x3);
	/// The refusing end cannot take such a track.
	pub const NOT_SUPPORTED: Self = Self(0x4);
	/// The listener wants no track of this name.
	pub const UNINTERESTED: Self = Self(0x5);
}

/// Why a track did not reach a listener, or no longer does.
#[derive(Clone, Debug, thiserror::Error)]
#[non_exhaustive]
pub enum Error {
	/// It was never taken, and none of its groups were sent.
	#[error("push refused: code={:#x}", _0.0)]
	Refused(RefuseCode),
	/// It was cut: the listener left, a link on the way was lost, or a grant no longer covers it.
	#[error("push reset: {0}")]
	Reset(StreamError),
	/// The caller asked for what no push can do.
	#[error("invalid: {0}")]
	Invalid(&'static str),
	/// The link is gone, or does not run the service.
	#[error(transparent)]
	Link(#[from] kixel_net::link::Error),
}

/// What a listener is told of a track beside its [`Info`](track::Info).
#[derive(Clone, Debug, PartialEq, Eq)]
#[non_exhaustive]
pub struct Offer {
	/// The path of the broadcast, which reaches whoever listens at its longest prefix.
	pub path: Path,
	/// The track's name.
	pub track: String,
	/// Who publishes. Tracks of one name from two Identities are two tracks.
	pub identity: Identity,
	/// Which run of the publisher this is: a later one replaces what an earlier one sent.
	pub epoch: u64,
	/// Reach the claim of this Identity alone.
	pub listener: Option<Identity>,
	/// Reach a claim this forwarding node announces alone.
	pub node: Option<NodeName>,
}

impl Offer {
	/// Offer `track` of the broadcast at `path`, under a fresh Identity.
	pub fn new(path: Path, track: impl Into<String>) -> Self {
		Self {
			path,
			track: track.into(),
			identity: Identity::random(),
			epoch: 0,
			listener: None,
			node: None,
		}
	}

	/// Publish as `identity`.
	pub fn with_identity(mut self, identity: Identity) -> Self {
		self.identity = identity;
		self
	}

	/// Say which run of the publisher this is.
	pub fn with_epoch(mut self, epoch: u64) -> Self {
		self.epoch = epoch;
		self
	}

	/// Reach the claim of `listener` alone.
	pub fn with_listener(mut self, listener: Identity) -> Self {
		self.listener = Some(listener);
		self
	}

	/// Reach a claim `node` announces alone.
	pub fn with_node(mut self, node: NodeName) -> Self {
		self.node = Some(node);
		self
	}
}

/// How a listener wants a track, which it may change at any time.
///
/// The default takes the latest group and then each that arrives, never waiting on one a newer
/// overtook, at priority 0.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[non_exhaustive]
pub struct Tune {
	/// How urgently its groups go out, higher first, whatever the publisher's own priority.
	pub priority: i8,
	/// Which of its pending groups goes out first.
	pub order: track::Order,
	/// How long a superseded group stays worth sending and waiting for, or `None` for as long as
	/// the publisher keeps it. One that arrived whole is read however late.
	pub max_delay: Option<Duration>,
}

impl Default for Tune {
	fn default() -> Self {
		Self {
			priority: 0,
			order: track::Order::default(),
			max_delay: Some(Duration::ZERO),
		}
	}
}

impl Tune {
	/// Send its groups at `priority`.
	pub fn with_priority(mut self, priority: i8) -> Self {
		self.priority = priority;
		self
	}

	/// Send its pending groups in `order`.
	pub fn with_order(mut self, order: track::Order) -> Self {
		self.order = order;
		self
	}

	/// Give up a group this long after its successor.
	pub fn with_max_delay(mut self, max_delay: impl Into<Option<Duration>>) -> Self {
		self.max_delay = max_delay.into();
		self
	}

	/// What it asks of the copy of the track a hop holds, to send its groups on.
	fn sending(self) -> track::Subscription {
		track::Subscription {
			session: true,
			..self.reading()
		}
	}

	/// What it asks of the copy of the track the listener holds, to read it.
	fn reading(self) -> track::Subscription {
		track::Range::from(track::Start::live(self.max_delay))
			.with_priority(self.priority)
			.with_order(self.order)
			.into()
	}
}
