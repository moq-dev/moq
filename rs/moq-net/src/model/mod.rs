pub mod bandwidth;
pub mod broadcast;
pub mod cache;
pub mod datagram;
pub mod frame;
pub mod group;
pub mod meta;
pub mod track;

// The origin + announce subsystem shares one implementation (a route table).
// It stays in a single private module and is surfaced as two curated public
// modules so neither leaks the other's plumbing.
#[path = "origin.rs"]
mod origin_impl;
// The app-level announcement listing over a route stream.
mod announced;
// Reduces the routes covering one path to the one serving it.
mod follow;
// The failover state machine origin fronts run; pure, so its transitions are
// tested without a runtime.
mod front;
#[cfg(any(test, feature = "_fuzz"))]
pub(crate) use front::StandbyBench;
#[cfg(any(test, feature = "_fuzz"))]
pub(crate) use origin_impl::{RivalBench, VerdictBench};

mod bytes;
mod clock;
mod delivered;
mod expiry;
// The early exit a read nothing woke takes.
mod idle;
pub(crate) mod record;
mod skipped;
// The skips a front's route copies declared, kept for its logical track.
mod skips;
// How far a group's writer reads ahead of its fastest reader.
pub(crate) mod pace;
// The DEFLATE codec behind compressed tracks.
mod flate;
// A received lite-07 copy's proven gaps checked exhaustively.
#[cfg(test)]
mod gaps_model;
pub(crate) mod object;
mod request_queue;
mod resume;
#[cfg(feature = "_fuzz")]
pub use resume::bench::{HeadSwitch, SkipSwitch};
// What a front's standby compares: the frames another route reported that a track's copy lacks.
mod standby;
// What a front's rival compares: another identity at the path advancing while its own is silent.
mod rival;
// Resume checked against a model of one logical track.
#[cfg(test)]
mod resume_model;
// A hash map in insertion order, in place of `hashlink`.
mod ordered;
// Values under never-reused keys, in place of `slab`.
mod slots;
// Group spans and frame timestamps checked exhaustively.
#[cfg(test)]
mod spans_model;
mod subscription;
mod time;
// The relays a track comes through, told from relay to relay.
pub(crate) mod via;
mod weak_cache;

use request_queue::RequestQueue;
pub(crate) use weak_cache::{WeakCache, WeakEntry};

pub use bytes::*;
pub use time::*;

/// Routing broadcasts into an origin, and consuming them through it.
pub mod origin {
	pub use super::follow::Following;
	#[cfg(any(test, feature = "_fuzz"))]
	pub(crate) use super::origin_impl::Footprint;
	#[cfg(test)]
	pub(crate) use super::origin_impl::filed;
	// `Admission` and `Lookup` are private: capability gap
	pub(crate) use super::origin_impl::{
		Admission, Affected, Binding, Bindings, DirectParams, Feed, FeedKey, Feeds, Hold, Lane, Limited, Lookup,
		Mounted, NodeFilter, validate_direct_path,
	};
	pub use super::origin_impl::{
		Claim, Config, Consumer, Cost, Driver, Incarnation, Link, ListedClaim, Priority, Producer, Request, Requester,
		Requesting, Route, RouteInfo, RouteOptions, Unlisted, UnlistedClaim,
	};
	#[cfg(feature = "_relay")]
	pub use super::origin_impl::{Inspection, Provenance};

	// Relay-level: every route change, for forwarding and stats. Apps read
	// `announce` and `follow` instead.
	pub use super::origin_impl::{RouteEvent, RouteKind, Routes};
}

/// Listing the paths announced on an origin.
pub mod announce {
	pub use super::announced::{AnnounceConsumer as Consumer, AnnounceEvent as Event};
	pub use super::origin_impl::Announce;
}

// The `Consume` conversion trait isn't part of a role module; keep it flat at the
// crate root.
pub use origin_impl::Consume;

// Hop chains are transit facts the origin and sessions fill in; applications see
// plain ids.
pub(crate) use origin_impl::{Hop, Hops, InvalidHop};

// Held by a session while its peer's initial announcements arrive, and counted on its landing.
pub(crate) use origin_impl::{Landing, Owed, Snapshot};

// What a client session asks its peer to announce, as the origin's readers change.
pub(crate) use origin_impl::{InterestChange, Interests};

// The advertise-only route guard, for tests shaping the route table.
#[cfg(test)]
pub(crate) use origin_impl::AnnounceProducer;

#[cfg(test)]
pub(crate) use origin_impl::{ProduceTest, TestSelection};
