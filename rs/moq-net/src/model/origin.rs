#[cfg_attr(not(any(feature = "async", test)), expect(dead_code, reason = "async-only"))]
#[path = "origin/limited.rs"]
mod limited;
#[path = "origin/resolver.rs"]
mod resolver;
#[cfg(feature = "async")]
pub(crate) use limited::{Affected, Hold, Limited};
use resolver::{Answer, Fallback};
pub use resolver::{Missing, Resolver};

use crate::path::Rejoin as _;
use crate::{broadcast, cache, stats, track};
use kio::Task;
use std::{
	cmp::Reverse,
	collections::{BTreeMap, BTreeSet, HashMap, HashSet, VecDeque},
	fmt,
	num::{NonZeroU64, NonZeroUsize},
	panic::RefUnwindSafe,
	sync::Arc,
	sync::atomic::{AtomicU64, AtomicUsize, Ordering},
	task::{Context, Poll, Wake, Waker, ready},
	time::Duration,
};

use super::{
	RequestQueue, WeakCache, WeakEntry,
	announced::AnnounceConsumer,
	follow::{Follow, Following},
	front::{Action, Candidate, Event, Front, Refusal},
};
use crate::{
	Error, Identity, Path, Prefixes,
	clock::{Deadlines, Instant},
	coding::{BoundsExceeded, Decode, DecodeError, Decoder, Encode, EncodeError, Encoder, Form, varint},
	path,
	util::{Keepalive, SendCell, TaskSet, Tasks, TasksWeak},
};

/// One relay's identity in a broadcast's hop chain: any 64-bit id.
///
/// Names a *hop*, not an [`origin::Producer`](Producer): a relay's routing table is the
/// origin, and this is the id it stamps into a route's hop chain as an announcement
/// passes through, so a receiver can spot its own id and reject a loop.
///
/// A transit fact the origin and the relays fill in: applications read them back
/// ([`RouteInfo::hops`]).
///
/// Local hops come from a [`NonZeroU64`] or [`Hop::random`], so loop detection can work.
/// Remote peers may still send `0`; it is legal on the wire, names nobody, and marks the
/// chain anonymous for route selection.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub(crate) struct Hop {
	id: u64,
}

impl Hop {
	/// The reserved id 0: no identity.
	///
	/// It stands in for an endpoint that never declared one, and for Lite03 hop-count
	/// placeholders. Any number of endpoints can be 0, so it identifies nothing: it is
	/// never a loop, never a publisher two chains have in common, and a chain that
	/// holds one anywhere is anonymous for route selection.
	pub const UNKNOWN: Self = Self { id: 0 };

	/// A local hop from a stable id, or `None` for 0, which cannot be excluded for loop
	/// detection.
	#[cfg(any(test, feature = "_fuzz"))]
	pub(crate) fn new(id: u64) -> Option<Self> {
		NonZeroU64::new(id).map(Self::from)
	}

	/// Generate a fresh hop with a random non-zero id; see [`crate::NodeId::random`].
	#[cfg_attr(not(any(feature = "async", test)), expect(dead_code, reason = "async-only"))]
	pub(crate) fn random() -> Self {
		Self::from(crate::NodeId::random())
	}

	/// Return the hop's wire id.
	pub(crate) fn id(self) -> u64 {
		self.id
	}

	/// Build a hop from an id read off the wire, where 0 is legal.
	pub(crate) const fn from_wire(id: u64) -> Self {
		Self { id }
	}

	/// The id this hop carries on a wire whose varints use `form`.
	///
	/// A QUIC varint stops at 2^62 - 1, so a larger id travels as [`Self::UNKNOWN`]:
	/// the route still reaches the peer, losing loop detection through this hop on
	/// that link only.
	pub(crate) fn wire_id(self, form: Form) -> u64 {
		match form {
			Form::Quic if self.id > varint::MAX_QUIC => Self::UNKNOWN.id,
			_ => self.id,
		}
	}
}

/// An origin's identity plus the cache pool its broadcasts inherit.
///
/// Construction config for an [origin `Producer`](Producer). The origin passes its
/// [`cache::Pool`] to every broadcast it creates, so every track and group beneath it
/// shares one budget. Defaults to no byte target and the cache's standard idle expiry.
#[derive(Clone, Debug)]
#[non_exhaustive]
pub struct Config {
	/// Resolve paths without a table route. No answers are announced or forwarded as claims.
	pub resolver: Option<Resolver>,
	/// The origin's Node ID: its identity on every wire, appended to broadcast hop chains
	/// for loop detection and declared as the Relay ID on moq-lite-07, which also names it
	/// in the hops of each route it forwards there. `None` mints a random one as each
	/// [`Producer`] is built, so a config reused or cloned still makes a new node: lite-07
	/// floors trust that a Relay ID names one run, numbering its sessions upward.
	pub(crate) node: Option<NonZeroU64>,

	/// Longest hop path a session using this origin accepts or forwards (default 32).
	///
	/// Legacy: applies to moq-lite-03 through 06 and the negotiated MoQ Cluster extension
	/// on moq-transport, and leaves with moq-lite-06. A moq-lite-07 route's own hops stop
	/// at 32 whatever this is, but a route that crossed into moq-lite-07 from moq-lite-06
	/// still carries that chain: with its publisher's hop appended it must fit this
	/// bound, or the route is dropped (logged at debug). A forwarded path counts this origin's own hop too, including
	/// when the receiving peer reconstructs that hop from the announce handshake.
	/// Protocols without a hop path cannot reveal or bound the depth they hide. No wire
	/// carries a path longer than 32, so a larger value acts as 32.
	pub max_hops: NonZeroUsize,

	/// The cache pool broadcasts under this origin charge their groups into. It flows
	/// down the ownership chain (origin -> broadcast -> track -> group): a track opens
	/// an account against it, and its groups charge through that. It has no byte target
	/// and uses [`cache::DEFAULT_EXPIRY`] by default; a relay sets a shared configured
	/// pool (assign [`Self::pool`]) so cached groups across the whole process share
	/// one policy.
	pub pool: cache::Pool,

	/// Local ceiling on each track's max age under this origin.
	/// This caps how long a superseded group stays fresh here, and the delivery budget,
	/// without changing the publisher's [`max_age`](track::Info::max_age) metadata. Wall-clock
	/// reclamation of idle content is separate: [`Self::pool`]'s
	/// [`expiry`](cache::Pool::expiry) window. `None` (the default) imposes no ceiling,
	/// leaving each track's own window in force.
	#[deprecated(
		note = "Still caps track max_age until removal. Leave unset so publishers and subscribers determine freshness."
	)]
	pub cache_duration: Option<Duration>,

	/// Whether a moq-lite-07 session on this origin carries its peer's traffic to other
	/// origins: off (the default), a peer is sent only the routes to this node's own
	/// claims; on, the routes it learned from other peers too.
	///
	/// A relay turns it on. An application publishing its own broadcasts leaves it off,
	/// so a peer never routes through it to reach anyone else. On a proxying origin, a
	/// [`Link::Upstream`] session still gets routes learned from peers, just none from
	/// other upstreams; a session that must forward nothing needs its own origin with
	/// this off. Older versions advertise everything either way, since their hop chains
	/// cannot tell this node's claims from what it forwards.
	pub proxy: bool,

	/// How long an announce cursor holds a changed route that arrived over a hop chain
	/// before delivering it: a [`lite06_churn`] mitigation. A moq-lite-07 route and one
	/// published here never wait.
	///
	/// A new route, a removed one, and another identity are delivered at once; only an
	/// update waits, and a newer change during the wait replaces it. A hop-chain wire
	/// carries no identity, so each session mints its own, and a fall back onto another
	/// session's worse path to the same publisher (first hop) reads as another identity:
	/// it waits like an update. When a publisher withdraws, a relay that loses its best
	/// route but still holds routes derived from the withdrawn one sends nothing while
	/// the withdrawal wave removes them, then one retraction, instead of advertising
	/// each stale path in turn. It must outlast
	/// the wave's spread across the mesh. Defaults to 300 ms, longer than a withdrawal
	/// takes to cross a global mesh, with margin; zero delivers updates at once.
	///
	/// A relay further out can still pass a stale path to a cursor that already
	/// retracted the prefix, which would announce it anew. So for two seconds after
	/// a retraction, an announcement from the same publisher (first hop, identity and
	/// epoch, or any session's identity for a hop chain) on a strictly worse route waits.
	/// A republish ranks the same and a restart carries a new identity, epoch, or
	/// publisher, so neither waits. Zero disables this too.
	pub(crate) update_hold: Duration,

	/// Whether a track read here watches a second route to the same broadcast and moves to it
	/// once its own stalls: off (the default) or on.
	///
	/// On, each track a reader here subscribes to for its payload holds a metadata-only
	/// subscription, a standby, on the next-best route to the same broadcast identity. When a
	/// frame the standby reported is still missing from the route the track reads after the
	/// readers' budget (the widest max age they ask, or 2 s), that track alone moves to the
	/// standby's route, resuming from its first missing frame, and the route it left serves it
	/// again only once that one stops. This recovers a route that died without a close before
	/// the transport's idle timeout, and one whose session stays up while its media stalls,
	/// which nothing else does. A standby about doubles a track's subscription state and sends
	/// its headers down a second path: a node on links that stall turns it on, a CDN tier
	/// leaves it off. Off, it costs nothing. Only a route that carries the broadcast's identity
	/// (moq-lite-07) can be a standby. A reader that only fetches groups, or only asks a
	/// track's info, gets no standby: its track stays on its route as it would with this off.
	///
	/// On, while such a track is read, the origin also watches one other identity at its path, a
	/// rival, through a metadata-only subscription per such track, judging the identity once for
	/// every handle that reads it there. Once no track read from the identity an unpinned request
	/// for the path resolves to shows a new frame for the readers' current budget while the rival
	/// reports one, each such track's standby first sweeps its identity's other routes, watching
	/// each a full budget, so a healthy route behind stalled ones keeps the path. Only if none
	/// delivers, and the rival reports again, does the rival replace the silent identity at the
	/// path for unpinned requests, followers, and listings: followers move to it as to any
	/// replacement. That holds, readers or not, until the rival's last route at the path leaves or
	/// stops serving it, or the silent identity's last route there is withdrawn or announces a newer
	/// epoch. When neither shows a new frame for a while, the next other identity takes its turn as
	/// the rival, each pass reaching every one at the path when it began (one arriving since waits
	/// for the next), the patience doubling after each pass until either shows a new frame again. Only a local broadcast or a route that carries the identity
	/// its publisher named (moq-lite-07) and was announced at the path itself is watched or judged:
	/// an older hop, even one a moq-lite-07 relay forwards since, would fetch the payload a
	/// metadata probe skips, and a claim covering the path from above, or this origin's own
	/// application claim at it ([`Producer::claim`]), would start work on demand.
	/// Both quiet moves nothing, and a request pinned to the silent identity still resolves it.
	/// The verdict is this origin's alone: the claims it forwards to moq-lite-07 peers keep their
	/// order.
	pub standby: bool,
}

/// Lite-06 churn: the mitigations an announce cursor applies while a withdrawal hunts
/// through a lite-06 mesh's hop-chain paths, which go with lite-06. They are the update
/// hold and the retraction quarantine ([`Config::update_hold`]) and the same-clock dedup
/// of a retraction's queue entry ([`Routes::quarantine`]). The cursor every version
/// shares applies them, to the routes [`hunts`](lite06_churn::hunts) picks out alone, so
/// a reader of a lite-06 mesh keeps them whatever version it speaks; each site names this
/// module, so deleting it finds them all.
pub(super) mod lite06_churn {
	use std::time::Duration;

	/// The default [`Config::update_hold`](super::Config::update_hold).
	pub(crate) const DEFAULT_UPDATE_HOLD: Duration = Duration::from_millis(300);

	/// How long a cursor holds back a stale path to a prefix it retracted; see
	/// [`Config::update_hold`](super::Config::update_hold). Path hunting after a
	/// withdrawal settles within it on random meshes with links of up to 250 ms.
	pub(super) const RETRACT_QUARANTINE: Duration = Duration::from_secs(2);

	/// Whether a route arrived over a hop chain (moq-lite-03 to 06, or moq-transport),
	/// whose withdrawals hunt through stale paths: the only routes these mitigations
	/// hold. A moq-lite-07 route names the node claiming it, whose withdrawal is final,
	/// and one published here crossed no hop.
	pub(super) fn hunts(hops: &super::Hops, node: Option<crate::route::NodeName>) -> bool {
		node.is_none() && !hops.is_empty()
	}

	/// The publisher a hop chain starts at, if it names one.
	pub(super) fn publisher(hops: &super::Hops) -> Option<super::Hop> {
		hops.iter().next().copied().filter(|hop| *hop != super::Hop::UNKNOWN)
	}

	/// Whether `identity` and `other` may be one broadcast that reached here over two
	/// sessions: each session mints its own identity for a hop chain, which carries none.
	pub(super) fn same_stream(identity: &crate::Identity, other: &crate::Identity) -> bool {
		identity == other || (identity.is_minted() && other.is_minted())
	}

	/// Whether a restart onto `meta` may be a fall back from the `delivered` route onto
	/// a worse path to its publisher, which a withdrawal hunts through: the update hold
	/// waits it out as it does an update. A replacement session ranks the same and
	/// another publisher's broadcast names another first hop, so neither waits.
	pub(super) fn falls_back(delivered: &super::Delivered, meta: &super::RouteMeta) -> bool {
		hunts(&meta.0, meta.6)
			&& delivered.publisher.is_some()
			&& delivered.publisher == publisher(&meta.0)
			&& same_stream(&delivered.identity, &meta.3)
			&& (meta.1, meta.0.len()) > delivered.rank
	}
}
use lite06_churn::{DEFAULT_UPDATE_HOLD, RETRACT_QUARANTINE};

impl Default for Config {
	/// A node minted per origin, with no byte target and the default idle expiry.
	#[expect(deprecated, reason = "Preserve the legacy cache duration ceiling until removal")]
	fn default() -> Self {
		let pool = cache::Pool::new(cache::Config::default().with_expiry(cache::DEFAULT_EXPIRY));
		Self {
			resolver: None,
			node: None,
			max_hops: MAX_HOP_LIMIT,
			pool,
			cache_duration: None,
			proxy: false,
			update_hold: DEFAULT_UPDATE_HOLD,
			standby: false,
		}
	}
}

impl Config {
	/// Config for the given origin node with no byte target and the default idle expiry.
	///
	/// Behind the `test-support` feature: a test's door, not an API. A Node ID kept across
	/// runs would merge them on lite-07.
	#[cfg(any(test, feature = "test-support"))]
	pub fn new(node: impl Into<crate::NodeId>) -> Self {
		Self {
			node: Some(node.into().into()),
			..Self::default()
		}
	}

	/// Hold route updates for `hold` rather than the default; see the field's notes.
	///
	/// Behind the `test-support` feature: a test's door, not an API.
	#[cfg(feature = "test-support")]
	pub fn with_update_hold(mut self, hold: Duration) -> Self {
		self.update_hold = hold;
		self
	}

	/// How long announce cursors hold a changed route; see [`Self::with_update_hold`].
	///
	/// Behind the `test-support` feature: a test's door, not an API.
	#[cfg(feature = "test-support")]
	pub fn update_hold(&self) -> Duration {
		self.update_hold
	}
}

impl From<NonZeroU64> for Hop {
	/// A local hop: its non-zero id can be excluded for loop detection.
	fn from(id: NonZeroU64) -> Self {
		Self { id: id.get() }
	}
}

impl From<crate::NodeId> for Hop {
	/// The hop a node stamps: its non-zero id can be excluded for loop detection.
	fn from(node: crate::NodeId) -> Self {
		Self { id: node.get() }
	}
}

impl fmt::Display for Hop {
	fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
		self.id.fmt(f)
	}
}

impl<V> Encode<V> for Hop {
	fn encode(&self, w: &mut Encoder<'_>, _: V) -> Result<(), EncodeError> {
		w.varint(self.wire_id(w.form()))
	}
}

impl<'a, V> Decode<'a, V> for Hop {
	fn decode(r: &mut Decoder<'a>, _: V) -> Result<Self, DecodeError> {
		Ok(Self::from_wire(r.varint()?))
	}
}

/// Maximum number of origins (hops) an [`Hops`] can hold.
///
/// Caps pathological or loop-induced announcements at a reasonable cluster
/// diameter; appending past this limit returns [`InvalidHop::TooMany`] rather than
/// silently truncating.
pub(super) const MAX_HOPS: usize = 32;

/// The default and highest [`Config::max_hops`].
const MAX_HOP_LIMIT: NonZeroUsize = NonZeroUsize::new(MAX_HOPS).unwrap();

/// Bounded, loop-free list of [`Hop`] entries: the hop chain of a broadcast.
///
/// Guarantees `len() <= MAX_HOPS` and that no non-zero [`Hop`] appears twice. Both
/// are wire rules, and both hold wherever a list exists rather than only where one was
/// parsed, so a chain that a conforming receiver would reject cannot be built and sent.
/// Construct via [`Hops::new`] + [`Hops::push`], or fall back to the
/// fallible [`TryFrom<Vec<Hop>>`].
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub(crate) struct Hops(Vec<Hop>);

/// Why a [`Hop`] cannot join a [`Hops`] chain.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum InvalidHop {
	/// The list is already at its hop-count cap, which a real path never reaches and a
	/// loop does.
	TooMany,

	/// The id is already in the list. A chain that revisits a hop looped, which every
	/// receiver of it must reject, so it must not be built in the first place. The
	/// reserved id 0 identifies nothing and may repeat.
	Duplicate,
}

impl fmt::Display for InvalidHop {
	fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
		match self {
			Self::TooMany => write!(f, "too many hops (max {MAX_HOPS})"),
			Self::Duplicate => write!(f, "hop already in the chain"),
		}
	}
}

impl std::error::Error for InvalidHop {}

impl From<InvalidHop> for DecodeError {
	fn from(err: InvalidHop) -> Self {
		match err {
			InvalidHop::TooMany => DecodeError::BoundsExceeded,
			InvalidHop::Duplicate => DecodeError::InvalidValue,
		}
	}
}

impl Hops {
	/// Create an empty list.
	pub fn new() -> Self {
		Self(Vec::new())
	}

	/// Append an [`Hop`], rejecting anything a conforming receiver would.
	///
	/// Fails with [`InvalidHop::TooMany`] once the list is full, and with
	/// [`InvalidHop::Duplicate`] for an id already in the chain, which is a loop. The
	/// reserved id 0 identifies nothing, so it may repeat.
	pub fn push(&mut self, hop: Hop) -> Result<(), InvalidHop> {
		if self.0.len() >= MAX_HOPS {
			return Err(InvalidHop::TooMany);
		}
		if hop != Hop::UNKNOWN && self.0.contains(&hop) {
			return Err(InvalidHop::Duplicate);
		}
		self.0.push(hop);
		Ok(())
	}

	/// Returns true if any entry matches `hop`.
	pub fn contains(&self, hop: &Hop) -> bool {
		self.0.contains(hop)
	}

	/// Number of entries currently in the list (always `<= MAX_HOPS`).
	pub fn len(&self) -> usize {
		self.0.len()
	}

	/// Whether the list contains no entries.
	pub fn is_empty(&self) -> bool {
		self.0.is_empty()
	}

	/// Iterate over the entries in hop order (oldest first).
	pub fn iter(&self) -> std::slice::Iter<'_, Hop> {
		self.0.iter()
	}

	/// Borrow the entries as a slice.
	#[cfg(test)]
	pub fn as_slice(&self) -> &[Hop] {
		&self.0
	}

	/// The entries' ids, in hop order, reusing the list's allocation.
	#[cfg(all(feature = "async", any(test, feature = "_fuzz")))]
	pub(crate) fn into_ids(self) -> Vec<u64> {
		self.0.into_iter().map(|hop| hop.id).collect()
	}
}

impl TryFrom<Vec<Hop>> for Hops {
	type Error = InvalidHop;

	fn try_from(v: Vec<Hop>) -> Result<Self, Self::Error> {
		if v.len() > MAX_HOPS {
			return Err(InvalidHop::TooMany);
		}
		// MAX_HOPS is 32, so the quadratic scan is cheaper than allocating a set.
		for (i, hop) in v.iter().enumerate() {
			if *hop != Hop::UNKNOWN && v[i + 1..].contains(hop) {
				return Err(InvalidHop::Duplicate);
			}
		}
		Ok(Self(v))
	}
}

impl<'a> IntoIterator for &'a Hops {
	type Item = &'a Hop;
	type IntoIter = std::slice::Iter<'a, Hop>;

	fn into_iter(self) -> Self::IntoIter {
		self.iter()
	}
}

impl<V: Copy> Encode<V> for Hops {
	fn encode(&self, w: &mut Encoder<'_>, version: V) -> Result<(), EncodeError> {
		w.varint(self.0.len() as u64)?;
		for origin in &self.0 {
			origin.encode(w, version)?;
		}
		Ok(())
	}
}

impl<'a, V: Copy> Decode<'a, V> for Hops {
	fn decode(r: &mut Decoder<'a>, version: V) -> Result<Self, DecodeError> {
		let count = r.varint()? as usize;
		if count > MAX_HOPS {
			return Err(DecodeError::BoundsExceeded);
		}
		// Through `push`, so a chain that revisits a hop is rejected here rather than
		// entering the model and being forwarded on to a receiver that must close on it.
		let mut list = Self(Vec::with_capacity(count));
		for _ in 0..count {
			list.push(Hop::decode(r, version)?)?;
		}
		Ok(list)
	}
}

/// The highest route cost, shared by every wire version.
const MAX_COST: u64 = kixel_net::route::MAX_COST;

/// The static cost of pulling content through a route; lower wins.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, PartialOrd, Ord)]
pub struct Cost(u64);

impl Cost {
	/// Price a route, saturating at the wire ceiling.
	pub const fn new(cost: u64) -> Self {
		Self(if cost > MAX_COST { MAX_COST } else { cost })
	}

	/// The accumulated route price.
	pub const fn value(self) -> u64 {
		self.0
	}

	/// The wire ceiling every price saturates at.
	pub(crate) const MAX: Self = Self(MAX_COST);

	/// A peer without a wire cost: the same as [`Cost::default`], so only the
	/// local link price counts.
	#[cfg_attr(not(any(feature = "async", test)), expect(dead_code, reason = "async-only"))]
	pub(crate) const UNKNOWN: Self = Self(0);

	/// Add a link's static price without overflowing the wire ceiling.
	#[cfg_attr(not(any(feature = "async", test)), expect(dead_code, reason = "async-only"))]
	pub(crate) fn charged(self, link_cost: u64) -> Self {
		Self::new(self.0.saturating_add(link_cost))
	}
}

impl From<u64> for Cost {
	fn from(cost: u64) -> Self {
		Self::new(cost)
	}
}

/// How much an endpoint prefers a link over its others; higher wins.
///
/// Every link starts at the neutral [`Priority::default`] (0), which is also what
/// a broadcast published locally ranks. A positive value promotes a link and a
/// negative one demotes it. See [`Producer::with_priority`].
///
/// This ranks a route's link, as a Route Offer's priority does. A
/// [`track::Subscription`](crate::track::Subscription)'s `priority` ranks one
/// subscription against the others sharing a connection.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct Priority(i8);

impl Priority {
	/// Rank a link.
	pub const fn new(priority: i8) -> Self {
		Self(priority)
	}

	/// The rank.
	pub const fn value(self) -> i8 {
		self.0
	}
}

impl From<i8> for Priority {
	fn from(priority: i8) -> Self {
		Self::new(priority)
	}
}

/// An opaque identity and epoch, comparable for equality across route events and
/// resolved broadcasts. A reconnect with a new epoch changes it even when the
/// stream identity stays the same. It does not distinguish paths or relay hops.
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub struct Incarnation(pub(super) Identity, pub(super) u64);

/// The stream a received route serves and what using it costs: read-only facts on an
/// announcement.
///
/// Carried by [`Announce::route`]. A route claims capability, not inventory: it says
/// paths under its prefix are servable, never that any specific broadcast exists. The
/// common convention is that a publisher announces each broadcast's exact path with
/// [`Producer::route`], so subscribers can enumerate broadcasts; a service instead
/// announces one short prefix with [`Producer::claim`] and answers whatever is
/// requested beneath it.
///
/// Applications never build one: a [`Route`] takes [`RouteOptions`], and the origin
/// and the relays fill in the rest.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct RouteInfo {
	/// The stream the route serves; see [`Self::identity`]. Always set on a route the
	/// origin delivers. Given to a route a session lands, `None` mints one.
	pub(crate) identity: Option<Identity>,

	/// Orders the incarnations of one identity: among its routes at one prefix only the
	/// highest epoch is eligible. Never compared across identities, and never shown to
	/// readers.
	pub(crate) epoch: u64,

	/// The chain of origins the route has traversed, oldest first. Each relay appends its
	/// own hop when forwarding; used for loop detection and as the selection tie-break. A
	/// 0 entry is the anonymous mark and travels unchanged, ranking the route below every
	/// fully identified one. A route announced on this origin has none.
	pub(crate) hops: Hops,

	/// What pulling content via this route costs; see [`Self::cost`].
	pub(crate) cost: Cost,

	/// The credential the request advertising this route carries, from
	/// `auth::Handle::add`, or `None` for the session's scope.
	///
	/// Only a session built on the handle that issued it carries it, as the token on its
	/// moq-transport PUBLISH_NAMESPACE: any other session, the inline NAMESPACE answering a
	/// solicited SUBSCRIBE_NAMESPACE, and moq-lite (which rides the session's scope)
	/// advertise the route unnamed. Swapping it is an update that renews the request with
	/// REQUEST_UPDATE. A handle passed to
	/// `Client::with_auth` presents it on every session it backs, so the route keeps it
	/// across a reconnect. Local, like [`Self::peer_node`]: a relay never forwards it.
	pub(crate) auth: Option<crate::auth::Credential>,

	/// The announcing session's declared or assigned identity.
	///
	/// Local selection state: split-horizon matches this as well as the chain, so a
	/// route is never advertised back to the session it came from even when that
	/// session withheld an identity (hop 0). Never forwarded.
	pub(crate) via: Hop,

	/// The id this end assigned the session the route arrived on, or `None` for a route
	/// no session landed; see [`Self::peer_node`]. Never forwarded.
	pub(crate) peer_node: Option<crate::NodeId>,

	/// The forwarding node whose claim the route follows, for a route the lite-07 route
	/// layer serves: a request resolved through it reaches that node's claim. `None`
	/// for a route this node serves itself, published here or learned over an older
	/// version.
	pub(crate) node: Option<crate::route::NodeName>,

	/// How the route layer ranks the route among those of its claim; see [`Lane`].
	pub(crate) lane: Lane,

	/// The route ranks below every other available one; see [`Self::draining`].
	pub(crate) draining: bool,

	/// Whether a usable path reaches the route's origin; see [`Self::available`].
	pub(crate) available: bool,

	/// The lite-07 route layer reached it across a marked link, though the session it
	/// arrived on is not one: it is hidden from an upstream reader, as a route learned on
	/// a [`Link::Upstream`] handle is, so this origin never carries it between two
	/// upstreams. Local, like [`Self::via`]: never forwarded.
	pub(crate) marked: bool,
}

impl RouteInfo {
	/// No route yet: no identity, hops, cost or credential, entered here. Crate-private
	/// because a delivered route always names an identity.
	pub(crate) fn new() -> Self {
		Self {
			identity: None,
			epoch: 0,
			hops: Hops::new(),
			cost: Cost::default(),
			auth: None,
			via: Hop::UNKNOWN,
			peer_node: None,
			node: None,
			lane: Lane::default(),
			draining: false,
			available: true,
			marked: false,
		}
	}
}

/// How the lite-07 route layer ranks a route it serves: one per forwarding node claiming
/// the broadcast that a route reaches. Only the closest is primary, which a reader here
/// follows; a request a peer forwards follows the one it names.
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub(crate) struct Lane {
	/// The closest way across every claimant of the broadcast, which a reader here follows.
	pub primary: bool,
	/// The way the route layer sends its claimant's route on by, so the only one of that
	/// claimant's ways a neighbour's readers reach through this node: one per claimant.
	pub exported: bool,
	/// The lowest priority of a link on the way to the publisher, which ranks the route
	/// where a session's priority does, or `None` for a route the route layer does not
	/// serve.
	pub priority: Option<i8>,
	/// How many segments the claim's own prefix lacks of the path it entered at, which a
	/// stream presenting a broader claim at a narrower request reports: 0 for a claim
	/// exactly there. The longer prefix wins, so a claim at 0 outranks every broader one.
	/// A path has at most 32 segments, so a byte holds it, and the route entry stays small.
	pub above: u8,
	/// Which showing of the claim the route layer serves: a new one each time the claim
	/// is shown again after every copy of it left, so a copy retired late never retires
	/// the copies a later showing serves. See [`Claim::retire`].
	pub lifecycle: u64,
}

impl Default for Lane {
	fn default() -> Self {
		Self {
			primary: true,
			exported: true,
			priority: None,
			above: 0,
			lifecycle: 0,
		}
	}
}

impl RouteInfo {
	/// The stream the route serves: routes with one identity serve one continuous
	/// key space, so a subscription resumes from one to another. Pass it to
	/// [`Consumer::request`] to pin this stream.
	pub fn identity(&self) -> &Identity {
		self.identity.as_ref().expect("a delivered route has an identity")
	}

	/// Match this route to a [resolved broadcast](broadcast::Consumer::incarnation).
	pub fn incarnation(&self) -> Incarnation {
		Incarnation(self.identity().clone(), self.epoch)
	}

	/// What pulling content via this route costs, accumulated per link: lower wins
	/// among routes of the same link priority and anonymity, with ties broken by a
	/// broadcast published on this origin, then hop length, then a hash of the identity
	/// and the requested path (except for a route that entered here, at its own path),
	/// and finally the most recently announced route. See [`Cost`].
	pub fn cost(&self) -> Cost {
		self.cost
	}

	/// Whether a usable path reaches the route's origin. An unavailable route is held:
	/// the network lost every path to it but may recover one, so the announcement stays.
	/// It ranks below every available claim of its prefix, a draining one included, though a
	/// more specific claim still shadows a broader one, and requests through it may fail until
	/// it recovers: request again once it turns available.
	pub fn available(&self) -> bool {
		self.available
	}

	/// Whether the route ranks below every other available one, whatever its priority or
	/// cost, yet above one held unavailable, and still serves when nothing else does: the
	/// session it arrived on is going away (the peer sent a GOAWAY), or its transport
	/// reports the peer stale, or a lite-07 path to its origin
	/// crosses such a session.
	/// A stale session's routes stop draining once the peer is live again.
	///
	/// A ranking state, never a saturated metric: a relay advertises a draining route at its
	/// real cost, and only lite-07 carries the flag on the wire.
	pub fn draining(&self) -> bool {
		self.draining
	}

	/// Serve a stable `identity` at `epoch`; see [`RouteOptions::with_identity`].
	#[cfg_attr(not(any(feature = "async", test)), expect(dead_code, reason = "async-only"))]
	pub(crate) fn with_identity(mut self, identity: Identity, epoch: u64) -> Self {
		self.identity = Some(identity);
		self.epoch = epoch;
		self
	}

	/// Replace the hop chain.
	#[cfg_attr(not(any(feature = "async", test)), expect(dead_code, reason = "async-only"))]
	pub(crate) fn with_hops(mut self, hops: Hops) -> Self {
		self.hops = hops;
		self
	}

	/// Set the cost: lower wins among routes covering the same prefix and anonymity.
	#[cfg_attr(not(any(feature = "async", test)), expect(dead_code, reason = "async-only"))]
	pub(crate) fn with_cost(mut self, cost: impl Into<Cost>) -> Self {
		self.cost = cost.into();
		self
	}

	/// Set the credential the advertising request carries; see [`Self::auth`].
	#[cfg(all(test, feature = "async"))]
	pub(crate) fn with_auth(mut self, auth: crate::auth::Credential) -> Self {
		self.auth = Some(auth);
		self
	}

	/// The announcing session's declared or assigned identity, for split-horizon.
	///
	/// Not part of the advertised route: an assigned identity is private selection
	/// state and must not be forwarded.
	#[cfg_attr(not(any(feature = "async", test)), expect(dead_code, reason = "async-only"))]
	pub(crate) fn with_via(mut self, via: Hop) -> Self {
		self.via = via;
		self
	}

	/// Attribute the route to the session it arrived on, by the id this end assigned the
	/// peer; see [`Self::peer_node`].
	#[cfg_attr(not(any(feature = "async", test)), expect(dead_code, reason = "async-only"))]
	pub(crate) fn with_peer_node(mut self, node: crate::NodeId) -> Self {
		self.peer_node = Some(node);
		self
	}

	/// The forwarding node whose claim a route-layer route follows.
	#[cfg_attr(not(any(feature = "async", test)), expect(dead_code, reason = "async-only"))]
	pub(crate) fn with_node(mut self, node: Option<crate::route::NodeName>) -> Self {
		self.node = node;
		self
	}

	/// Follow the route layer's route `lane`; see [`Self::lane`].
	#[cfg_attr(not(any(feature = "async", test)), expect(dead_code, reason = "async-only"))]
	pub(crate) fn with_lane(mut self, lane: Lane) -> Self {
		self.lane = lane;
		self
	}

	/// Rank the route last, or not; see [`Self::draining`].
	#[cfg_attr(not(any(feature = "async", test)), expect(dead_code, reason = "async-only"))]
	pub(crate) fn with_draining(mut self, draining: bool) -> Self {
		self.draining = draining;
		self
	}

	/// Mark whether a usable path reaches the route's origin; see [`Self::available`].
	#[cfg_attr(not(any(feature = "async", test)), expect(dead_code, reason = "async-only"))]
	pub(crate) fn with_available(mut self, available: bool) -> Self {
		self.available = available;
		self
	}

	/// Hide the route from upstream readers, or not; see [`Self::marked`].
	#[cfg_attr(not(any(feature = "async", test)), expect(dead_code, reason = "async-only"))]
	pub(crate) fn with_marked(mut self, marked: bool) -> Self {
		self.marked = marked;
		self
	}

	/// Whether this route passed through an anonymous hop.
	///
	/// True when the chain holds a 0 anywhere, including Lite03 hop-count
	/// placeholders. An anonymous route ranks below every fully identified one,
	/// whatever the costs say. An empty chain is a local announcement, not the
	/// anonymous mark; ingress fills a received empty list with 0 before it
	/// enters the table.
	#[cfg(test)]
	pub(crate) fn is_anonymous(&self) -> bool {
		self.hops.iter().any(|hop| *hop == Hop::UNKNOWN)
	}

	/// Returns the node id of the session the route entered this origin through, or `None`
	/// for a route that entered here.
	///
	/// This is the id the session assigned its peer, which `Session::peer_node` reports,
	/// so a caller compares the two directly: the node passed to `Client::with_peer_node`
	/// or `server::Handshake::with_peer_node`, else a fresh random one per session. It is
	/// never the id the peer declares (`server::Handshake::declared_node`), so it reads the
	/// same on every protocol version. Two sessions report the same id only when
	/// given the same node, such as two sessions to one peer that are both pinned to it.
	///
	/// Only a route that arrived on a [`Link::Peer`] or [`Link::Upstream`] handle is
	/// attributed: a client session on the default [`Link::Local`] subscriber origin reads
	/// `None`, as a route published in-process does, and so does a route a peer handle
	/// announced in-process, with no session behind it. Readers see only the selected route
	/// of each prefix, so a standby route through one session is not delivered while
	/// another session's route is selected.
	pub fn peer_node(&self) -> Option<crate::NodeId> {
		self.peer_node
	}
}

/// How an application advertises a [`Route`]: its visibility at creation, its price,
/// its credential, and, rarely, a stable identity.
///
/// The default announces at once, at cost 0, under the session's scope, serving a
/// fresh random identity minted when the route is created.
#[derive(Clone, Debug, Default)]
pub struct RouteOptions {
	hidden: bool,
	cost: Cost,
	auth: Option<crate::auth::Credential>,
	identity: Option<(Identity, u64)>,
}

impl RouteOptions {
	/// Create the route hidden: it exists for nobody until [`Route::announce`].
	///
	/// For a publisher that fills its catalog first, or answers a negotiation, before
	/// readers may find it.
	pub fn hidden() -> Self {
		Self {
			hidden: true,
			..Self::default()
		}
	}

	/// Set the cost: lower wins among routes covering the same prefix and anonymity.
	/// A publisher prices content it already produces at zero, and content it would
	/// have to start producing on demand higher.
	pub fn with_cost(mut self, cost: impl Into<Cost>) -> Self {
		self.cost = cost.into();
		self
	}

	/// Set the credential the advertising request carries, from `auth::Handle::add`.
	///
	/// Only a session built on the handle that issued it presents it, as the token on
	/// its moq-transport PUBLISH_NAMESPACE; every other session advertises the route
	/// under its own scope.
	pub fn with_auth(mut self, auth: crate::auth::Credential) -> Self {
		self.auth = Some(auth);
		self
	}

	/// Serve a stable `identity` at `epoch`, in place of a freshly minted one.
	///
	/// Only for a publisher that continues the identity's key space across restarts,
	/// announcing a higher `epoch` each time, such as a counter persisted on disk. Readers
	/// stitch every route of one identity together, so a publisher that restarts its
	/// group keys under an old identity splices unrelated groups into their tracks.
	/// The highest epoch wins over every older one of the identity, cheaper or not.
	/// Naming an identity grants nothing: publishing still needs the path's grant.
	pub fn with_identity(mut self, identity: Identity, epoch: u64) -> Self {
		self.identity = Some((identity, epoch));
		self
	}

	/// The route metadata these options advertise: the price, the credential, and the
	/// identity they name, if any.
	fn info(&self) -> RouteInfo {
		RouteInfo {
			identity: self.identity.as_ref().map(|(identity, _)| identity.clone()),
			epoch: self.identity.as_ref().map_or(0, |(_, epoch)| *epoch),
			cost: self.cost,
			auth: self.auth.clone(),
			..RouteInfo::new()
		}
	}
}

static NEXT_CONSUMER_ID: AtomicU64 = AtomicU64::new(0);

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord)]
struct ConsumerId(u64);

impl ConsumerId {
	fn new() -> Self {
		Self(NEXT_CONSUMER_ID.fetch_add(1, Ordering::Relaxed))
	}
}

/// FNV-1a 64 of `path`, then `bytes`, from the offset basis `seed`.
///
/// FNV-1a, not the std hasher: its output is fixed across Rust versions and
/// builds, which matters when nodes run mismatched binaries during a rolling
/// deploy and still need to agree on the same route. Mixing the path in spreads
/// equal routes across different paths rather than funneling onto one.
fn fnv(seed: u64, path: &str, bytes: impl IntoIterator<Item = u8>) -> u64 {
	const FNV_PRIME: u64 = 0x0000_0100_0000_01b3;

	let mut hash = seed;
	for byte in path.as_bytes().iter().copied().chain(bytes) {
		hash = (hash ^ u64::from(byte)).wrapping_mul(FNV_PRIME);
	}
	hash
}

/// The draft's Rendezvous Hash: standard FNV-1a 64 of the requested path, then the
/// identity, which reads the same on every node, so every relay picks the same one.
fn rendezvous(path: &str, identity: &Identity) -> u64 {
	fnv(0xcbf2_9ce4_8422_2325, path, identity.as_str().bytes())
}

/// The hash that spreads a pool's named identities over `path`s: a named identity reads
/// the same on every node, so every relay picks the same one. Its basis is
/// `spreadHash`'s in `js/net`.
fn identity_key(path: &str, identity: &Identity) -> u64 {
	fnv(0x420C0DECB00B, path, identity.as_str().bytes())
}

/// The highest epoch each identity reaches among a set of candidates, per claim: an older
/// incarnation of an identity is never eligible, however cheap, since its publisher was
/// replaced. A claim is its own prefix ([`RouteEntry::claimed`]), wherever it is filed, so a
/// broader claim shown at a prefix is another claim than the one made there, and its epoch
/// supersedes nothing of it. Built in one pass, so ranking N candidates stays linear. Only
/// epochs above 0 are kept, since nothing is below 0: the common case, where every identity
/// announces epoch 0, allocates nothing.
struct Epochs<'a>(HashMap<(&'a str, &'a Identity), u64>);

impl<'a> Epochs<'a> {
	fn of(candidates: impl Iterator<Item = &'a RouteEntry>) -> Self {
		let mut highest = HashMap::new();
		for entry in candidates.filter(|entry| entry.epoch > 0) {
			let epoch = highest.entry((entry.claimed(), &entry.identity)).or_insert(0);
			*epoch = (*epoch).max(entry.epoch);
		}
		Self(highest)
	}

	/// Whether a candidate carries `entry`'s identity at a higher epoch on the same claim.
	fn superseded(&self, entry: &RouteEntry) -> bool {
		// Checked first, so the common case never walks the entry's prefix for its claim.
		!self.0.is_empty()
			&& self
				.0
				.get(&(entry.claimed(), &entry.identity))
				.is_some_and(|&highest| highest > entry.epoch)
	}
}

/// The showings of claims among a set of candidates whose closest way ([`Lane::primary`]) is
/// one of them, by [`Lane::lifecycle`] (unique on its node) and identity. Their other ways then
/// never yield the path. The route layer keeps that way at least as available and as undrained
/// as every other way to the showing, but each way changes as its own session applies it, so
/// mid-change another way can look better and win the path for a moment: a detour to the
/// dearer way and back, which a reader sees as two moves. Once the closest way leaves the
/// candidates, as when its session closes, the others rank as usual. Built in linear time, like
/// [`Epochs`], so ranking stays linear; a set with no other way allocates nothing.
struct Closest<'a>(HashSet<(u64, &'a Identity)>);

impl<'a> Closest<'a> {
	fn of(candidates: impl Iterator<Item = &'a RouteEntry> + Clone) -> Self {
		match candidates
			.clone()
			.any(|entry| entry.node.is_some() && !entry.lane.primary)
		{
			true => Self(
				candidates
					.filter(|entry| entry.node.is_some() && entry.lane.primary)
					.map(|entry| (entry.lane.lifecycle, &entry.identity))
					.collect(),
			),
			false => Self(HashSet::new()),
		}
	}

	/// Whether `entry` is another way to a showing whose closest way is a candidate.
	fn standby(&self, entry: &RouteEntry) -> bool {
		!self.0.is_empty()
			&& entry.node.is_some()
			&& !entry.lane.primary
			&& self.0.contains(&(entry.lane.lifecycle, &entry.identity))
	}
}

/// Ordering key for an eligible route entry resolving `path` (see [`Epochs`]), among the
/// candidates of one claim tier: its [`route_rank`], then how a tie between equally ranked
/// routes breaks, then the newest announcement. Lower wins. A caller ranks claims by
/// specificity first (see [`RouteEntry::specificity`]), since the most specific claim wins
/// outright, however far its route's cost or state ranks below a broader one. `path` is what
/// is being resolved: the requested path for a request, the prefix itself for an
/// advertisement.
///
/// A tie between two lite-07 claims goes by a rendezvous hash of the identity and `path`,
/// then the node claiming it, as every node that knows the claim ranks it. Any other tie
/// beneath `path` goes first by a hash of a named identity and `path`, which spreads a pool
/// of identities at one prefix: each path picks its own winner, and a named identity reads
/// alike on every node, so every node picks the same one. Then, between the routes of one
/// identity, or of identities a session minted (which no other node shares, so a hash of
/// them agrees with nothing), the route that has held its rank longest
/// ([`RouteEntry::since`]): a route of equal rank that arrives later never displaces the
/// one in use, which would restart it downstream, and in turn at every relay downstream
/// that ranks it alike. When the route in use leaves, the next oldest takes over. The hop
/// chain refuses loops, not this order, so keeping a route forms none.
///
/// A route that entered here for exactly `path` ties to the newest announcement: no other
/// node ranks it, and a restarted publisher announces under a new identity, so the restart
/// takes over at once instead of after the transport retires its old session.
fn route_order(path: &Path, entry: &RouteEntry) -> RouteOrder {
	let tie = match (entry.node, entry.link == Link::Local && entry.prefix == *path) {
		(_, true) => (0, 0),
		// Every node that knows the claim ranks its identity alike, and then the nodes
		// claiming it: one publisher reaches several over several sessions.
		(Some(node), false) => (rendezvous(path.as_str(), &entry.identity), node.relay.get()),
		(None, false) => match entry.identity.is_minted() {
			true => (0, entry.since),
			false => (identity_key(path.as_str(), &entry.identity), entry.since),
		},
	};
	(route_rank(entry), tie, Reverse(entry.id))
}

/// The key [`route_order`] ranks an entry by: lower wins.
type RouteOrder = (RouteRank, (u64, u64), Reverse<u64>);

/// How good a route is, ties aside: lower wins. First a route that reaches its origin (see
/// [`RouteInfo::available`]), then one that is not draining (see [`RouteInfo::draining`]), so
/// a peer that sent a GOAWAY ranks below every live route yet above one held unavailable,
/// which may serve nothing. Then the route layer's closest way to a broadcast ahead of its
/// others ([`Lane::primary`]). Then the higher link [`Priority`], so metrics from different
/// operators are never compared. Then an identified chain (no 0) outranks an anonymous one
/// regardless of cost, then the cheapest cost, then a broadcast published on this origin (it
/// serves what is here, not a claim that has to ask), then the shortest hop chain. The
/// availability, drain, priority and cost tiers are the draft's (Resolution), as the route
/// layer ranks the claims of one filing ([`crate::route::relay::claim_order`]).
fn route_rank(entry: &RouteEntry) -> RouteRank {
	// A lite-07 claim ranks as the one hop to its origin node: the rest of its hops are
	// the moq-lite-06 chain it carries only for loop detection and translation.
	let (anonymous, hops) = match entry.node {
		Some(_) => (false, 1),
		None => (entry.is_anonymous(), entry.hops.len()),
	};
	(
		!entry.available,
		entry.draining,
		// The route layer's closest way ahead of its others to the same broadcast. Below
		// availability, since the route layer marks every way to a broadcast available or
		// none: a live identity's other way outranks a dead one held unavailable while a
		// route change moves its closest way to another session. Below the drain, since the
		// route layer ranks a draining claim below every other, so its closest way drains
		// only once every way does. Within one showing the closest way leads whatever its
		// flags, while it is a candidate ([`Closest`]).
		!entry.lane.primary,
		Reverse(entry.link_priority()),
		anonymous,
		entry.cost,
		!entry.local,
		hops,
	)
}

/// The key [`route_rank`] ranks an entry by: lower wins.
type RouteRank = (bool, bool, bool, Reverse<Priority>, bool, Cost, bool, usize);

/// The first non-anonymous (`id != 0`) hop in `hops`, matching `OwnClaims::apply`'s
/// filtering of `Hop::UNKNOWN` when populating `claim.chain`.
fn first_identified_hop(hops: &Hops) -> Option<u64> {
	hops.iter().map(|hop| hop.id()).find(|id| *id != 0)
}

/// How many non-anonymous (`id != 0`) hops precede `claimant` in `hops`.
///
/// Within a single routing domain, a minted lite-07 claim's chain carries its lite-06
/// hops followed by its claiming relay (`subscriber/routed.rs`), so this counts its
/// lite-06 depth. Across a scoped-grant crossing, stamped boundary relays conservatively
/// overcount depth, never suppressing wrongly or oscillating.
fn lite06_hops_before(hops: &Hops, claimant: u64) -> usize {
	hops.iter()
		.map(|hop| hop.id())
		.take_while(|id| *id != claimant)
		.filter(|id| *id != 0)
		.count()
}

/// TEMPORARY MIGRATION (lite-06 -> lite-07): whether a scoped upstream is told the claim
/// of exported way `entry`. `Router::stands` tells it the closest claim it may be told,
/// whichever claimant's: one no marked link reached, whose chain fits the hop limit once
/// this relay stamps it. It also reserves the hop a forwarding upstream stamps as it takes
/// the claim (`takes`), and `hops` names the claimant past the chain, so it overcounts on
/// purpose: at the boundary it may keep a redundant minted claim, never suppress a route
/// the upstream cannot take.
fn upstream_visible(entry: &RouteEntry) -> bool {
	!entry.marked && entry.link != Link::Upstream && entry.hops.len() + 2 < kixel_net::route::MAX_HOPS
}

/// TEMPORARY MIGRATION (lite-06 -> lite-07), delete once no pre-lite-07 relay joins
/// a mesh: reference specification of whether a live lite-07 route `other` at the same
/// prefix strictly dominates a learned pre-lite-07 transit route `entry`
/// (`Link::Peer` / `Link::Upstream`), so `OwnClaims` need not re-advertise `entry` as a
/// redundant minted claim. Production lookups use the indexed [`Dominators`] structure on
/// [`Entries`]; tests verify the index matches this oracle on every entry.
#[cfg(test)]
fn dominated_by(entry: &RouteEntry, other: &RouteEntry) -> bool {
	if entry.node.is_some() || entry.link == Link::Local {
		return false;
	}
	let Some(other_node) = other.node else {
		return false;
	};
	// The route layer sends on only each claimant's exported way, so another way never
	// reaches the readers a minted claim would.
	if !other.lane.exported || !other.live() || !other.available || !other.authorizes_subtree() {
		return false;
	}
	// Never let a broader claim suppress a narrower broadcast.
	if other.lane.above > entry.lane.above {
		return false;
	}
	// An unmarked peer route reaches upstream peers, so only a lite-07 route visible to
	// upstream readers may suppress it (matching `Horizon::admits` with `upstream: true`).
	if entry.link != Link::Upstream && !upstream_visible(other) {
		return false;
	}

	let entry_priority = Reverse(entry.link_priority());
	let other_priority = Reverse(other.link_priority());
	let entry_first = first_identified_hop(&entry.hops);
	let entry_hops = entry.hops.iter().filter(|hop| hop.id() != 0).count();

	if !other.identity.is_minted() {
		// Real lite-07 claims never crossed lite-06 (any hops in `other.hops` come from
		// scoped-grant federation), so they carry 0 lite-06 hops. Because lite-06 carries no
		// `Identity`, a real lite-07 claim at the same path intentionally suppresses remote
		// lite-06 transit routes until it becomes unavailable.
		return (other_priority, 0usize, other.cost) < (entry_priority, entry_hops.max(1), entry.cost);
	}

	// Both claims are minted: compare lite-06 hop count only when both identify the same
	// origin hop so two independent lite-06 publishers at one path never suppress each
	// other. An anonymous-only chain is suppressed only on strictly better `(priority, cost)`.
	match entry_first {
		Some(first) => {
			if first_identified_hop(&other.hops) != Some(first) {
				return false;
			}
			let other_hops = lite06_hops_before(&other.hops, other_node.relay.get());
			(other_priority, other_hops, other.cost) < (entry_priority, entry_hops, entry.cost)
		}
		None => (other_priority, other.cost) < (entry_priority, entry.cost),
	}
}

/// The `(hops, cost, peer_node, identity, epoch, auth, node, available, above, standing)`
/// metadata an announce cursor delivers alongside a prefix.
type RouteMeta = (
	Hops,
	Cost,
	Option<crate::NodeId>,
	Identity,
	u64,
	Option<crate::auth::Credential>,
	Option<crate::route::NodeName>,
	bool,
	u8,
	Standing,
);

/// A route's drain (see [`RouteInfo::draining`]), and its link priority for a ranked cursor
/// ([`NodeFilter::Own`]) alone: the priority changes how the route layer ranks the claim it
/// is fed, but nothing a reader sees, so no other cursor carries it.
type Standing = (bool, Option<Priority>);

/// The earlier of two optional deadlines.
fn earliest(a: Option<Instant>, b: Option<Instant>) -> Option<Instant> {
	match (a, b) {
		(Some(a), Some(b)) => Some(a.min(b)),
		(a, b) => a.or(b),
	}
}

/// A retraction's quarantine, keyed by prefix in its [`Routes`]: the
/// retracted route's publisher (none for an anonymous route, which holds
/// nothing), identity, epoch, and rank, and when the quarantine ends.
#[derive(Clone)]
struct Quarantine {
	held: Held,
	publisher: Option<Hop>,
	identity: (Identity, u64),
	rank: (Cost, usize),
}

impl Quarantine {
	/// Whether `meta` could be a stale path to the retracted publisher: the same
	/// first hop, identity (see [`lite06_churn::same_stream`]) and epoch, ranked
	/// strictly worse. A republish ranks the same and a restart carries a new identity
	/// or epoch, so neither waits.
	fn holds(&self, meta: &RouteMeta) -> bool {
		lite06_churn::hunts(&meta.0, meta.6)
			&& self.publisher.is_some_and(|hop| meta.0.iter().next() == Some(&hop))
			&& lite06_churn::same_stream(&meta.3, &self.identity.0)
			&& meta.4 == self.identity.1
			&& (meta.1, meta.0.len()) > self.rank
	}
}

/// What a [`Routes`] last delivered as an announce at a prefix.
struct Delivered {
	identity: Identity,
	/// The publisher and rank, which tell a hop chain's fall back onto a worse session's
	/// path from a restart; see [`lite06_churn::falls_back`].
	publisher: Option<Hop>,
	rank: (Cost, usize),
	/// Whether the cursor delivered the route draining; see [`Delivered::drains`].
	draining: bool,
}

impl Delivered {
	fn new(meta: &RouteMeta) -> Self {
		Self {
			identity: meta.3.clone(),
			publisher: lite06_churn::publisher(&meta.0),
			rank: (meta.1, meta.0.len()),
			draining: draining(meta),
		}
	}

	/// Whether `meta` is the route starting to drain, which the update hold never delays: it
	/// damps path hunting, which a drain is not, and a peer closing within the hold would
	/// end the route before the cursor's reader learned it drains.
	fn drains(&self, meta: &RouteMeta) -> bool {
		!self.draining && draining(meta)
	}
}

/// Whether a cursor delivers `meta` draining.
fn draining(meta: &RouteMeta) -> bool {
	meta.9.0
}

/// A pending update's hold, kept with it in its [`Routes`]'s queue.
///
/// A consumer reads the origin's clock outside the driver, where it holds the
/// driver's last reading, not the time the update arrived. So a hold first waits
/// for the driver's next reading (armed a nanosecond past the stale one, which
/// wakes the driver at once), and counts from there.
#[derive(Clone, Copy, PartialEq)]
enum Held {
	Anchoring(Instant),
	Until(Instant),
}

/// One coalesced update queued for an `Routes`.
///
/// At most one entry exists per prefix, so a slow consumer's pending set is
/// bounded by the number of distinct prefixes. A metadata change on a live route
/// overwrites the pending `Announce` (or is delivered as another active update),
/// a pending `Restart` stays one until delivered whatever metadata follows it,
/// and `UnannounceAnnounce` preserves a real retract-then-announce key.
enum PendingUpdate {
	Announce(RouteMeta),
	/// Another identity replaces the one the consumer holds (`old`), and a retraction before
	/// delivery retracts `old`. `lost` records that `old` was lost when it was replaced, the
	/// only reason a replacement knows for sure: a route merely outranked leaves no reason, so
	/// the retraction then takes the last route's.
	Restart {
		old: RouteMeta,
		lost: bool,
		new: RouteMeta,
	},
	Unannounce(RouteMeta, Gone),
	UnannounceAnnounce {
		old: RouteMeta,
		gone: Gone,
		new: RouteMeta,
	},
}

/// How a route left a cursor: the origin ended it, or this node lost it.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Gone {
	/// Its origin withdrew it, as far as this node knows: [`RouteKind::End`].
	End,
	/// This node let go of it, such as the session it arrived on closing:
	/// [`RouteKind::Offline`].
	Offline,
}

impl Gone {
	fn kind(self) -> RouteKind {
		match self {
			Self::End => RouteKind::End,
			Self::Offline => RouteKind::Offline,
		}
	}
}

// An update is taken only while collapsing it under the cursor state lock.
struct Pending {
	update: Option<PendingUpdate>,
	// A later live event must not consume an earlier snapshot entry's debt.
	owed: bool,
	/// The entry's place in delivery order: when it was queued.
	seq: u64,
	/// When a poll looks at the entry again, in [`OriginConsumerState::parked`],
	/// or `None` while it is in [`OriginConsumerState::due`].
	wake: Option<Instant>,
	/// The update hold, from the first poll that saw the entry as one.
	held: Option<Held>,
	/// For a metadata update queued over a delivered route, what the consumer saw before
	/// it: the cursor moving back to that first cancels the update.
	seen: Option<Seen>,
}

/// What a consumer was shown at a prefix, compared as [`TableCursor::update`] dedupes a
/// winner: its metadata, servability, and for a lookup the entry. It holds the route's
/// credential without presenting it, so an unread cursor keeps no replaced grant alive.
struct Seen {
	/// The metadata, less its credential.
	meta: RouteMeta,
	auth: Option<crate::auth::CredentialRef>,
	served: bool,
	/// The winning entry, for a lookup alone.
	id: Option<u64>,
}

impl Seen {
	fn new(mut route: CursorRoute, lookup: bool) -> Self {
		let auth = route.meta.5.take().map(|auth| auth.downgrade());
		Self {
			meta: route.meta,
			auth,
			served: route.served,
			id: lookup.then_some(route.id),
		}
	}

	/// Whether the cursor would deliver nothing moving from this to `meta`.
	fn shows(&self, meta: &RouteMeta, served: bool, id: u64) -> bool {
		let auth = match (&self.auth, &meta.5) {
			(None, None) => true,
			(Some(seen), Some(auth)) => seen.is(auth),
			_ => false,
		};
		let (hops, cost, peer, identity, epoch, _, node, available, above, standing) = &self.meta;
		auth && self.served == served
			&& self.id.is_none_or(|seen| seen == id)
			&& (hops, cost, peer, identity, epoch, node, available, above, standing)
				== (
					&meta.0, &meta.1, &meta.2, &meta.3, &meta.4, &meta.6, &meta.7, &meta.8, &meta.9,
				)
	}
}

impl Pending {
	/// When a poll at `now` looks at this held entry again, or `None` once its hold ended.
	fn hold(&mut self, now: Instant, hold: Duration) -> Option<Instant> {
		// The clock reads the driver's last advance, which may be stale: anchor the hold
		// on the first advance after the update arrived, by waking the driver.
		match self.held {
			None => {
				self.held = Some(Held::Anchoring(now));
				Some(now.saturating_add(Duration::from_nanos(1)))
			}
			Some(Held::Anchoring(seen)) if now <= seen => Some(seen.saturating_add(Duration::from_nanos(1))),
			Some(Held::Anchoring(_)) => {
				self.held = Some(Held::Until(now.saturating_add(hold)));
				Some(now.saturating_add(hold))
			}
			Some(Held::Until(until)) => Some(until).filter(|until| *until > now),
		}
	}
}

/// Pending updates keep their insertion order when metadata changes. Fully removing
/// cancelled entries bounds memory by prefixes with outstanding work.
///
/// Every entry sits in exactly one of `due` and `parked`, so a poll touches only
/// what changed or came due since the last one, never the entries it holds back.
#[derive(Default)]
struct OriginConsumerState {
	pending: HashMap<Path, Pending>,
	/// The entries a poll looks at next, in delivery order: queued or changed since,
	/// or come due.
	due: BTreeMap<u64, Path>,
	/// The entries held back, by when a poll looks at them again.
	parked: BTreeMap<(Instant, u64), Path>,
	next_seq: u64,
	/// Prefixes whose most recently delivered update was an announce, with the
	/// identity it named. A pending `Announce` is ambiguous on its own: it is an
	/// unseen initial announce (a retraction cancels it entirely) or a metadata
	/// update on a route the consumer already observed (a retraction must still be
	/// delivered). The identity tells a restart back to it from one onto another.
	delivered: BTreeMap<Path, Delivered>,
	/// Set by the origin's teardown: the cursor drains `pending`, then reports
	/// the end instead of parking forever on a table that can never fire again.
	ended: bool,
	/// Snapshots in flight that can present on this consumer's cursors, counted
	/// once per cursor they touch. See [`Routes::poll_synced`].
	///
	/// Changed through a read guard, so a session joining wakes none of the cursors it
	/// holds back (nothing waits on losing sync), except the last landing, which
	/// takes the write guard to owe the queue too. Only the table lock changes it.
	waiting: AtomicUsize,
	/// Pending entries from before the last snapshot landed. Synced at zero
	/// when no source is `waiting`; held metadata changes are not counted.
	owed: usize,
	/// Entries the polls have looked at, which the CPU a poll costs follows.
	#[cfg(test)]
	steps: usize,
}

impl OriginConsumerState {
	/// Whether the consumer has read everything its sources announced before they
	/// synced. A torn-down origin has no sources left to wait on.
	fn synced(&self) -> bool {
		self.sources_synced() && self.owed == 0
	}

	/// Whether every source feeding the consumer has delivered its initial set to the
	/// table, read or not. A torn-down origin has no sources left to wait on.
	fn sources_synced(&self) -> bool {
		self.waiting.load(Ordering::Relaxed) == 0 || self.ended
	}

	/// Owe every pending update that changes which prefixes are announced: a start
	/// the consumer has not seen, or an end. A re-price or restart of a delivered
	/// route leaves the set as it is, and may be held, so it is not owed.
	fn owe(&mut self) {
		self.owed = 0;
		for (prefix, pending) in &mut self.pending {
			pending.owed = !self.delivered.contains_key(prefix)
				|| matches!(
					pending.update,
					Some(PendingUpdate::Unannounce(..) | PendingUpdate::UnannounceAnnounce { .. })
				);
			self.owed += usize::from(pending.owed);
		}
	}

	/// Queue `update` at `prefix`, or replace the one queued there in its place. A
	/// replaced entry is looked at again on the next poll.
	fn put(&mut self, prefix: Path, update: PendingUpdate) {
		let Some(pending) = self.pending.get_mut(&prefix) else {
			self.insert(prefix, update, false);
			return;
		};
		pending.update = Some(update);
		if let Some(wake) = pending.wake.take() {
			self.parked.remove(&(wake, pending.seq));
			self.due.insert(pending.seq, prefix);
		}
	}

	/// Queue `update` at `prefix`, which has nothing queued, last in delivery order.
	fn insert(&mut self, prefix: Path, update: PendingUpdate, owed: bool) {
		let seq = self.next_seq;
		self.next_seq += 1;
		self.due.insert(seq, prefix.clone());
		self.pending.insert(
			prefix,
			Pending {
				update: Some(update),
				owed,
				seq,
				wake: None,
				held: None,
				seen: None,
			},
		);
	}

	/// Unqueue the entry at `prefix`.
	fn remove(&mut self, prefix: &Path) -> Option<Pending> {
		let pending = self.pending.remove(prefix)?;
		match pending.wake {
			Some(wake) => self.parked.remove(&(wake, pending.seq)),
			None => self.due.remove(&pending.seq),
		};
		Some(pending)
	}

	/// The origin tore down: drain everything queued, holds and all, then end.
	fn end(&mut self) {
		self.ended = true;
		for ((_, seq), prefix) in std::mem::take(&mut self.parked) {
			self.pending.get_mut(&prefix).unwrap().wake = None;
			self.due.insert(seq, prefix);
		}
	}

	fn apply_announce(&mut self, prefix: Path, meta: RouteMeta) {
		let new = match self.pending.get_mut(&prefix).and_then(|pending| pending.update.take()) {
			// First announce, a stale announce being replaced, or a metadata update.
			None | Some(PendingUpdate::Announce(_)) => PendingUpdate::Announce(meta),
			// The consumer still owes the restart; this only moves its metadata.
			Some(PendingUpdate::Restart { old, lost, .. }) => PendingUpdate::Restart { old, lost, new: meta },
			// Consumer needs to observe the retraction before this announce.
			Some(PendingUpdate::Unannounce(old, gone) | PendingUpdate::UnannounceAnnounce { old, gone, .. }) => {
				PendingUpdate::UnannounceAnnounce { old, gone, new: meta }
			}
		};
		self.put(prefix, new);
	}

	/// The route of one identity at delivered `prefix` moved from `from` onto one that
	/// delivers `meta`, `served`, through entry `id`: a metadata update, unless the cursor
	/// moved back to what the consumer saw before an update it has yet to take, which
	/// then says nothing.
	fn apply_move(&mut self, prefix: Path, meta: RouteMeta, from: Seen, served: bool, id: u64) {
		match self.pending.get(&prefix) {
			None if self.delivered.contains_key(&prefix) => {
				self.insert(prefix.clone(), PendingUpdate::Announce(meta), false);
				self.pending.get_mut(&prefix).expect("just queued").seen = Some(from);
			}
			Some(Pending {
				update: Some(PendingUpdate::Announce(_)),
				seen: Some(seen),
				..
			}) if seen.shows(&meta, served, id) => {
				let pending = self.remove(&prefix).expect("queued");
				self.owed -= usize::from(pending.owed);
			}
			_ => self.apply_announce(prefix, meta),
		}
	}

	/// Another identity replaces the route at `prefix`, `old`, which was `lost` if it went
	/// offline, or announces it afresh when the consumer never saw the old one.
	fn apply_restart(&mut self, prefix: Path, old: RouteMeta, lost: bool, meta: RouteMeta) {
		let new = match self.pending.get_mut(&prefix).and_then(|pending| pending.update.take()) {
			Some(PendingUpdate::Unannounce(old, gone) | PendingUpdate::UnannounceAnnounce { old, gone, .. }) => {
				PendingUpdate::UnannounceAnnounce { old, gone, new: meta }
			}
			// Back to the identity the consumer holds, before it saw the restart away:
			// one continuous stream, so a metadata update.
			_ if self
				.delivered
				.get(&prefix)
				.is_some_and(|delivered| delivered.identity == meta.3) =>
			{
				PendingUpdate::Announce(meta)
			}
			// The consumer still holds the identity the first restart replaced.
			Some(PendingUpdate::Restart { old, lost, .. }) => PendingUpdate::Restart { old, lost, new: meta },
			_ if self.delivered.contains_key(&prefix) => PendingUpdate::Restart { old, lost, new: meta },
			// The consumer never saw the old identity, so this is its first announce.
			_ => PendingUpdate::Announce(meta),
		};
		self.put(prefix, new);
	}

	fn apply_unannounce(&mut self, prefix: Path, last: RouteMeta, gone: Gone) {
		match self.pending.get_mut(&prefix).and_then(|pending| pending.update.take()) {
			// The pending announce was never delivered and neither was any earlier
			// one, so the pair cancels entirely, and nothing is owed for it.
			Some(PendingUpdate::Announce(_)) if !self.delivered.contains_key(&prefix) => {
				let pending = self.remove(&prefix).unwrap();
				self.owed -= usize::from(pending.owed);
			}
			// Either nothing is pending or the pending announce was a metadata
			// update on a delivered route; the consumer still owes a retraction.
			None | Some(PendingUpdate::Announce(_) | PendingUpdate::Unannounce(..)) => {
				self.put(prefix, PendingUpdate::Unannounce(last, gone));
			}
			// The replacement was never delivered: retract the identity the consumer
			// holds, offline if it was lost, and otherwise for the last route's reason.
			Some(PendingUpdate::Restart { old, lost, .. }) => {
				let gone = if lost { Gone::Offline } else { gone };
				self.put(prefix, PendingUpdate::Unannounce(old, gone));
			}
			// The embedded announce cancels with this retraction; the consumer still
			// needs the leading one. Its reason is the later one only when both carry
			// one identity; otherwise the later reason is for a route never delivered.
			Some(PendingUpdate::UnannounceAnnounce { old, gone: prior, new }) => {
				let gone = if old.3 == new.3 { gone } else { prior };
				self.put(prefix, PendingUpdate::Unannounce(old, gone));
			}
		}
	}

	/// Whether a poll at `now` has an entry to look at: one queued, changed, or come
	/// due since the last, or the end of a torn-down origin.
	fn due(&self, now: Instant) -> bool {
		!self.due.is_empty()
			|| self.parked.first_key_value().is_some_and(|((wake, _), _)| *wake <= now)
			|| (self.ended && self.pending.is_empty())
	}

	/// When the next held entry is due, if any is held.
	fn wake(&self) -> Option<Instant> {
		self.parked.first_key_value().map(|((wake, _), _)| *wake)
	}

	/// The first pending prefix ready to deliver at `now`, or when the next held one
	/// is. Each entry looked at is either ready or parked until it could be.
	///
	/// A metadata change to a route the consumer holds waits out the update hold
	/// (see [`Config::update_hold`]), which starts the first time a poll sees it. A
	/// restart onto another identity goes at once. A stale path to a retracted
	/// publisher waits out its quarantine in `retracted`, settled against `now`.
	fn scan(
		&mut self,
		retracted: &HashMap<Path, Quarantine>,
		now: Instant,
		hold: Duration,
	) -> Result<Path, Option<Instant>> {
		while let Some(entry) = self.parked.first_entry()
			&& entry.key().0 <= now
		{
			let ((_, seq), prefix) = entry.remove_entry();
			self.pending.get_mut(&prefix).unwrap().wake = None;
			self.due.insert(seq, prefix);
		}
		while let Some(entry) = self.due.first_entry() {
			#[cfg(test)]
			{
				self.steps += 1;
			}
			let prefix = entry.get();
			if hold.is_zero() || self.ended {
				return Ok(prefix.clone());
			}
			let pending = self.pending.get_mut(prefix).unwrap();
			let wake = match pending.update.as_ref().unwrap() {
				PendingUpdate::Announce(meta)
					if self
						.delivered
						.get(prefix)
						.is_some_and(|delivered| !delivered.drains(meta))
						&& lite06_churn::hunts(&meta.0, meta.6) =>
				{
					pending.hold(now, hold)
				}
				PendingUpdate::Restart { new: meta, .. }
					if self
						.delivered
						.get(prefix)
						.is_some_and(|delivered| lite06_churn::falls_back(delivered, meta)) =>
				{
					pending.hold(now, hold)
				}
				PendingUpdate::Announce(meta) => match retracted.get(prefix).filter(|q| q.holds(meta)) {
					Some(Quarantine {
						held: Held::Anchoring(seen),
						..
					}) => Some(seen.saturating_add(Duration::from_nanos(1))),
					Some(Quarantine {
						held: Held::Until(until),
						..
					}) => Some(*until).filter(|until| *until > now),
					None => None,
				},
				_ => None,
			};
			let Some(wake) = wake else {
				return Ok(prefix.clone());
			};
			pending.wake = Some(wake);
			let (seq, prefix) = entry.remove_entry();
			self.parked.insert((wake, seq), prefix);
		}
		Err(self.wake())
	}

	/// Take the pending update at `prefix` for delivery, along with whether a `Restart`
	/// replaced an identity that went offline (as opposed to ending explicitly).
	fn take_prefix(&mut self, prefix: Path) -> (RouteEvent, bool) {
		let (event, owed, lost) = self.take_update(prefix);
		// A trailing announce left pending is still owed.
		if owed && !self.pending.contains_key(&event.announce.prefix) {
			self.owed -= 1;
		}
		(event, lost)
	}

	fn take_update(&mut self, prefix: Path) -> (RouteEvent, bool, bool) {
		let pending = self.remove(&prefix).unwrap();
		let owed = pending.owed;
		let (meta, kind, lost) = match pending.update.unwrap() {
			PendingUpdate::Announce(meta) => {
				// The consumer has seen this prefix before, so it is a metadata update.
				let kind = match self.delivered.insert(prefix.clone(), Delivered::new(&meta)) {
					None => RouteKind::Start,
					Some(_) => RouteKind::Update,
				};
				(meta, kind, false)
			}
			PendingUpdate::Restart { lost, new: meta, .. } => {
				self.delivered.insert(prefix.clone(), Delivered::new(&meta));
				(meta, RouteKind::Restart, lost)
			}
			PendingUpdate::Unannounce(meta, gone) => {
				self.delivered.remove(&prefix);
				(meta, gone.kind(), false)
			}
			PendingUpdate::UnannounceAnnounce { old, gone, new } => {
				// Deliver the retraction now; leave the trailing announce pending so
				// the next take returns it for the same prefix.
				self.delivered.remove(&prefix);
				self.insert(prefix.clone(), PendingUpdate::Announce(new), owed);
				(old, gone.kind(), false)
			}
		};
		let announce = Announce {
			prefix,
			route: RouteInfo {
				hops: meta.0,
				cost: meta.1,
				via: Hop::UNKNOWN,
				peer_node: meta.2,
				identity: Some(meta.3),
				epoch: meta.4,
				auth: meta.5,
				node: meta.6,
				draining: meta.9.0,
				available: meta.7,
				// A ranked cursor's link priority rides the lane's, which
				// [`OwnClaims::apply`] reads: it ranks the route where the route layer's would.
				lane: Lane {
					above: meta.8,
					priority: meta.9.1.map(|priority| priority.value()),
					..Lane::default()
				},
				marked: false,
			},
		};
		(RouteEvent { kind, announce }, owed, lost)
	}
}

/// One announced route in the origin's table, absolute prefix.
struct RouteEntry {
	id: u64,
	/// When the entry last became [live](Self::live), changed its [`route_rank`], or moved to
	/// another identity or epoch, from the counter [`Self::id`] comes from: of equally ranked
	/// routes, the one held longest keeps winning (see [`route_order`]).
	since: u64,
	/// The stream this route serves; see [`RouteInfo::identity`].
	identity: Identity,
	/// Which incarnation of the identity; see [`RouteInfo::epoch`].
	epoch: u64,
	/// Where the entry is filed: the prefix it was announced at, or one of its producer's
	/// grant prefixes beneath it, so the entry may serve its whole subtree.
	prefix: Path,
	/// How many segments [`Self::prefix`] lies beneath the prefix it was announced at,
	/// which [`Lane::above`] already counts: what an update adds to the route it is given.
	below: u8,
	/// The absolute subtrees the announcing producer may not serve, even beneath
	/// a covering prefix; see [`OriginScope::unserved`].
	unserved: Arc<[Path]>,
	/// The absolute prefixes beneath which the announcing producer serves no hidden path.
	hidden: Arc<[Path]>,
	/// The exact paths the announcing producer is limited to; see [`Producer::scope_exact`].
	exact: Exact,
	/// Whether, with exact paths, the claim is spread over every one it covers, as one made here
	/// is, so each filing serves only its own path. Fixed when filed; a filing shown beneath its
	/// claim's prefix serves only its own path too, by its current [`Lane::above`] (see
	/// [`Self::serves_only_its_prefix`]).
	alone: bool,
	hops: Hops,
	cost: Cost,
	/// The auth the request advertising the route carries; see [`RouteInfo::auth`].
	auth: Option<crate::auth::Credential>,
	/// The rank of the link the entry arrived on; see [`Producer::with_priority`].
	priority: Priority,
	/// The announcing session's declared or assigned identity. Split-horizon
	/// matches this as well as [`Self::hops`], so an anonymous hop 0 still
	/// cannot echo back to the session it came from.
	via: Hop,
	/// The id this end assigned the announcing session; see [`RouteInfo::peer_node`].
	peer_node: Option<crate::NodeId>,
	/// Unique per inbound connection, even when several links share a pinned peer node.
	#[cfg(feature = "_relay")]
	registration: Option<Arc<stats::Observation>>,
	/// Whether this is a broadcast published on this origin, which wins a cost tie and
	/// keeps its own cache.
	local: bool,
	/// The link the entry arrived on, from the handle that inserted it.
	link: Link,
	/// The route crossed a marked link before it; see [`RouteInfo::marked`].
	marked: bool,
	/// The forwarding node whose claim the route follows; see [`RouteInfo::node`].
	node: Option<crate::route::NodeName>,
	/// The route layer's route it follows; see [`RouteInfo::lane`].
	lane: Lane,
	/// Whether the route ranks below every other available one; see [`RouteInfo::draining`].
	draining: bool,
	/// Whether a usable path reaches the route's origin; see [`RouteInfo::available`].
	available: bool,
	/// The queue requests under this route are served from, when the announcer
	/// serves content on demand (a [`Claim`]). `None` for an advertise-only
	/// announcement ([`Producer::announce`]) and for a local broadcast.
	server: Option<kio::Shared<ServeState>>,
	/// The queue of the claim whose request this exact route answers, when it is a job's
	/// ([`Request::route`]). See [`AnnounceProducer::inverts`].
	job: Option<kio::Shared<ServeState>>,
	/// The broadcast published on this origin at exactly `prefix`, when the
	/// entry is one: requests resolve to it directly, and the newest one at a
	/// path wins through [`route_order`].
	source: Option<broadcast::Consumer>,
	/// Whether the entry exists for anyone: cursors see it and requests resolve
	/// through it. A broadcast is in the table from creation but serves nobody,
	/// locally or remotely, until it announces.
	advertised: bool,
	/// Whether a peer the chain passes through has since withdrawn this prefix.
	/// The route was derived from that peer's advertisement, so it serves nobody
	/// until the peer announces again. See [`Claim::withdrawn`].
	stale: bool,
	/// The route layer let go of the claim this entry follows through another of its
	/// copies, whose own retraction is on its way. See [`Claim::retire`].
	retired: bool,
}

impl RouteEntry {
	/// How many segments the claim's own prefix has: the entry's, less how far above it the
	/// claim was shown. The most specific claim covering a path wins, however deep the entry
	/// that shows it is filed.
	fn specificity(&self) -> usize {
		(self.prefix.parts().count()).saturating_sub(usize::from(self.lane.above))
	}

	/// The lowest priority of a link on the way to the publisher: the link the entry arrived
	/// on, and for a lite-07 route, every link the route layer counted before it.
	fn link_priority(&self) -> Priority {
		match self.lane.priority {
			Some(priority) => self.priority.min(Priority::new(priority)),
			None => self.priority,
		}
	}

	/// The claim's own prefix: the entry's, less how far above it the claim was shown. Claims
	/// of one prefix form one tier, whichever prefix each is filed at.
	fn claimed(&self) -> &str {
		let mut parts = self.prefix.parts();
		let mut len = 0;
		for i in 0..self.specificity() {
			len += parts.next().expect("a claim is no deeper than its entry").len() + usize::from(i > 0);
		}
		&self.prefix.as_str()[..len]
	}

	/// Whether the announcing producer may serve the absolute `path` beneath the entry: its
	/// grant covers the entry's whole subtree, less what it withholds and what lies beneath its
	/// exact paths. A claim filed at each exact path it covers serves only its own path at each
	/// filing (see [`Self::alone`]), so a request resolves through the deepest one, once.
	fn authorizes(&self, path: &Path) -> bool {
		self.permits(path) && self.exact.admits(path) && (!self.serves_only_its_prefix() || *path == self.prefix)
	}

	/// Whether this filing serves its own path alone (see [`Self::authorizes`]): with exact paths,
	/// a claim spread over them, or one shown beneath the prefix it was made at, which is filed at
	/// every exact path it covers. Read from the current [`Lane::above`], which an update of a
	/// peer's claim may move across zero.
	fn serves_only_its_prefix(&self) -> bool {
		self.alone || (!self.exact.is_whole() && self.lane.above > 0)
	}

	/// Whether the absolute `path` is outside what the announcing producer withholds and hides.
	fn permits(&self, path: &Path) -> bool {
		!self.unserved.iter().any(|unserved| path.has_prefix(unserved)) && !hides(&self.hidden, path)
	}

	/// Whether this entry authorizes both its own prefix and every descendant beneath it:
	/// neither `unserved` nor `hidden` overlaps `self.prefix`, and no exact path limits it.
	fn authorizes_subtree(&self) -> bool {
		self.exact.is_whole()
			&& !self
				.unserved
				.iter()
				.any(|unserved| self.prefix.has_prefix(unserved) || unserved.has_prefix(&self.prefix))
			&& !self
				.hidden
				.iter()
				.any(|head| self.prefix.has_prefix(head) || head.has_prefix(&self.prefix))
	}

	/// Whether cursors see the entry and requests resolve through it.
	fn live(&self) -> bool {
		self.advertised && !self.stale && !self.retired
	}

	/// Whether a metadata probe through the route costs no payload, so a front may watch it as
	/// a rival or serve it while watching one: a broadcast published here, or a route that
	/// carries the identity its publisher named (moq-lite-07). An identity a session minted came
	/// over an older hop, even when a moq-lite-07 relay forwards it since, and that hop would
	/// fetch the payload a probe asks only the headers of.
	fn probeable(&self) -> bool {
		self.local || !self.identity.is_minted()
	}

	/// Whether the route is an application's claim ([`Producer::claim`]), whose handler answers a
	/// request by starting a job: a judge never watches one as its rival, since asking it would
	/// start that job while the path's winner may be healthy. The job's own exact route is watched
	/// once it announces.
	fn answers_on_demand(&self) -> bool {
		self.server.as_ref().is_some_and(|server| server.lock().publishing)
	}

	fn is_anonymous(&self) -> bool {
		self.hops.iter().any(|hop| *hop == Hop::UNKNOWN)
	}

	/// The session the entry entered this origin through: the one that landed it on a peer
	/// or upstream handle, or `None` for one that entered here or that no session landed.
	///
	/// Origin bookkeeping, not a chain fact: the hop chain cannot say it, since a client
	/// and a peer relay each append one hop. The origin reads it from the handle that
	/// announced the route; see [`Producer::with_link`].
	fn entered(&self) -> Option<crate::NodeId> {
		match self.link {
			Link::Local => None,
			Link::Peer | Link::Upstream => self.peer_node,
		}
	}

	/// The metadata an announce cursor delivers for this entry, its link priority too when the
	/// cursor is `ranked`.
	fn meta(&self, ranked: bool) -> RouteMeta {
		(
			self.hops.clone(),
			self.cost,
			self.entered(),
			self.identity.clone(),
			self.epoch,
			self.auth.clone(),
			self.node,
			self.available,
			self.lane.above,
			self.standing(ranked),
		)
	}

	/// What a cursor delivers of the entry's drain, and of its link priority when `ranked`.
	fn standing(&self, ranked: bool) -> Standing {
		(self.draining, ranked.then(|| self.link_priority()))
	}

	/// Whether [`Self::meta`] would equal `meta`, without building it.
	fn delivers(&self, meta: &RouteMeta, ranked: bool) -> bool {
		let (hops, cost, peer_node, identity, epoch, auth, node, available, above, standing) = meta;
		*hops == self.hops
			&& *cost == self.cost
			&& *peer_node == self.entered()
			&& *identity == self.identity
			&& *epoch == self.epoch
			&& *auth == self.auth
			&& *node == self.node
			&& *available == self.available
			&& *above == self.lane.above
			&& *standing == self.standing(ranked)
	}

	/// Whether a request for `path` can be served through this entry. A served
	/// route covers everything beneath its prefix; a broadcast published here
	/// is only itself, so it serves its exact path and shadows what is beneath.
	fn serves(&self, path: &Path) -> bool {
		self.server.is_some() || (self.source.is_some() && self.prefix == *path)
	}

	/// Whether this entry may be observed or served to a requester excluding `peer`.
	///
	/// A non-zero peer is hidden when it is the announcing session (`via`) or
	/// appears in the chain. Hop 0 identifies nobody, so it is never excluded.
	fn visible_to(&self, exclude: Option<Hop>) -> bool {
		match exclude {
			Some(peer) if peer != Hop::UNKNOWN => self.via != peer && !self.hops.contains(&peer),
			_ => true,
		}
	}
}

// Published names are literal coordinates. Navigation belongs to Relative,
// resolved before publication, so a name remains stable when carried by a URL. A control
// character would let a name forge lines in logs and listings. Decoding still accepts both,
// so a peer sending one loses that broadcast and not its session. A decoded root and suffix
// each fit the wire's depth limit where their join might not, so it is checked here too: it
// bounds the table's depth, and what the origin holds can always be encoded again.
fn publish_path(path: &Path) -> Result<(), Error> {
	nameable(path)?;
	if crate::path::wire_depth(path) > Path::MAX_PARTS {
		return Err(BoundsExceeded.into());
	}
	if path.as_str().chars().any(char::is_control) {
		return Err(Error::Path(path::Error::ControlChar));
	}
	if path.parts().any(|segment| matches!(segment, "." | "..")) {
		return Err(Error::Path(path::Error::Navigation));
	}
	Ok(())
}

/// Validate a broadcast path requested directly on a session without an origin table.
#[cfg_attr(not(feature = "async"), expect(dead_code, reason = "async-only"))]
pub(crate) fn validate_direct_path(path: &Path) -> Result<(), Error> {
	publish_path(path)
}

/// Cache, budget, and stats parameters cloned from an origin for direct single-session
/// broadcast consumption without pinning the origin's driver.
#[cfg_attr(not(feature = "async"), expect(dead_code, reason = "async-only"))]
#[derive(Clone)]
pub(crate) struct DirectParams {
	pub pool: cache::Pool,
	pub cache_duration: Option<Duration>,
	pub frames: super::frame::Budget,
	pub edges: super::cache::Edges,
	pub stats: stats::Session,
}

#[cfg_attr(not(feature = "async"), expect(dead_code, reason = "async-only"))]
impl DirectParams {
	/// Create a standalone source broadcast with this session's cache, budget, and stats.
	#[expect(deprecated, reason = "Preserve the legacy cache duration ceiling until removal")]
	pub(crate) fn create_source(&self, path: &Path) -> broadcast::Producer {
		let ingress = self.stats.ingress(path);
		broadcast::Info {
			pool: self.pool.clone(),
			cache_duration: self.cache_duration,
			path: path.clone(),
			identity: None,
			frames: self.frames.clone(),
			edges: self.edges.clone(),
		}
		.produce()
		.with_stats(ingress)
	}
}

// A `*` stays out of every path while a prefix refuses one (so a pattern written where a
// prefix belongs fails loudly): a broadcast no listing can root at, and that pre-0.22
// subscribers read as a wildcard, is refused before it is published or watched.
fn nameable(path: &Path) -> Result<(), Error> {
	if path.as_str().contains('*') {
		return Err(Error::Path(path::Error::Wildcard));
	}
	Ok(())
}

/// Where a claim at the absolute `requested` prefix is filed under `scope`, so each place
/// serves its whole subtree: the prefix itself when the scope covers it, and otherwise each
/// of the scope's prefixes beneath it that `publishes` admits, with how many segments
/// beneath the requested prefix it lies. Empty when the scope reaches nothing beneath it.
pub(crate) fn filed(scope: &Prefixes, requested: &Path, publishes: impl Fn(&Path) -> bool) -> Vec<(Path, u8)> {
	if scope.matches(requested.as_str()) {
		return vec![(requested.clone(), 0)];
	}
	// Count segments, not every `/` as the wire limit does: an escaped `/` must not push the
	// claim's own prefix (`RouteEntry::claimed`) above the requested one.
	let segments = requested.parts().count();
	// The members beneath the requested path sort right after it, so the rest are never read.
	let beneath = |member: &crate::Prefix| {
		let mut parts = kixel_net::path::parts(member.as_str());
		requested.parts().all(|part| parts.next() == Some(part))
	};
	let members = scope.iter().as_slice();
	let at = members.partition_point(|member| kixel_net::path::parts(member.as_str()).lt(requested.parts()));
	(members[at..].iter().take_while(|member| beneath(member)))
		// A prefix too long for a path holds nothing a request could name.
		.filter_map(|prefix| Path::new(prefix.as_str()).ok())
		.filter(|prefix| {
			prefix.has_prefix(requested) && crate::path::wire_depth(prefix) <= Path::MAX_PARTS && publishes(prefix)
		})
		.map(|prefix| {
			let below = u8::try_from(prefix.parts().count() - segments).expect("a path has at most 32 segments");
			(prefix, below)
		})
		.collect()
}

/// A served route's request queue: what materializes a requested path on demand.
///
/// Shared by every requester resolving through the owning route and the
/// [`Claim`] draining it, so both sides work under one lock.
#[derive(Default)]
pub(super) struct ServeState {
	// Result channels for pending requests, keyed by absolute path so concurrent
	// `request` calls for the same path coalesce onto one channel.
	requests: RequestQueue<Path, kio::Producer<PendingBroadcast>>,

	// Broadcasts the handler has already served, kept weakly so a repeat request for the
	// same path resolves to a shared clone instead of re-invoking the handler (which would
	// open a duplicate upstream subscription). Weak so a served broadcast still closes once
	// its real consumers drop. The cache reclaims closed entries incrementally on insert, so a
	// long-lived origin serving many distinct one-shot paths stays bounded by the live count.
	served: WeakCache<Path, broadcast::WeakConsumer>,

	// How many times the route changed identity: a front compares it to the count when
	// it asked to tell a released request from an answered one without taking this lock.
	renewals: Arc<AtomicU64>,

	// Set when the announcement is retracted or the origin tears down: new requests
	// fail immediately and the handler observes the end instead of parking forever.
	closed: bool,

	// Whether an application handles the requests, which may answer one with a broadcast
	// published on this origin under that broadcast's own identity: such a claim never asks
	// its handler while one of those wins the path. See [`Claim::poll_requested`].
	publishing: bool,
}

/// Whether `entry`, filed at or above the absolute `from`, serves a path at or beneath `from` that
/// a reader of `allowed`, limited to `exact` and outside its `holes`, may ask for: always, unless
/// its producer is limited to exact paths. A filing that serves only its own path
/// ([`RouteEntry::authorizes`]) counts only that one.
///
/// Both lists are sorted, so this looks up the shorter run of paths in the longer one, or for a
/// reader without exact paths, the run beneath each of its prefixes: it never walks the claim's
/// paths past the first one the reader may ask for and the producer serves.
fn serves_from(entry: &RouteEntry, from: &Path, allowed: &Prefixes, exact: &Exact, holes: &[Path]) -> bool {
	let Some(only) = entry.exact.paths() else {
		return true;
	};
	let from = from.as_str();
	// A path the claim serves and the reader may ask for: in its scope, outside its holes.
	let serves = |path: &Path| {
		allowed.matches(path.as_str()) && !holes.iter().any(|hole| path.has_prefix(hole)) && entry.authorizes(path)
	};
	// A filing that serves only its own path needs only that one looked up.
	if entry.serves_only_its_prefix() {
		return entry.prefix.as_str() == from
			&& Exact::holds(only, from)
			&& exact.paths().is_none_or(|mine| Exact::holds(mine, from))
			&& serves(&entry.prefix);
	}
	let Some(mine) = exact.paths() else {
		// The claim's paths at or beneath both a prefix of the scope and `from`: each of the
		// claim's paths looked up in the scope, or each prefix of the scope's run of the
		// claim's paths, whichever is fewer.
		let run = || Exact::within(only, from);
		if run().take(allowed.len() + 1).count() <= allowed.len() {
			return run().any(serves);
		}
		return allowed.iter().any(|member| {
			let at = match (member.matches(from), Exact::under(member.as_str(), from)) {
				(true, _) => from,
				(false, true) => member.as_str(),
				(false, false) => return false,
			};
			Exact::within(only, at).any(serves)
		});
	};
	if let Ok(index) = only.binary_search_by(|path| path.as_str().cmp(from))
		&& Exact::holds(mine, from)
		&& serves(&only[index])
	{
		return true;
	}
	let (theirs, ours) = (Exact::run(only, from), Exact::run(mine, from));
	let (walk, look) = match theirs.len() <= ours.len() {
		true => (theirs, ours),
		false => (ours, theirs),
	};
	walk.iter()
		.any(|path| Exact::holds(look, path.as_str()) && serves(path))
}

/// Key of a remotely-served front: the absolute path and the requester's
/// [`Horizon::effective`] horizon. Requesters excluding a peer some covering
/// route passes through get a front of their own, so its failover never adopts
/// a route flowing back through one of its readers, nor a local view a peer's
/// route. A cluster peer or upstream always gets one of its own, whatever its routes
/// pass through yet. Every other requester shares the plain front, so fronts scale
/// with relays rather than with viewer sessions. A request naming an identity other
/// than the path's winner, such as a relay forwarding toward the pool member its own
/// route names, follows that identity's routes on a front of its own.
type FrontKey = (Path, Horizon, Option<Identity>);

/// Which routes a reader sees: the split-horizon exclusion and the local-only view.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash)]
struct Horizon {
	ingress: Option<crate::NodeId>,
	pin: Option<crate::route::NodeName>,
	/// Routes whose hop chain or announcing session (`via`) is this peer are
	/// hidden. `Some(UNKNOWN)` marks an anonymous peer: no hop is excluded, but
	/// local-only broadcasts are not advertised. `None` is a local reader.
	exclude: Option<Hop>,
	/// Hide the routes that entered from a cluster peer ([`Consumer::local`]).
	local: bool,
	/// Hide the routes learned on an upstream link, because this reader is one
	/// ([`Link::Upstream`]): a relay never transits between two upstreams.
	upstream: bool,
	/// Hide the routes with no room for our hop under this cap, because this reader
	/// forwards them ([`Consumer::forwardable`]). Selection then falls back to a
	/// shorter route instead of withdrawing a prefix an in-cap path still reaches.
	max_hops: Option<NonZeroUsize>,
	/// Which origin nodes' routes this reader sees ([`Consumer::with_node`]).
	node: NodeFilter,
}

/// Which origin nodes' routes a reader sees: a request naming a node resolves only
/// through that node's routes.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash)]
pub(crate) enum NodeFilter {
	/// Every route. Of the route layer's, the most specific claim ranks first and then each
	/// broadcast's closest way (see [`Lane`]).
	#[default]
	Any,
	/// Only the routes this node serves itself, which the route layer is fed as this node's
	/// own claims: a cursor delivers each one's link priority too, since the claim carries it.
	Own,
	/// Only the route layer's route following the forwarding node `node`'s claim.
	#[cfg_attr(
		not(any(feature = "async", test)),
		expect(dead_code, reason = "only the async session names a node")
	)]
	Route { node: crate::route::NodeName },
}

impl NodeFilter {
	fn admits(self, node: Option<crate::route::NodeName>) -> bool {
		match self {
			Self::Any => true,
			Self::Own => node.is_none(),
			Self::Route { node: id } => node == Some(id),
		}
	}
}

impl Horizon {
	/// Whether `entry` may be observed or served through this horizon.
	fn admits(&self, entry: &RouteEntry) -> bool {
		self.admits_link(entry.link)
			&& !(self.upstream && entry.marked)
			&& entry.visible_to(self.exclude)
			&& self.max_hops.is_none_or(|max| entry.hops.len() < max.get())
			&& self.node.admits(entry.node)
	}

	/// Whether routes arriving on `link` may be observed through this horizon.
	fn admits_link(&self, link: Link) -> bool {
		!(self.local && link != Link::Local) && !(self.upstream && link == Link::Upstream)
	}

	/// This horizon as it applies to the routes covering `path`: an excluded peer
	/// that none of them passes through hides nothing, so it excludes nothing. Every
	/// session carries a hop of its own, and a viewer's never shows up in a chain, so
	/// this is what lets viewers share a front.
	///
	/// Only for [`Link::Local`] requesters: one whose hop joins a chain later gets the
	/// filtered front on its next request, while what it already reads stays on the plain
	/// front. A relay's request keeps its exclusion instead, since its plain front could
	/// fail over onto that relay's own route and the two would then feed each other.
	///
	/// The hop cap bounds what is advertised, not what serves a request, so it never
	/// applies here.
	fn effective(self, routes: &RouteTable, path: &Path) -> Self {
		let horizon = Self { max_hops: None, ..self };
		// Looked up per node covering the path, so a peer stacking claims there costs nothing.
		let hides = |peer: Hop| peer != Hop::UNKNOWN && routes.nodes(path).any(|entries| entries.hides_from(&peer));
		match horizon.exclude {
			Some(peer) if hides(peer) => horizon,
			_ => Self {
				exclude: None,
				..horizon
			},
		}
	}
}

/// The link a handle's routes arrive on; see [`Producer::with_link`].
///
/// The hop chain cannot say it, since a client and a peer relay each append one hop.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash)]
pub enum Link {
	/// Here: an in-process producer or a client session.
	#[default]
	Local,
	/// A cluster peer: the routes it announces entered from a peer, not here.
	Peer,
	/// An upstream peer: a [`Self::Peer`] whose routes are never offered to another
	/// upstream, so this origin never carries traffic between two upstreams.
	Upstream,
}

/// One remotely-served front in [`OriginState::fronts`]: the shared broadcast at a
/// path plus the channel requesters resolve through.
#[derive(Clone)]
struct RemoteFront {
	/// Resolves requesters with the front's verdict. The producer lives here so the
	/// teardown can reject requesters still parked on a front whose watcher was
	/// cancelled.
	request: kio::Producer<PendingFront>,
	/// The front's broadcast, weak: dead once the front ends, so a
	/// later request re-creates the front instead of joining a corpse.
	broadcast: broadcast::WeakConsumer,
}

/// The last route a cursor observed at a presented prefix.
struct CursorRoute {
	/// The stream it serves.
	identity: Identity,
	/// What the cursor delivered with it.
	meta: RouteMeta,
	/// Whether it serves requests: part of the dedupe key, but never delivered.
	served: bool,
	/// The absolute prefix it was announced at.
	prefix: Path,
	/// The route entry that won, which a lookup reports a change of.
	id: u64,
}

impl WeakEntry for RemoteFront {
	fn is_closed(&self) -> bool {
		self.broadcast.is_closed()
	}

	fn same_channel(&self, other: &Self) -> bool {
		self.broadcast.same_channel(&other.broadcast)
	}
}

/// How many route entries a cursor keeps [`TableCursor::shares`] for before it starts over.
const SHARES_KEPT: usize = 4096;

/// One registered announce cursor: which prefixes it may see, how prefixes are
/// re-rooted, and the per-cursor delivery buffer.
struct TableCursor {
	/// The prefix stripped from every delivered path.
	root: Path,
	/// The absolute prefixes this cursor is scoped to (its token / scope).
	allowed: Prefixes,
	/// Where the cursor hangs in the [`RouteTable`]: the members of `allowed`, or for a
	/// lookup its root. A route the cursor can see sits at or under one of them, or on
	/// the walk down to one.
	heads: Vec<Path>,
	/// The routes this cursor may see (control-plane split horizon).
	horizon: Horizon,
	/// Which routes beneath a hidden segment are reported.
	hidden: Hidden,
	/// Whether a route whose subtree only overlaps the scope is reported too, not just
	/// one whose literal name matches it.
	covering: bool,
	/// The delivery buffer, drained by the cursor's `poll_next`. A mounted
	/// consumer's cursors share one.
	state: kio::Producer<OriginConsumerState>,
	/// Where this cursor's presented prefixes land in the delivery buffer: empty,
	/// or the mount the cursor reads for, relative to the consumer's root.
	under: Path,
	/// The absolute prefixes a mount shadows: routes at or beneath them are not
	/// this cursor's to present.
	holes: Vec<Path>,
	/// The exact paths the cursor is limited to, in the space it reads: a route beneath them
	/// is not this cursor's to present unless it is one of them.
	exact: Exact,
	/// What [`Self::shares`] found for each route entry with exact paths, by entry id and
	/// whether it serves only its own path: neither the cursor's scope nor an entry's paths,
	/// prefix or exclusions change once made, and an update moving a peer's Above across zero
	/// asks again under the other key, so a route change asks each entry once, however long both
	/// lists are. An entry that leaves is dropped from it; one that leaves unnamed stays until the
	/// map holds [`SHARES_KEPT`] ids, when it is replaced by an empty one. Only reached under the
	/// origin's lock, so its own lock is never contended; it lets [`Self::visible`] stay `&self`
	/// inside ranking closures.
	shared: std::sync::Mutex<HashMap<(u64, bool), bool>>,
	/// For a cursor reading through a mount: the mount, which must be able to name what
	/// it presents.
	mount: Option<Mount>,
	/// Whether the cursor counts an [`Interest`] at each of its heads.
	interested: bool,
	/// The last delivered best route per presented (relative) prefix, for change
	/// detection. Servability is part of the dedupe key but never leaves the model.
	current: HashMap<Path, CursorRoute>,
	/// Whether the cursor delivers each route's link priority, and a change to it.
	ranked: bool,
	/// Whether the cursor serves a path lookup ([`Consumer::path_routes`]), which reads only
	/// what serves its root: the entry [`RouteTable::best_route`] picks for it, as a request
	/// does. It sees only the routes covering its root, so one claiming only paths beneath it
	/// never masks the one that serves it, and it reports any change of the entry serving the
	/// root, which a refused request asks again.
	lookup: bool,
}

impl TableCursor {
	/// A listing's allowed prefixes are rooted at or below its root. Only covering
	/// cursors (including path lookups) can present a strict ancestor there.
	fn ranks_above(&self) -> bool {
		self.covering && !self.root.is_empty()
	}

	/// Whether a route at the absolute `prefix` could serve something this cursor lists: its
	/// subtree overlaps the scope and holds one of its exact paths, or for a lookup, covers the
	/// root.
	fn reaches(&self, prefix: &Path) -> bool {
		match self.lookup {
			true => self.root.has_prefix(prefix),
			false => self.allowed.overlaps(prefix.as_str()) && self.exact.reaches(prefix),
		}
	}

	/// Where `prefix` presents on this cursor, named relative to the cursor root.
	/// The prefix stays a prefix; the scope only decides visibility.
	fn presented(&self, prefix: &Path) -> Option<Path> {
		if !self.reaches(prefix) {
			return None;
		}

		if let Some(relative) = prefix.strip_prefix(&self.root) {
			return Some(relative);
		}
		self.root.has_prefix(prefix).then(Path::default)
	}

	/// Whether this cursor waits on `snapshot`: what it delivers could present here,
	/// as [`Self::visible`] judges a route at or beneath its prefix.
	fn awaits(&self, snapshot: &SnapshotEntry) -> bool {
		self.horizon.admits_link(snapshot.link)
			&& self.reaches(&snapshot.prefix)
			&& self.hidden.reaches(&self.heads, &snapshot.prefix)
			&& !self.holes.iter().any(|hole| snapshot.prefix.has_prefix(hole))
			// Too deep for the mount to name means everything beneath is too.
			&& self.mount.as_ref().is_none_or(|mount| mount.names(&snapshot.prefix))
	}

	/// Whether this cursor may observe `entry` at all: advertised, not behind
	/// the excluded peer (split horizon), within the cursor's prefixes, and
	/// nameable through its mount.
	fn visible(&self, entry: &RouteEntry) -> bool {
		entry.live()
			&& self.horizon.admits(entry)
			&& self.reaches(&entry.prefix)
			&& (self.covering || (self.allowed.matches(entry.prefix.as_str()) && self.exact.admits(&entry.prefix)))
			&& self.shares(entry)
			&& self.discovers(&entry.prefix)
			&& !self.holes.iter().any(|hole| entry.prefix.has_prefix(hole))
			&& self.mount.as_ref().is_none_or(|mount| mount.names(&entry.prefix))
	}

	/// Whether `entry`, when its producer is limited to exact paths, serves one this cursor may
	/// ask for: at or beneath the root for an entry above it, else at or beneath the entry.
	/// A claim whose exact paths all lie outside the scope or in its holes serves nothing a
	/// request here reaches, and a filing that serves only its own path
	/// ([`RouteEntry::authorizes`]) counts only that one (see [`serves_from`]).
	fn shares(&self, entry: &RouteEntry) -> bool {
		if entry.exact.is_whole() {
			return true;
		}
		let key = (entry.id, entry.serves_only_its_prefix());
		let mut shared = self.shared.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
		if let Some(&shares) = shared.get(&key) {
			return shares;
		}
		let shares = self.serves_any(entry);
		if shared.len() >= SHARES_KEPT {
			*shared = HashMap::new();
		}
		shared.insert(key, shares);
		shares
	}

	/// [`Self::shares`], worked out.
	fn serves_any(&self, entry: &RouteEntry) -> bool {
		let from = match self.root.has_prefix(&entry.prefix) {
			true => &self.root,
			false => &entry.prefix,
		};
		serves_from(entry, from, &self.allowed, &self.exact, &self.holes)
	}

	/// Deliver a changed winner at this presented prefix, reporting a route left with
	/// none as `gone`.
	fn update(&mut self, presented: &Path, best: Option<&RouteEntry>, gone: Gone) {
		let Some(entry) = best else {
			if let Some(last) = self.current.remove(presented)
				&& let Ok(mut state) = self.state.write()
			{
				state.apply_unannounce(self.under.rejoin(presented), last.meta, gone);
			}
			return;
		};
		let served = entry.server.is_some();
		let previous = self.current.get(presented);
		// Compared in place first: most visits find the winner unchanged, and building
		// what it delivers allocates.
		if previous.is_some_and(|previous| {
			previous.identity == entry.identity
				&& previous.prefix == entry.prefix
				&& (!self.lookup || previous.id == entry.id)
				&& previous.served == served
				&& entry.delivers(&previous.meta, self.ranked)
		}) {
			return;
		}

		let meta = entry.meta(self.ranked);
		let previous = self.current.insert(
			presented.clone(),
			CursorRoute {
				identity: entry.identity.clone(),
				meta: meta.clone(),
				served,
				prefix: entry.prefix.clone(),
				id: entry.id,
			},
		);
		match previous {
			// Another identity: whatever was resolved under the prefix is another stream.
			Some(previous) if previous.identity != entry.identity => {
				if let Ok(mut state) = self.state.write() {
					state.apply_restart(self.under.rejoin(presented), previous.meta, gone == Gone::Offline, meta);
				}
			}
			// Unchanged metadata and servability: nothing the consumer could
			// act on, even if the winning entry itself changed (a failover
			// between routes of one identity and epoch is invisible, which is the point).
			// A servability flip is delivered: a request that failed Unroutable
			// under an advertise-only route retries on the update, and hiding
			// it would park that waiter forever. So is another entry serving a
			// lookup, which a refusal by the one before asks again.
			Some(previous)
				if previous.meta == meta && previous.served == served && !(self.lookup && previous.id != entry.id) => {}
			Some(previous) => {
				if let Ok(mut state) = self.state.write() {
					let from = Seen::new(previous, self.lookup);
					state.apply_move(self.under.rejoin(presented), meta, from, served, entry.id);
				}
			}
			None => {
				if let Ok(mut state) = self.state.write() {
					state.apply_announce(self.under.rejoin(presented), meta);
				}
			}
		}
	}

	/// Whether the hidden rule lets this cursor discover a route at `prefix`.
	fn discovers(&self, prefix: &Path) -> bool {
		self.hidden.reaches(&self.heads, prefix)
	}
}

/// A handle's view of an origin: the absolute prefixes it may reach, and the
/// subtrees it reads from elsewhere on the origin.
#[derive(Clone)]
struct OriginScope {
	// The paths this handle may reach, absolute, named as the handle sees them:
	// a path under a mount is authorized here, before it is resolved.
	allowed: Prefixes,
	// The subtrees that resolve elsewhere; see [`Producer::mount`]. Disjoint.
	mounts: Arc<[Mount]>,
	// The subtrees this handle never reaches despite `allowed`, absolute and
	// named as the handle sees them; see [`Consumer::exclude`].
	excluded: Arc<[Path]>,
	// The prefixes beneath which this handle publishes and serves no hidden path, absolute;
	// see [`Producer::exclude_hidden`]. Reads are unaffected.
	hidden: Arc<[Path]>,
	// The exact paths this handle is limited to within `allowed`, absolute and named as the
	// handle sees them; see [`Producer::scope_exact`].
	exact: Exact,
}

/// The exact paths a handle is limited to, absolute: each reaches itself but nothing beneath
/// it, unless that is one of them too.
///
/// Only local filtering: what a handle asks its peer about and its grants stay prefixes, which
/// cover every exact path.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
enum Exact {
	/// No limit.
	#[default]
	Whole,
	/// Only these paths, sorted and without repeats.
	Only(Arc<[Path]>),
}

impl Exact {
	/// The limit to exactly `paths`, sorted for lookup. `None` when there are none.
	fn of(mut paths: Vec<Path>) -> Option<Self> {
		paths.sort_unstable();
		paths.dedup();
		Self::sorted(paths)
	}

	/// The limit to `paths`, already sorted and without repeats, as a filtered limit is. `None`
	/// when there are none.
	fn sorted(paths: Vec<Path>) -> Option<Self> {
		debug_assert!(paths.windows(2).all(|pair| pair[0] < pair[1]), "exact paths unsorted");
		(!paths.is_empty()).then(|| Self::Only(paths.into()))
	}

	/// The exact paths, or `None` for no limit.
	fn paths(&self) -> Option<&[Path]> {
		match self {
			Self::Whole => None,
			Self::Only(paths) => Some(paths),
		}
	}

	/// Whether no exact path limits anything.
	fn is_whole(&self) -> bool {
		matches!(self, Self::Whole)
	}

	/// This limit kept to `path` alone, one of the exact paths; still no limit if it was none.
	fn only(&self, path: &Path) -> Self {
		debug_assert!(self.admits(path), "not an exact path");
		match self {
			Self::Whole => Self::Whole,
			Self::Only(_) => Self::Only([path.clone()].into()),
		}
	}

	/// Whether `text` is one of the exact paths.
	fn holds(exact: &[Path], text: &str) -> bool {
		exact.binary_search_by(|path| path.as_str().cmp(text)).is_ok()
	}

	/// The exact paths beneath `prefix`, not `prefix` itself.
	fn beneath<'a>(exact: &'a [Path], prefix: &str) -> impl Iterator<Item = &'a Path> {
		Self::run(exact, prefix).iter()
	}

	/// The exact paths beneath `prefix`, not `prefix` itself, as the run of the sorted list they
	/// form: those starting `prefix/`, found without building that text.
	fn run<'a>(exact: &'a [Path], prefix: &str) -> &'a [Path] {
		let first = match prefix.is_empty() {
			true => exact.partition_point(|path| path.is_empty()),
			false => {
				let below = || prefix.bytes().chain(std::iter::once(b'/'));
				exact.partition_point(|path| path.as_str().bytes().lt(below()))
			}
		};
		let rest = &exact[first..];
		&rest[..rest.partition_point(|path| Self::under(path.as_str(), prefix))]
	}

	/// The exact paths at or beneath `prefix`.
	fn within<'a>(exact: &'a [Path], prefix: &str) -> impl Iterator<Item = &'a Path> {
		let at = exact
			.binary_search_by(|path| path.as_str().cmp(prefix))
			.ok()
			.map(|index| &exact[index]);
		at.into_iter().chain(Self::beneath(exact, prefix))
	}

	/// Whether the text `path` is at or beneath the text `prefix`.
	fn under(path: &str, prefix: &str) -> bool {
		prefix.is_empty()
			|| path
				.strip_prefix(prefix)
				.is_some_and(|rest| rest.is_empty() || rest.starts_with('/'))
	}

	/// Whether the absolute `path` itself is reachable: one of the exact paths.
	fn admits(&self, path: &Path) -> bool {
		self.paths().is_none_or(|exact| Self::holds(exact, path.as_str()))
	}

	/// Whether a route at the absolute `prefix` covers an exact path: one at or beneath it.
	fn reaches(&self, prefix: &Path) -> bool {
		self.paths().is_none_or(|exact| {
			let prefix = prefix.as_str();
			Self::holds(exact, prefix) || Self::beneath(exact, prefix).next().is_some()
		})
	}

	/// Where a claim at the absolute `requested` prefix is filed within this limit, as [`filed`]
	/// says for a scope's prefixes: the prefix itself when it is an exact path that `covers`
	/// admits, and each exact path beneath it that both `covers` and `publishes` admit, since a
	/// listing shows a route only where an exact path is its prefix. Without `spread`, for what a
	/// peer announces, which may be a broadcast serving nothing deeper, those beneath it only when
	/// the prefix is not filed itself. `None` for no limit.
	fn filed(
		&self,
		requested: &Path,
		spread: bool,
		covers: impl Fn(&Path) -> bool,
		publishes: impl Fn(&Path) -> bool,
	) -> Option<Vec<(Path, u8)>> {
		let exact = self.paths()?;
		let segments = requested.parts().count();
		let own = (Self::holds(exact, requested.as_str()) && covers(requested)).then(|| (requested.clone(), 0));
		if own.is_some() && !spread {
			return Some(own.into_iter().collect());
		}
		let beneath = Self::beneath(exact, requested.as_str())
			.filter(|path| covers(path) && crate::path::wire_depth(path) <= Path::MAX_PARTS && publishes(path))
			.map(|path| {
				let below = u8::try_from(path.parts().count() - segments).expect("a path has at most 32 segments");
				(path.clone(), below)
			});
		Some(own.into_iter().chain(beneath).collect())
	}

	/// These limits within `allowed`, further limited to `paths` when given. `None` when no
	/// exact path is left.
	fn narrow(&self, allowed: &Prefixes, paths: Option<&[Path]>) -> Option<Self> {
		let Some(kept) = paths.or(self.paths()) else {
			return Some(Self::Whole);
		};
		let kept = (kept.iter())
			.filter(|path| allowed.matches(path.as_str()) && self.admits(path))
			.cloned()
			.collect();
		// Filtering the limit's own sorted paths keeps them sorted; new paths are sorted here.
		match paths {
			Some(_) => Self::of(kept),
			None => Self::sorted(kept),
		}
	}

	/// The exact paths as prefixes: what `allowed` narrows to, so it names no prefix the
	/// limit left nothing in.
	fn prefixes(&self) -> Option<Prefixes> {
		Some(
			(self.paths()?.iter())
				.filter_map(|path| crate::Prefix::all().rooted(path.as_str()).ok())
				.collect(),
		)
	}

	/// These limits for a cursor reading through `mount`, in the space of its target. `None`
	/// when no exact path lies at or beneath the mount point.
	fn through(&self, mount: &Mount) -> Option<Self> {
		let Some(exact) = self.paths() else {
			return Some(Self::Whole);
		};
		// A path above the mount point is not the mount's; one at or beneath it resolves there.
		// All share the mount point, so swapping it for the target keeps them sorted.
		Self::sorted(exact.iter().filter_map(|path| mount.resolve(path)).collect())
	}
}

/// What a reader through a mount may ask for, in the space of its target; see
/// [`OriginScope::through`].
struct Through {
	allowed: Prefixes,
	holes: Vec<Path>,
	exact: Exact,
}

/// A subtree a handle reads from elsewhere on the origin: `at/rest` resolves at
/// `target/rest`. Both absolute. An exact mount reads only `target` itself, at `at`.
#[derive(Clone, Debug, PartialEq, Eq)]
struct Mount {
	at: Path,
	target: Path,
	exact: bool,
}

/// A mount as a reader of a prefix sees it through a handle: where the origin holds
/// what it presents, and how the handle names that.
#[derive(Clone, Debug, PartialEq, Eq)]
#[cfg_attr(not(any(feature = "async", test)), expect(dead_code, reason = "async-only"))]
pub(crate) struct Mounted {
	mount: Mount,
	/// The absolute, origin-side prefix to read: the target, or beneath it for a
	/// reader's prefix beneath the mount point.
	pub interest: Path,
}

#[cfg_attr(not(feature = "async"), expect(dead_code, reason = "async-only"))]
impl Mounted {
	/// The handle-side mount point, which every claim read through it is named at or beneath.
	pub fn at(&self) -> &Path {
		&self.mount.at
	}

	/// How the handle names a claim at the absolute, origin-side `path`, which lies at
	/// or beneath the interest: at or beneath the mount point.
	pub fn name(&self, path: &Path) -> Option<Path> {
		self.mount.name(path)
	}

	/// Where the origin holds what the handle names at `path`, at or beneath the mount point.
	pub fn resolve(&self, path: &Path) -> Option<Path> {
		self.mount.resolve(path)
	}

	/// How many segments the handle-side `path` lies beneath the mount point: the most a
	/// claim read through the mount can be above it. A claim covering the whole target, which
	/// is broader than the mount point as the handle sees it, covers no more than that.
	pub fn beneath(&self, path: &Path) -> u64 {
		path.parts().count().saturating_sub(self.mount.at.parts().count()) as u64
	}

	/// Whether `other` reads through the same mount, whatever either reads of its target.
	pub fn same_mount(&self, other: &Self) -> bool {
		self.mount == other.mount
	}
}

impl Mount {
	/// Where the handle-side absolute `path` resolves, when it is under this mount
	/// and the result fits the wire limits.
	fn resolve(&self, path: &Path) -> Option<Path> {
		let rest = path.strip_prefix(&self.at)?;
		if self.exact && !rest.is_empty() {
			return None;
		}
		crate::path::reroot(&self.target, &rest)
	}

	/// Where the origin-side absolute `path` shows on the handle, when it is at or
	/// beneath the target and the result fits the wire limits. A route covering the target has
	/// no handle-side name.
	fn name(&self, path: &Path) -> Option<Path> {
		let rest = path.strip_prefix(&self.target)?;
		if self.exact && !rest.is_empty() {
			return None;
		}
		crate::path::reroot(&self.at, &rest)
	}

	/// Whether the origin-side absolute `path` has a handle-side name within the
	/// wire limits, so a reader could ask for it. A route covering the target always does.
	fn names(&self, path: &Path) -> bool {
		path.strip_prefix(&self.target).is_none_or(|rest| {
			if self.exact {
				return rest.is_empty();
			}
			crate::path::wire_depth(&self.at) + crate::path::wire_depth(&rest) <= Path::MAX_PARTS
				&& self.at.len() + usize::from(!self.at.is_empty() && !rest.is_empty()) + rest.len() <= Path::MAX_BYTES
		})
	}

	/// The handle-side absolute `prefixes` beneath this mount, as origin-side prefixes
	/// beneath its target. A member too deep to root covers no valid path and drops.
	fn translate(&self, prefixes: &Prefixes) -> Prefixes {
		let target = self.target.as_str();
		if self.exact {
			// The target as a prefix: what lies beneath it is filtered locally.
			return (prefixes.matches(self.at.as_str()))
				.then(|| crate::Prefix::all().rooted(target).ok())
				.flatten()
				.into_iter()
				.collect();
		}
		(prefixes.rebase(self.at.as_str()).iter())
			.filter_map(|member| member.rooted(target).ok())
			.collect()
	}

	/// A handle-side interest head as an origin-side one: a head beneath the mount
	/// moves under the target, and one above it hangs at the target itself.
	fn translate_head(&self, head: &Path) -> Option<Path> {
		match head.strip_prefix(&self.at) {
			Some(rest) if self.exact && !rest.is_empty() => None,
			Some(rest) => self.target.join(&rest).ok(),
			None => self.at.has_prefix(head).then(|| self.target.clone()),
		}
	}
}

impl OriginScope {
	/// A view that reaches nothing.
	#[cfg_attr(not(feature = "async"), expect(dead_code, reason = "async-only"))]
	fn empty() -> Self {
		Self {
			allowed: Prefixes::new(),
			mounts: Arc::from([]),
			excluded: Arc::from([]),
			hidden: Arc::from([]),
			exact: Exact::default(),
		}
	}

	/// This view narrowed to the absolute `prefixes`: the paths in both.
	fn narrow(&self, prefixes: &Prefixes) -> Option<Self> {
		self.limit(prefixes, None)
	}

	/// This view narrowed to exactly the absolute `paths`: those it reaches, and nothing
	/// beneath them unless named too. `None` when it reaches none of them.
	fn narrow_exact(&self, paths: &[Path]) -> Result<Option<Self>, Error> {
		let prefixes = (paths.iter())
			.map(|path| crate::Prefix::all().rooted(path.as_str()))
			.collect::<Result<Prefixes, _>>()
			.map_err(|_| BoundsExceeded)?;
		// A path this view cannot reach, excluded or beneath an exact mount's point, is not kept,
		// so a call left with none is refused.
		let reached: Vec<Path> = paths.iter().filter(|path| self.permits(path)).cloned().collect();
		if reached.is_empty() {
			return Ok(None);
		}
		Ok(self.limit(&prefixes, Some(&reached)))
	}

	/// This view narrowed to the absolute `prefixes`, and to exactly `paths` when given. With
	/// exact paths, `allowed` keeps only the prefixes naming them, so it never holds one a
	/// dropped exact path left behind.
	fn limit(&self, prefixes: &Prefixes, paths: Option<&[Path]>) -> Option<Self> {
		let mut allowed = self.allowed.intersect(prefixes);
		let exact = self.exact.narrow(&allowed, paths)?;
		if let Some(named) = exact.prefixes() {
			allowed = allowed.intersect(&named);
		}
		(!allowed.is_empty()).then(|| Self {
			allowed,
			exact,
			..self.clone()
		})
	}

	/// The mount the absolute `path` is under, if any.
	fn mount(&self, path: &Path) -> Option<&Mount> {
		self.mounts.iter().find(|mount| path.has_prefix(&mount.at))
	}

	/// Where the absolute `path` resolves on the origin: itself, or its mount
	/// target. `None` when the mount would resolve it past the wire limits.
	fn resolve(&self, path: &Path) -> Option<Path> {
		match self.mount(path) {
			Some(mount) => mount.resolve(path),
			None => Some(path.clone()),
		}
	}

	/// The absolute subtrees this view never publishes or serves: each excluded one, and each
	/// mount point's, as a mount is read-only.
	fn withheld(&self) -> impl Iterator<Item = &Path> {
		self.excluded.iter().chain(self.mounts.iter().map(|mount| &mount.at))
	}

	/// [`Self::withheld`] as a route is filed with it, shared when no mount adds to it.
	fn unserved(&self) -> Arc<[Path]> {
		match self.mounts.is_empty() {
			true => self.excluded.clone(),
			false => self.withheld().cloned().collect(),
		}
	}

	/// Whether this view may publish at the absolute `prefix`: nothing is published in a
	/// [withheld](Self::withheld) subtree, nor at a hidden path beneath an
	/// [`exclude_hidden`](Producer::exclude_hidden) prefix, nor where it covers none of the
	/// exact paths.
	fn publishes(&self, prefix: &Path) -> bool {
		!self.withheld().any(|withheld| prefix.has_prefix(withheld))
			&& !hides(&self.hidden, prefix)
			&& self.exact.reaches(prefix)
	}

	/// Whether this view reaches the absolute `path`: an exact path itself, never what lies
	/// beneath it or beneath an exact mount's point.
	fn permits(&self, path: &Path) -> bool {
		self.allowed.matches(path.as_str())
			&& !self.excluded.iter().any(|excluded| path.has_prefix(excluded))
			&& self.exact.admits(path)
			&& self.mount(path).is_none_or(|mount| !mount.exact || *path == mount.at)
	}

	/// The excluded subtrees a cursor must not present, in the space it reads: the
	/// origin's own, or `mount`'s target. `None` when an exclusion covers the whole mount.
	fn holes(&self, mount: Option<&Mount>) -> Option<Vec<Path>> {
		let Some(mount) = mount else {
			return Some(self.excluded.to_vec());
		};
		let mut holes = Vec::new();
		for excluded in self.excluded.iter() {
			if mount.at.has_prefix(excluded) {
				return None;
			}
			if excluded.has_prefix(&mount.at) {
				// Too deep for the mount to resolve, nothing beneath is nameable anyway.
				holes.extend(mount.resolve(excluded));
			}
		}
		Some(holes)
	}

	/// What a reader through `mount` may ask for, in the space of its target: the prefixes it
	/// may read, the excluded subtrees beneath the mount point, and the exact paths, which for
	/// an exact mount are the target alone. `None` when the mount reaches nothing.
	fn through(&self, mount: &Mount) -> Option<Through> {
		let holes = self.holes(Some(mount))?;
		let exact = match (self.exact.through(mount)?, mount.exact) {
			(Exact::Whole, true) => Exact::Only([mount.target.clone()].into()),
			(exact, _) => exact,
		};
		Some(Through {
			allowed: mount.translate(&self.allowed),
			holes,
			exact,
		})
	}

	/// What this view reaches, named from `root`.
	fn relative(&self, root: &Path) -> Prefixes {
		self.allowed.rebase(root.as_str())
	}
}

impl Default for OriginScope {
	fn default() -> Self {
		Self {
			allowed: Prefixes::all(),
			mounts: Arc::from([]),
			excluded: Arc::from([]),
			hidden: Arc::from([]),
			exact: Exact::default(),
		}
	}
}

/// The root and view a handle rooted at `base` with `scope` narrows to, as
/// [`Producer::scope_exact`] and [`Consumer::scope_exact`] describe.
fn scope_exact(
	base: &Path,
	scope: &OriginScope,
	root: impl TryInto<Path, Error: Into<Error>>,
	paths: &[Path],
) -> Result<(Path, OriginScope), Error> {
	let root = base.join(&path::convert(root)?)?;
	nameable(&root)?;
	let mut absolute = Vec::with_capacity(paths.len());
	for path in paths {
		nameable(path)?;
		let path = root.join(path).map_err(|_| BoundsExceeded)?;
		if crate::path::wire_depth(&path) > Path::MAX_PARTS {
			return Err(BoundsExceeded.into());
		}
		absolute.push(path);
	}
	let scope = (scope.narrow_exact(&absolute)?).ok_or(Error::Stream(crate::StreamError::Unauthorized))?;
	Ok((root, scope))
}

/// Where a cursor listing `allowed` hangs: each member as a path. A member too long for a
/// path covers none and asks for nothing.
fn heads(allowed: &Prefixes) -> Vec<Path> {
	allowed
		.iter()
		.filter_map(|prefix| Path::new(prefix.as_str()).ok())
		.collect()
}

/// Which routes beneath a hidden segment an announce cursor reports.
///
/// A route is hidden when a segment below the cursor's requested prefix (its
/// interest head) starts with `.`; a prefix that names the dot segment itself
/// lists what is under it. Only discovery is affected: a request by exact path
/// resolves either way.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub(super) struct Hidden {
	/// Report hidden routes too.
	include: bool,
	/// Measure visibility from the request prefix instead of authorization heads.
	from: Option<Path>,
}

impl Hidden {
	/// Whether a cursor hanging at `heads` reports a route at or beneath `prefix`. A hidden
	/// segment hides everything beneath it.
	fn reaches(&self, heads: &[Path], prefix: &Path) -> bool {
		self.include || !hides(self.from.as_ref().map(std::slice::from_ref).unwrap_or(heads), prefix)
	}

	/// This rule for a cursor reading through `mount`, whose heads sit on the target.
	fn translate(&self, mount: &Mount) -> Self {
		Self {
			include: self.include,
			from: self.from.as_ref().and_then(|head| mount.translate_head(head)),
		}
	}
}

/// Whether a segment of `prefix` below the head it sits under starts with `.`.
/// A route at or above a head has nothing below it, so it never hides.
fn hides(heads: &[Path], prefix: &Path) -> bool {
	heads
		.iter()
		.any(|head| prefix.strip_prefix(head).is_some_and(|below| below.is_hidden()))
}

/// What a [`Routes`] yields: how the route covering a prefix changed, and that route.
#[derive(Clone, Debug)]
#[non_exhaustive]
pub struct RouteEvent {
	/// How the route changed.
	pub kind: RouteKind,
	/// The route; for [`RouteKind::End`], its last advertised route.
	pub announce: Announce,
}

/// How the route covering a prefix changed.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[non_exhaustive]
pub enum RouteKind {
	/// A route now covers the prefix; the cursor had none there.
	Start,
	/// The route covering the prefix changed hops, cost, epoch or
	/// [availability](RouteInfo::available), with the same identity; it is delivered in
	/// place.
	Update,
	/// The origin withdrew the route, as far as this origin knows, and no other covers
	/// the prefix.
	End,
	/// This origin let go of the route, and no other covers the prefix: the session it
	/// arrived on closed, or the route layer lost every path to it. Its origin may still
	/// serve it; only an [`End`](Self::End) says it stopped.
	Offline,
	/// Another [`Identity`] now serves the prefix: another stream, such as a publisher
	/// that restarted, a redundant ingest switching, or a pool failing over.
	///
	/// Whatever was resolved under the prefix before is the old stream: drop it and
	/// request afresh to follow the new one. Subscriptions already open stay on the old
	/// one until dropped or its route goes.
	Restart,
}

/// A route over a prefix, as an announcement listing or a [`Routes`] stream reports it.
///
/// An announcement is always a prefix, never a broadcast: it advertises that
/// [`prefix`](Self::prefix) and every path beneath it are servable. A broadcast
/// announces its own path, so the prefix usually names one, but resolve it with
/// [`Consumer::request`]; the application decides which paths name
/// broadcasts, and filters them locally when it wants a subset.
#[derive(Clone, Debug)]
#[non_exhaustive]
pub struct Announce {
	/// The prefix the route covers, relative to the consuming cursor's root.
	pub prefix: Path,
	/// The route serving the prefix. On a retraction this carries its last
	/// advertised metadata.
	pub route: RouteInfo,
}

/// Publishes broadcasts and announces routes into an origin.
#[derive(Clone)]
pub struct Producer {
	// Identity for this origin. Appended to route hops when re-announcing so
	// downstream relays can detect loops and prefer the shortest path.
	node: NonZeroU64,
	max_hops: NonZeroUsize,

	// The absolute patterns this handle may publish under.
	scope: OriginScope,

	// The prefix that is automatically stripped from all paths.
	root: Path,

	// The origin's shared state: the route table, announce cursors, and the
	// remotely-served fronts. Shared with every derived consumer.
	shared: kio::Shared<SendCell<OriginState>>,

	// The cache pool inherited by broadcasts created under this origin (sessions
	// mint their remote broadcasts with it). Unbounded by default.
	pool: cache::Pool,

	// Max age ceiling inherited by broadcasts created under this origin (see
	// [`Config::cache_duration`]). No ceiling by default.
	cache_duration: Option<Duration>,

	// Ingress stats context. Broadcasts created through this producer are attributed
	// to it (writes counted on the subscriber/ingress side). Empty (no-op) unless a
	// session tagged this handle via [`Self::with_stats`].
	stats: stats::Session,

	// The link routes announced through this handle arrive on (see
	// [`Self::with_link`]).
	link: Link,

	// Counts the snapshots a session's requests through this handle have yet to land.
	landing: Landing,

	// The rank of that link; see [`Self::with_priority`].
	priority: Priority,

	// Whether this origin forwards; see [`Config::proxy`].
	proxy: bool,

	// Submission handle to the origin's [`Driver`]: source watchers, fronts, and
	// serve tasks queued here run when the driver is polled. Closed once the
	// driver drops, which is what makes later mutations fail with `Closed`.
	tasks: Tasks,

	// The clock advanced by the origin driver.
	timers: Deadlines,

	// What the frames written through this handle may allocate up front, shared by every
	// broadcast it creates.
	frames: super::frame::Budget,

	// What the live edges of the tracks written through this handle may hold, shared by
	// every broadcast it creates.
	edges: super::cache::Edges,
}

impl Producer {
	/// Resolve one reader on the same table the session populates, as [`Consumer::lookup`] does
	/// for a viewer on a serving session: through a split horizon excluding a peer no route
	/// passes through.
	#[cfg(feature = "_fuzz")]
	pub(crate) fn reader_identity(&self, path: &Path) -> Identity {
		let state = self.shared.lock();
		let viewer = Horizon {
			exclude: Some(Hop::from(NonZeroU64::new(0x7e57_0001).expect("non-zero"))),
			..Horizon::default()
		};
		let horizon = viewer.effective(&state.routes, path);
		(state.best_route(path, horizon, &HashSet::new(), |_| true))
			.expect("the stacked path is served")
			.identity
			.clone()
	}

	/// Build a producer from a [`Config`] (identity + cache pool) with no scoped
	/// prefix and no pre-existing broadcasts, paired with the [`Driver`] that runs
	/// the origin's lifecycle work.
	///
	/// Poll the driver with caller-supplied time for the origin to make progress.
	/// `moq_tokio::origin::spawn` wraps this for tokio callers.
	#[expect(deprecated, reason = "Preserve the legacy cache duration ceiling until removal")]
	pub fn new(config: Config) -> (Self, Driver) {
		let (tasks, set) = TaskSet::new();
		let scope = OriginScope::default();
		let timers = Deadlines::new(Instant::ZERO);
		let mut state = OriginState::new(config.update_hold, config.standby);
		state.resolver = config.resolver;
		let shared = kio::Shared::new(SendCell::new(state));
		let pool = config.pool.clone();
		let producer = Self {
			node: config.node.unwrap_or_else(|| crate::NodeId::random().into()),
			max_hops: config.max_hops.min(MAX_HOP_LIMIT),
			scope: scope.clone(),
			root: Path::default(),
			shared: shared.clone(),
			pool: config.pool,
			cache_duration: config.cache_duration,
			stats: stats::Session::default(),
			link: Link::Local,
			landing: Landing::default(),
			priority: Priority::default(),
			proxy: config.proxy,
			tasks,
			timers: timers.clone(),
			frames: Default::default(),
			edges: Default::default(),
		};
		let driver = Driver {
			state: DriverState {
				set,
				shared,
				done: false,
			},
			timers,
			pool,
		};
		(producer, driver)
	}

	/// Bound what the newest groups of every track published through this handle, and any handle
	/// derived from it, hold in all, as `session::Limits::live_edges` bounds a session's. `None`
	/// leaves them unbounded.
	///
	/// The cache never evicts a live track's newest group, so give each untrusted in-process
	/// publisher (such as a gateway's client) a handle of its own from this. Past the limit the
	/// publisher sheds its own cached frames in the order a session does, giving up tracks nobody reads
	/// before what readers took of another, such as its catalog. It keeps the frame being written,
	/// never touches another handle's, and can keep publishing. A frame still streaming in when
	/// its group is shed loses that group, whose writer then fails.
	///
	/// Each call starts a fresh budget, replacing any this handle had, and also gives the handle
	/// its own allowance for allocating frames in flight up front. A broadcast keeps the budget of
	/// the handle its route was opened on. A session sets its own budget on the handle it is given.
	pub fn with_live_edges(mut self, live_edges: Option<u64>) -> Self {
		self.frames = Default::default();
		self.edges = super::cache::Edges::new(live_edges);
		self
	}

	/// Count the snapshots this handle (and any handle derived from it) takes on `landing`,
	/// so its session can tell once its peer's initial announcements are all in.
	#[cfg_attr(not(feature = "async"), expect(dead_code, reason = "async-only"))]
	pub(crate) fn with_landing(mut self, landing: Landing) -> Self {
		self.landing = landing;
		self
	}

	/// Keep the session from reading as holding its peer's initial announcements until the guard
	/// drops, for what it has yet to hear besides an answer to a request.
	#[cfg_attr(not(feature = "async"), expect(dead_code, reason = "async-only"))]
	pub(crate) fn owe(&self) -> Owed {
		self.landing.owe()
	}

	/// The session's peer is leaving or the session failed, so the session never again reads as
	/// holding its initial announcements, whatever is released.
	#[cfg_attr(not(feature = "async"), expect(dead_code, reason = "async-only"))]
	pub(crate) fn unsync(&self) {
		self.landing.add();
	}

	/// The ingress context set by [`Self::with_stats`], for registering a gateway's wire counters.
	pub fn stats(&self) -> &stats::Session {
		&self.stats
	}

	/// Attach an ingress stats context: broadcasts created through this handle (and
	/// any handle derived from it) are attributed to `session` on the subscriber
	/// (ingress) side. Pass [`stats::Session::default`] to opt out.
	pub fn with_stats(mut self, session: stats::Session) -> Self {
		self.stats = session;
		self
	}

	/// Set the link this handle (and any handle derived from it) is given to.
	///
	/// Hand a session with another relay a [`Link::Peer`] handle, so this origin can
	/// tell what entered here from what a peer forwarded. Hand a [`Link::Upstream`]
	/// handle to a session with a peer that should reach everything here without this
	/// relay carrying its traffic to other upstreams, such as an edge's link to a core
	/// or a drone's link to its CDN: a [`Consumer`] taken from it hides every route an
	/// upstream handle announced.
	///
	/// A client publishing from a non-[`Link::Local`] handle leaves a broadcast outside
	/// its grant off the session instead of closing it.
	pub fn with_link(mut self, link: Link) -> Self {
		self.link = link;
		self
	}

	/// Rank the link this handle (and any handle derived from it) is given to:
	/// higher wins, and every handle starts at the neutral [`Priority::default`].
	///
	/// Applies to the routes a session lands from its peer through this handle, not to
	/// a route created here. Only an identity's newest epoch is
	/// eligible, but among eligible routes priority decides before cost, so links to different
	/// operators rank by this instead of comparing their metrics. Hand each CDN's
	/// session its own rank to use the primary while it has a route and fail over to
	/// the next.
	///
	/// A moq-lite-07 route ranks by the lowest priority of any link on its path, so
	/// two relays never prefer each other's paths forever. A link promoted above the
	/// links before it gains nothing there: demote the fallbacks instead.
	///
	/// While meshes mix versions, a [`Link::Peer`] or [`Link::Upstream`] session that
	/// negotiates a version before moq-lite-07 ranks one step lower (a positive
	/// priority counts as 0), so a pure moq-lite-07 path at the same priority wins.
	pub fn with_priority(mut self, priority: Priority) -> Self {
		self.priority = priority;
		self
	}

	/// Whether this origin forwards what it learns; see [`Config::proxy`].
	#[cfg_attr(not(feature = "async"), expect(dead_code, reason = "async-only"))]
	pub(crate) fn proxy(&self) -> bool {
		self.proxy
	}

	/// The rank of the link this handle is given to; see [`Self::with_priority`].
	#[cfg_attr(not(feature = "async"), expect(dead_code, reason = "async-only"))]
	pub(crate) fn priority(&self) -> Priority {
		self.priority
	}

	/// The link this handle's routes arrive on; see [`Self::with_link`].
	#[cfg_attr(not(any(feature = "async", test)), expect(dead_code, reason = "async-only"))]
	pub(crate) fn link(&self) -> Link {
		self.link
	}

	/// The route layer node every lite-07 session on this origin shares; see
	/// [`Consumer::route_node`].
	#[cfg_attr(not(any(feature = "async", test)), expect(dead_code, reason = "async-only"))]
	pub(crate) fn route_node(&self) -> crate::route::Node {
		self.consume().route_node()
	}

	/// This origin's construction config, less its Node ID: an origin built from it is a
	/// new node.
	#[expect(deprecated, reason = "Preserve the legacy cache duration ceiling until removal")]
	pub fn config(&self) -> Config {
		let shared = self.shared.lock();
		Config {
			resolver: shared.resolver.clone(),
			node: None,
			max_hops: self.max_hops,
			pool: self.pool.clone(),
			cache_duration: self.cache_duration,
			proxy: self.proxy,
			update_hold: shared.update_hold,
			standby: shared.standby,
		}
	}

	/// Extract this origin's cache, budget, and stats settings for direct single-session
	/// broadcast consumption without pinning the origin.
	#[cfg_attr(not(feature = "async"), expect(dead_code, reason = "async-only"))]
	pub(crate) fn direct_params(&self) -> DirectParams {
		DirectParams {
			pool: self.pool.clone(),
			cache_duration: self.cache_duration,
			frames: self.frames.clone(),
			// As `create_source` does, so a peer's or upstream's broadcast is cached as one.
			edges: self.edges.clone().with_link(self.link),
			stats: self.stats.clone(),
		}
	}

	/// Returns this origin's Node ID, random for each run.
	pub fn node(&self) -> crate::NodeId {
		self.node.into()
	}

	/// Whether `id`, as a peer declared it, names this origin: its node id, which is also
	/// the relay its moq-lite-07 Node ID names.
	pub fn is_own(&self, id: crate::NodeId) -> bool {
		id == self.node()
	}

	// Sessions enforce the policy configured once on the origin.
	#[cfg_attr(not(feature = "async"), expect(dead_code, reason = "async-only"))]
	pub(crate) fn max_hops(&self) -> NonZeroUsize {
		self.max_hops
	}

	/// A producer with *no* allowed prefixes: it can't publish anything and
	/// advertises no subscribe interest (its `allowed()` is empty, so the
	/// subscriber issues no ANNOUNCE_PLEASE). Used to fill an unset session half
	/// so both the publisher and subscriber loops still run.
	#[cfg_attr(not(feature = "async"), expect(dead_code, reason = "async-only"))]
	pub(crate) fn empty() -> Self {
		// No allowed prefixes means no broadcast is ever created, so nothing will
		// ever be queued on the detached submission handle.
		let (tasks, _) = TaskSet::new();
		Self {
			node: crate::NodeId::random().into(),
			scope: OriginScope::empty(),
			max_hops: MAX_HOP_LIMIT,
			root: Path::default(),
			shared: kio::Shared::new(SendCell::new(OriginState::new(DEFAULT_UPDATE_HOLD, false))),
			// Direct session reads still cache groups, even with discovery disabled.
			pool: Config::default().pool,
			cache_duration: None,
			stats: stats::Session::default(),
			link: Link::Local,
			landing: Landing::default(),
			priority: Priority::default(),
			proxy: false,
			tasks,
			timers: Deadlines::new(Instant::ZERO),
			frames: Default::default(),
			edges: Default::default(),
		}
	}

	/// Create a route at exactly `path`, owning a new broadcast to fill.
	///
	/// This is how local content enters an origin. Fill the broadcast through
	/// [`Route::broadcast`]. The route serves a fresh random identity, minted here and
	/// kept for its lifetime, across [`Route::withdraw`] and [`Route::announce`], since
	/// its keys continue: a new route is a new stream that never splices into an
	/// old one. A publisher that continues one key space across restarts may name
	/// a stable identity instead ([`RouteOptions::with_identity`]).
	///
	/// Announced at once unless created [`RouteOptions::hidden`]. A hidden route exists
	/// for nobody until [`Route::announce`]: until then no announce cursor lists it and
	/// a request for its path fails with [`StreamError::Unroutable`](crate::StreamError::Unroutable), for a consumer of this
	/// origin exactly as for a peer. Create it hidden when the tracks a subscriber needs
	/// first, such as a catalog, are not there yet. To serve paths on demand without
	/// publishing each one, use [`Self::claim`].
	///
	/// Announcing is visible to local consumers before it returns; only lifecycle work
	/// (track serving, teardown) waits for the [`Driver`] to be polled. Register a
	/// [`broadcast::Producer::requests`] handler before announcing, so the first
	/// consumer finds the tracks it serves.
	///
	/// Dropping the last clone of the route retracts it, as does closing its broadcast.
	///
	/// Fails with `Error::Stream(StreamError::Unauthorized)` if `path` is outside the prefixes this
	/// producer may publish under (after [`scope`](Self::scope)), not one of its exact paths
	/// (after [`scope_exact`](Self::scope_exact)), or beneath a [`mount`](Self::mount),
	/// [`Error::BoundsExceeded`] if the full rooted path exceeds
	/// [`Path::MAX_PARTS`] or [`Path::MAX_BYTES`], [`path::Error::Wildcard`] if it holds a `*`,
	/// [`path::Error::Navigation`] for a literal `.` or `..`, [`path::Error::ControlChar`] for a
	/// control character, or [`Error::Closed`] once the origin's [`Driver`] has been dropped.
	pub fn route(&self, path: impl TryInto<Path, Error: Into<Error>>, options: RouteOptions) -> Result<Route, Error> {
		let full = self.root.join(&path::convert(path)?)?;
		self.exact(full, options, None)
	}

	/// Whether this handle could publish a route at the absolute `full` prefix: the name
	/// is one a broadcast may have, its scope overlaps the subtree (as a forwarded claim is admitted, a covering prefix
	/// serving the permitted descendants), and no mount or excluded subtree covers it.
	#[cfg_attr(not(feature = "async"), expect(dead_code, reason = "async-only"))]
	pub(crate) fn publishable(&self, full: &Path) -> bool {
		publish_path(full).is_ok() && self.scope.allowed.overlaps(full.as_str()) && self.scope.publishes(full)
	}

	/// How many places [`Self::forward`] files a route at `prefix` at: none it would refuse.
	#[cfg(feature = "async")]
	pub(crate) fn places(&self, prefix: &Path) -> usize {
		Announcing::new(self, prefix, false).map_or(0, |announcing| announcing.prefixes.len())
	}

	/// An exact route at the absolute `full` path, answering `request` on its first
	/// announce when it is a job's.
	#[expect(deprecated, reason = "Preserve the legacy cache duration ceiling until removal")]
	fn exact(&self, full: Path, options: RouteOptions, request: Option<ListedClaim>) -> Result<Route, Error> {
		publish_path(&full)?;
		if !self.scope.permits(&full) || !self.scope.publishes(&full) {
			return Err(Error::Stream(crate::StreamError::Unauthorized));
		}
		// Resolve the ingress counters once, keyed by the absolute broadcast path.
		let ingress = self.stats.ingress(&full);

		// The broadcast is a route table entry at its exact path from the start,
		// hidden from cursors and requests until it announces. The entry lives
		// as long as the route, or until the broadcast closes.
		let announcing = Announcing {
			hop: Hop::from(self.node),
			shared: self.shared.clone(),
			requested: full.clone(),
			prefixes: vec![(full.clone(), 0)],
			unserved: self.scope.unserved(),
			hidden: self.scope.hidden.clone(),
			// Limited to the broadcast's own path, the only one it serves, so a request beneath
			// falls through to a broader route, as for a claim from this handle.
			exact: self.scope.exact.only(&full),
			alone: false,
			local: true,
			link: self.link,
			priority: Priority::default(),
			stats: self.stats.clone(),
		};
		let info = broadcast::Info {
			pool: self.pool.clone(),
			cache_duration: self.cache_duration,
			path: full,
			identity: None,
			frames: self.frames.clone(),
			// Only a local link's tracks keep the pool's floor: a peer's can be fetched again.
			edges: self.edges.clone().with_link(self.link),
		};
		let source = info.produce().with_stats(ingress);
		let entry = announcing.announce(
			options.info(),
			Serving {
				server: None,
				job: request.as_ref().map(|request| request.home.clone()),
				source: Some(source.consume()),
				advertised: false,
			},
		)?;
		// A job priced above its claim at the claim's own path would lose that path to it;
		// refused here, the request drops and its requesters are refused.
		if request.is_some() {
			entry.priced(options.cost)?;
		}
		let hidden = options.hidden;
		let control = RouteControl::new(options, &entry, request);
		let route = Route {
			state: Arc::new(RouteState {
				announcement: entry,
				control: kio::Lock::new(control),
				forwarded: false,
				keepalive: std::sync::Mutex::new(Some(self.tasks.keepalive())),
			}),
			broadcast: source.clone(),
		};
		// Closing the broadcast retracts the route, and refuses the request a job's route
		// has not answered yet. The broadcast holds only a weak reference, so it never
		// keeps the route alive.
		let weak = Arc::downgrade(&route.state);
		source.on_close(Box::new(move || {
			if let Some(state) = weak.upgrade() {
				state.ended();
			}
		}));
		if !hidden {
			route.announce()?;
		}
		Ok(route)
	}

	/// Mint a standalone source broadcast for a served-route request: it carries
	/// this origin's cache policy and ingress attribution, but
	/// is *not* entered into the route table. Sessions answer
	/// a prefix route's requests with one of these; the requester already holds
	/// the request's result channel, so the table never needs to resolve it.
	/// The source takes new tracks only while `validity` holds.
	#[cfg_attr(not(feature = "async"), expect(dead_code, reason = "async-only"))]
	#[expect(deprecated, reason = "Preserve the legacy cache duration ceiling until removal")]
	pub(crate) fn create_source(
		&self,
		path: Path,
		validity: crate::model::broadcast::RequestValidity,
	) -> broadcast::Producer {
		// The path came off a served request, whose root join already fit.
		let full = self.root.join(&path).expect("request path fits");
		let ingress = self.stats.ingress(&full);
		broadcast::Info {
			pool: self.pool.clone(),
			cache_duration: self.cache_duration,
			path: full,
			identity: None,
			frames: self.frames.clone(),
			edges: self.edges.clone().with_link(self.link),
		}
		.produce()
		.with_stats(ingress)
		.with_validity(validity)
	}

	/// Advertise a route without serving it: a claim that paths under `prefix`
	/// can be served, answered by nothing.
	///
	/// A request under an advertise-only route resolves [`StreamError::Unroutable`]
	/// unless an announced broadcast or a prefix route ([`Self::claim`]) covers
	/// the path too. Tests use it to shape the route table; everything else
	/// advertises through a [`Route`] or [`Claim`], which serves what it claims.
	#[cfg(test)]
	pub(crate) fn announce(
		&self,
		prefix: impl TryInto<Path, Error: Into<Error>>,
		route: RouteInfo,
	) -> Result<AnnounceProducer, Error> {
		Announcing::new(self, prefix, false)?.announce(
			route,
			Serving {
				server: None,
				job: None,
				source: None,
				advertised: true,
			},
		)
	}

	/// Start a [`Snapshot`] under `prefix`: the announce consumers it overlaps are not
	/// synced until the returned guard drops. Taken before the request goes out, so
	/// nothing reads as synced in between.
	#[cfg_attr(not(any(feature = "async", test)), expect(dead_code, reason = "async-only"))]
	pub(crate) fn snapshot(&self, prefix: impl TryInto<Path, Error: std::fmt::Debug>) -> Snapshot {
		let prefix = self
			.root
			.join(&prefix.try_into().expect("snapshot prefix"))
			.expect("snapshot prefix fits");
		self.shared
			.lock()
			.snapshot(&self.shared, prefix, self.link, &self.landing)
	}

	/// Hear what this handle's session should ask its peer about: the broadest
	/// prefixes readers of the origin want discovered, mapped onto this handle's
	/// scope, starting with the current ones.
	#[cfg_attr(not(feature = "async"), expect(dead_code, reason = "async-only"))]
	pub(crate) fn interests(&self) -> Interests {
		let queue = kio::Queue::new();
		let mut state = self.shared.lock();
		let id = state.next_listener;
		state.next_listener += 1;
		let listener = Listener {
			id,
			root: self.root.clone(),
			heads: (self.allowed().iter())
				.filter_map(|prefix| Path::new(prefix.as_str()).ok())
				.collect(),
			allowed: self.scope.allowed.clone(),
			link: self.link,
			landing: self.landing.clone(),
			queue: queue.clone(),
		};
		match state.closed {
			true => queue.close(),
			false => {
				for prefix in state.routes.interests_from(&Path::empty()) {
					for relative in listener.asks(&prefix) {
						// A head too long to root covers no path, so nothing reads it.
						let Ok(absolute) = self.root.join(&relative) else {
							continue;
						};
						let snapshot = state.snapshot(&self.shared, absolute, self.link, &self.landing);
						let _ = queue.try_push(InterestChange {
							prefix: relative,
							wanted: true,
							snapshot: Some(snapshot),
						});
					}
				}
				state.listeners.push(listener);
			}
		}
		Interests {
			shared: self.shared.clone(),
			id,
			queue,
		}
	}

	/// Whether routes arrive here on a link between relays ([`Link::Peer`] or
	/// [`Link::Upstream`]), whose sessions discover everything they may.
	#[cfg_attr(not(feature = "async"), expect(dead_code, reason = "async-only"))]
	pub(crate) fn relays(&self) -> bool {
		self.link != Link::Local
	}

	/// Create a [`Claim`] over `prefix` that serves the requests beneath it.
	///
	/// A route is always a prefix on the wire: a claim covers `prefix` and every path
	/// beneath it (the empty prefix claims every path). A service that only serves some of
	/// them, say `pid/*.hang`, advertises the covering prefix and refuses the
	/// rest as they are requested; consumers narrow what they list locally.
	/// This is the one shape every wire carries, so a route means the same
	/// thing on every hop.
	///
	/// A consumer resolving a path under it through this route is handed to
	/// [`Claim::poll_requested`] as a [`Request`]: answer it by serving a broadcast already
	/// held ([`Request::serve`]), under this route's identity, or by creating the path's
	/// own exact route ([`Request::route`]). This is how a service answers a whole
	/// subtree without publishing each path ahead of time; a publisher that
	/// knows its broadcasts creates each one's exact route with [`Self::route`]
	/// instead, so subscribers can enumerate them.
	///
	/// The claim keeps its identity, minted unless `options` names one, for as long as it
	/// lives: the exact routes answering its requests each carry their own, so a job that
	/// ends and restarts is a new stream at its path without touching the claim or its
	/// other paths. See [`Request::route`].
	///
	/// The claim is priced, credentialed and shown like an exact route. It is visible
	/// for as long as the returned [`Claim`] (and every clone) lives, unless withdrawn.
	///
	/// The prefix must overlap this producer's scope. Individual requests remain
	/// authoritative and are refused when the scope does not cover them.
	pub fn claim(&self, prefix: impl TryInto<Path, Error: Into<Error>>, options: RouteOptions) -> Result<Claim, Error> {
		let advertised = !options.hidden;
		self.serving_route(prefix, options.info(), Some(self.clone()), advertised, options)
	}

	/// Land a peer's route with its wire metadata. With exact paths, one shown beneath the prefix
	/// its claim was made at ([`Lane::above`]) serves only the path it is filed at
	/// ([`RouteEntry::serves_only_its_prefix`]), since such a claim is filed at every exact path
	/// it covers (see [`Self::filed_exact`]); an update moving Above across zero moves that too.
	#[cfg(any(feature = "async", test))]
	pub(crate) fn forward(
		&self,
		prefix: impl TryInto<Path, Error: Into<Error>>,
		mut info: RouteInfo,
	) -> Result<Claim, Error> {
		// A handle that names no identity serves one of its own.
		let identity = info.identity.get_or_insert_with(Identity::random).clone();
		let options = RouteOptions {
			hidden: false,
			cost: info.cost,
			auth: info.auth.clone(),
			identity: Some((identity, info.epoch)),
		};
		self.serving_route(prefix, info, None, true, options)
	}

	fn serving_route(
		&self,
		prefix: impl TryInto<Path, Error: Into<Error>>,
		info: RouteInfo,
		publisher: Option<Producer>,
		advertised: bool,
		options: RouteOptions,
	) -> Result<Claim, Error> {
		let mut announcing = Announcing::new(self, prefix, publisher.is_some())?;
		// A handle's priority ranks the link a session lands its routes through, never a claim
		// created here: that would outrank the jobs answering it, which an exact route never
		// takes, and keep winning their paths.
		if publisher.is_some() {
			announcing.priority = Priority::default();
		}
		let serve = kio::Shared::<ServeState>::default();
		{
			let mut state = serve.lock();
			state.requests.add_handler();
			state.publishing = publisher.is_some();
		}
		let announcement = announcing.announce(
			info,
			Serving {
				server: Some(serve.clone()),
				job: None,
				source: None,
				advertised,
			},
		)?;
		let control = RouteControl::new(options, &announcement, None);
		// A session's route outlives nothing it was given: dropping it means the session lost it.
		let forwarded = publisher.is_none();
		Ok(Claim {
			state: Arc::new(RouteState {
				announcement,
				control: kio::Lock::new(control),
				forwarded,
				keepalive: std::sync::Mutex::new(Some(self.tasks.keepalive())),
			}),
			server: serve,
			publisher: publisher.map(Arc::new),
		})
	}

	/// Returns a producer rooted at `root` and restricted to `prefixes`, each covering
	/// its whole subtree.
	///
	/// `root` is relative to this producer's root, and `prefixes` are relative to
	/// the new root. Returns `Error::Stream(StreamError::Unauthorized)` when the requested scope has
	/// no overlap with this producer's scope, or [`Error::BoundsExceeded`] when
	/// rooting the prefixes would exceed the path limit or the root holds a `*`.
	pub fn scope(&self, root: impl TryInto<Path, Error: Into<Error>>, prefixes: &Prefixes) -> Result<Producer, Error> {
		let root = self.root.join(&path::convert(root)?)?;
		let rooted = prefixes.rooted(root.as_str()).map_err(|_| BoundsExceeded)?;
		let scope = self
			.scope
			.narrow(&rooted)
			.ok_or(Error::Stream(crate::StreamError::Unauthorized))?;
		Ok(Producer {
			node: self.node,
			max_hops: self.max_hops,
			scope,
			root,
			shared: self.shared.clone(),
			pool: self.pool.clone(),
			cache_duration: self.cache_duration,
			stats: self.stats.clone(),
			link: self.link,
			landing: self.landing.clone(),
			priority: self.priority,
			proxy: self.proxy,
			tasks: self.tasks.clone(),
			timers: self.timers.clone(),
			frames: self.frames.clone(),
			edges: self.edges.clone(),
		})
	}

	/// Returns a producer rooted at `root` and restricted to exactly `paths`: each one
	/// itself, but nothing beneath it unless that is in `paths` too.
	///
	/// As [`scope`](Self::scope), but a broadcast at `paths[i]/rest` is neither published,
	/// served, nor discovered through the result. Only local filtering:
	/// [`allowed`](Self::allowed) reports each path as a prefix, and so does what a session
	/// asks its peer about. Returns `Error::Stream(StreamError::Unauthorized)` when this producer
	/// reaches none of `paths`, [`Error::BoundsExceeded`] when a rooted path exceeds the path
	/// limit, and [`path::Error::Wildcard`] when `root` or a path holds a `*`.
	///
	/// A claim through the result is announced at each exact path at or beneath its prefix. What
	/// a peer announces through the result is filed at its own prefix when that is one of the
	/// exact paths, since it may be a broadcast that serves nothing deeper, and otherwise at each
	/// exact path beneath it, as is a moq-lite-07 claim shown beneath the prefix it was made at.
	/// A plain listing for a reader limited to a deeper exact path, such as `room/a/b` beneath a
	/// peer's claim on `room`, then shows nothing, though its request is served. A covering
	/// listing rooted at or above `room` shows the claim; one rooted at `room/a` shows it when the
	/// claim serves one of the reader's exact paths.
	///
	/// The limit stays local: a peer of any version is told each such filing as a claim on the
	/// prefix it is filed at, where it may serve that path, and on moq-lite-07 how far beneath the
	/// claim's own prefix it lies. A request it sends beneath an exact path is refused here, or
	/// answered by another route covering it, as beneath a claim from an
	/// [`exclude`](Self::exclude)d producer.
	pub fn scope_exact(&self, root: impl TryInto<Path, Error: Into<Error>>, paths: &[Path]) -> Result<Producer, Error> {
		let (root, scope) = scope_exact(&self.root, &self.scope, root, paths)?;
		Ok(Producer {
			scope,
			root,
			..self.clone()
		})
	}

	/// A clone that never reaches the subtree at `prefix`, relative to this root:
	/// nothing is published or announced at or beneath it, and a consumer derived
	/// from the result does not see it. [`allowed`](Self::allowed) is unchanged.
	pub fn exclude(&self, prefix: impl TryInto<Path, Error: Into<Error>>) -> Result<Self, Error> {
		let prefix = self.root.join(&path::convert(prefix)?)?;
		let mut producer = self.clone();
		producer.scope.excluded = self.scope.excluded.iter().cloned().chain([prefix]).collect();
		Ok(producer)
	}

	/// A clone that publishes and serves no hidden path beneath `prefix`, relative to this
	/// root: one with a segment below `prefix` that starts with `.`, as a socket or other
	/// plumbing beneath a publisher's own prefix is named. Neither a route at such a path
	/// nor a claim covering it serves it. Reads and [`allowed`](Self::allowed) are unchanged.
	pub fn exclude_hidden(&self, prefix: impl TryInto<Path, Error: Into<Error>>) -> Result<Self, Error> {
		let prefix = self.root.join(&path::convert(prefix)?)?;
		let mut producer = self.clone();
		producer.scope.hidden = self.scope.hidden.iter().cloned().chain([prefix]).collect();
		Ok(producer)
	}

	/// Returns a producer that reads the subtree at `at` from `target` instead.
	///
	/// Both are relative to this producer's root. A consumer derived from the
	/// result resolves `at/rest` at `target/rest`, through the one front serving
	/// that path, and presents the routes under `target` (or covering it) under
	/// `at`. Permissions stay named from the handle's side: a later
	/// [`scope`](Self::scope) authorizes `at/rest` as written. The mount is
	/// read-only: nothing is published at or beneath `at`, nor served there by a claim
	/// covering it, so what a reader finds there is only ever `target`'s. Whatever the
	/// origin holds at `at` itself is hidden from the mounted handle.
	///
	/// Returns `Error::Stream(StreamError::Unauthorized)` unless this producer reaches all of
	/// `target`, none of it [excluded](Self::exclude) nor limited to
	/// [exact paths](Self::scope_exact), so a mount never widens a scope, and [`Error::Duplicate`] when
	/// `at` or `target` overlaps a mount point this producer already has, or `at`
	/// overlaps an existing target or its own: mounts never chain, in whatever order they are added,
	/// so a target is always read as the origin holds it. Mounts may share a target.
	/// [`Error::BoundsExceeded`] if either rooted path exceeds [`Path::MAX_PARTS`] or [`Path::MAX_BYTES`],
	/// and [`path::Error::Wildcard`] if `at` holds a `*`.
	pub fn mount(
		&self,
		at: impl TryInto<Path, Error: Into<Error>>,
		target: impl TryInto<Path, Error: Into<Error>>,
	) -> Result<Producer, Error> {
		self.mounted(at, target, false)
	}

	/// Returns a producer that reads the path `at` from `target` instead, and nothing beneath
	/// either.
	///
	/// As [`mount`](Self::mount), with the same validation and overlap rules, but only `at`
	/// itself resolves at `target` itself: a broadcast at `target/rest` is neither presented
	/// nor requestable as `at/rest`, and a request for `at/rest` fails with
	/// `Error::Stream(StreamError::Unauthorized)`. A claim covering `target` still serves `at`.
	/// Nothing is published or served at or beneath `at`. Returns
	/// `Error::Stream(StreamError::Unauthorized)` unless this producer reaches `target` itself.
	pub fn mount_exact(
		&self,
		at: impl TryInto<Path, Error: Into<Error>>,
		target: impl TryInto<Path, Error: Into<Error>>,
	) -> Result<Producer, Error> {
		self.mounted(at, target, true)
	}

	/// [`Self::mount`], or [`Self::mount_exact`] when `exact`.
	fn mounted(
		&self,
		at: impl TryInto<Path, Error: Into<Error>>,
		target: impl TryInto<Path, Error: Into<Error>>,
		exact: bool,
	) -> Result<Producer, Error> {
		let at = self.root.join(&path::convert(at)?)?;
		let target = self.root.join(&path::convert(target)?)?;
		if crate::path::wire_depth(&at) > Path::MAX_PARTS || crate::path::wire_depth(&target) > Path::MAX_PARTS {
			return Err(BoundsExceeded.into());
		}
		nameable(&at)?;
		let overlaps = |a: &Path, b: &Path| a.has_prefix(b) || b.has_prefix(a);
		// What the mount reads must all be reachable: the target itself for an exact mount, and
		// otherwise its whole subtree, so no excluded subtree at, above, or beneath it, and no
		// exact paths, which never reach a whole subtree.
		let reached = match exact {
			true => self.scope.permits(&target),
			false => {
				self.scope.allowed.matches(target.as_str())
					&& !self.scope.excluded.iter().any(|excluded| overlaps(&target, excluded))
					&& self.scope.exact.is_whole()
			}
		};
		if !reached {
			return Err(Error::Stream(crate::StreamError::Unauthorized));
		}
		// Symmetric, so the order mounts are added never changes which sets are accepted:
		// no mount point overlaps any mount's point or target, its own included.
		// Targets may overlap.
		if overlaps(&at, &target)
			|| self
				.scope
				.mounts
				.iter()
				.any(|mount| overlaps(&at, &mount.at) || overlaps(&target, &mount.at) || overlaps(&at, &mount.target))
		{
			return Err(Error::Duplicate);
		}
		let mounts = self
			.scope
			.mounts
			.iter()
			.cloned()
			.chain([Mount { at, target, exact }])
			.collect();
		Ok(Producer {
			scope: OriginScope {
				mounts,
				..self.scope.clone()
			},
			..self.clone()
		})
	}

	/// Cheap read handle over this origin's route table.
	///
	/// Use [`Consumer::announced`] to register interest and start receiving
	/// announcement events; the consumer itself does not allocate any channels.
	pub fn consume(&self) -> Consumer {
		// Untagged: a session tags the egress consumer separately via
		// `origin::Consumer::with_stats` (ingress and egress are distinct sides).
		Consumer::from_producer(self, stats::Session::default())
	}

	/// Returns the root that is automatically stripped from all paths.
	pub fn root(&self) -> &Path {
		&self.root
	}

	/// The prefixes this producer may publish under, relative to its root. With exact paths
	/// (see [`scope_exact`](Self::scope_exact)), these are the prefixes naming them, and only the
	/// paths themselves are reachable.
	pub fn allowed(&self) -> Prefixes {
		self.scope.relative(&self.root)
	}

	/// Where this producer's exact paths file a peer's claim at the absolute `path`, each place
	/// one that `covers` admits with how many segments beneath `path` it lies (see
	/// [`Exact::filed`]), or `None` when no exact path limits it. With `spread`, for a claim
	/// shown beneath the prefix it was made at, at every exact path at or beneath `path`.
	#[cfg_attr(not(feature = "async"), expect(dead_code, reason = "async-only"))]
	pub(crate) fn filed_exact(
		&self,
		path: &Path,
		spread: bool,
		covers: impl Fn(&Path) -> bool,
	) -> Option<Vec<(Path, u8)>> {
		(self.scope.exact).filed(path, spread, covers, |at| self.publishable(at))
	}

	/// Converts a relative path to an absolute path.
	pub fn absolute(&self, path: impl TryInto<Path, Error: Into<Error>>) -> Result<Path, Error> {
		Ok(self.root.join(&path::convert(path)?)?)
	}
}

/// What it takes to insert a route: the prefixes it covers and the origin table
/// to insert them into. Built by [`Producer::route`], [`Producer::claim`]
/// and the advertise-only test helper.
struct Announcing {
	hop: Hop,
	shared: kio::Shared<SendCell<OriginState>>,
	/// The absolute advertised prefix, which also keys the ingress announce counters.
	requested: Path,
	/// Where the route is filed in the table (see [`filed`]), each with how many segments
	/// beneath the advertised prefix it lies.
	prefixes: Vec<(Path, u8)>,
	/// The absolute subtrees the producer may not serve; see [`OriginScope::unserved`].
	unserved: Arc<[Path]>,
	/// The absolute prefixes beneath which the producer serves no hidden path.
	hidden: Arc<[Path]>,
	/// The exact paths the producer is limited to.
	exact: Exact,
	/// Whether, with exact paths, the claim is spread over every exact path it covers, as one made
	/// here is, so each filing serves only its own path.
	alone: bool,
	local: bool,
	/// The link the producer's routes arrive on.
	link: Link,
	/// The rank of that link; a broadcast published here is on none, so it ranks at the default.
	priority: Priority,
	stats: stats::Session,
}

impl Announcing {
	/// The requested prefix, filed where the scope lets it serve (see [`filed`]), refused
	/// when its subtree does not overlap the scope.
	fn new(producer: &Producer, prefix: impl TryInto<Path, Error: Into<Error>>, spread: bool) -> Result<Self, Error> {
		let requested = producer.root.join(&path::convert(prefix)?)?;
		publish_path(&requested)?;
		if !producer.scope.publishes(&requested) {
			return Err(Error::Stream(crate::StreamError::Unauthorized));
		}
		let scope = &producer.scope;
		let publishes = |prefix: &Path| scope.publishes(prefix);
		let covers = |path: &Path| scope.allowed.matches(path.as_str());
		let prefixes = (scope.exact.filed(&requested, spread, covers, publishes))
			.unwrap_or_else(|| filed(&scope.allowed, &requested, publishes));
		if prefixes.is_empty() {
			return Err(Error::Stream(crate::StreamError::Unauthorized));
		}
		Ok(Self {
			hop: Hop::from(producer.node),
			shared: producer.shared.clone(),
			requested,
			prefixes,
			unserved: producer.scope.unserved(),
			hidden: producer.scope.hidden.clone(),
			exact: producer.scope.exact.clone(),
			alone: spread,
			local: false,
			link: producer.link,
			priority: producer.priority,
			stats: producer.stats.clone(),
		})
	}

	/// Insert the route.
	fn announce(&self, route: RouteInfo, serving: Serving) -> Result<AnnounceProducer, Error> {
		debug_assert!(
			!route.hops.contains(&self.hop),
			"announce called with a looping hop chain",
		);

		let via = route.via;

		let mut shared = self.shared.lock();
		if shared.closed {
			return Err(Error::Closed);
		}

		// A handle that names no identity serves one of its own.
		let minted = route.identity.clone().unwrap_or_else(Identity::random);
		let mut entries = Vec::with_capacity(self.prefixes.len());
		for (prefix, below) in &self.prefixes {
			shared.reannounced(prefix, &route.hops);
			let id = shared.next_route;
			shared.next_route += 1;
			let stale = shared.withdrawn_through(prefix, &route.hops);
			shared.routes.insert(RouteEntry {
				id,
				since: id,
				identity: minted.clone(),
				epoch: route.epoch,
				prefix: prefix.clone(),
				below: *below,
				unserved: self.unserved.clone(),
				hidden: self.hidden.clone(),
				exact: self.exact.clone(),
				alone: !self.exact.is_whole() && self.alone,
				hops: route.hops.clone(),
				cost: route.cost,
				auth: route.auth.clone(),
				priority: self.priority,
				via,
				peer_node: route.peer_node,
				#[cfg(feature = "_relay")]
				registration: self.stats.observation.clone(),
				local: self.local,
				link: self.link,
				marked: route.marked,
				node: route.node,
				lane: Lane {
					above: route.lane.above.saturating_add(*below),
					..route.lane.clone()
				},
				draining: route.draining,
				available: route.available,
				server: serving.server.clone(),
				job: serving.job.clone(),
				source: serving.source.clone(),
				advertised: serving.advertised,
				stale,
				retired: false,
			});
			shared.sync_changed(prefix, Gone::End, Changed::Added(id));
			entries.push((prefix.clone(), id));
		}
		drop(shared);

		// Ingress announce guard: held while the route is advertised.
		let ingress = self.stats.ingress(&self.requested);
		let guard = serving.advertised.then(|| ingress.announce());

		Ok(AnnounceProducer {
			shared: self.shared.clone(),
			entries,
			ingress,
			guard: kio::Lock::new(guard),
		})
	}
}

/// What a route entry serves and whether cursors see it.
struct Serving {
	server: Option<kio::Shared<ServeState>>,
	job: Option<kio::Shared<ServeState>>,
	source: Option<broadcast::Consumer>,
	advertised: bool,
}

/// An exact route on an origin: one path, owning the broadcast published there.
///
/// On the publishing side ownership runs origin → route → broadcast → track → group →
/// frame. Created by [`Producer::route`], or by [`Request::route`] to answer a request
/// with the path's own route. A prefix served on demand is a [`Claim`] instead.
///
/// A route mints its identity when it is created and keeps it for its lifetime, across
/// [`withdraw`](Self::withdraw), [`announce`](Self::announce) and reconnects, since it
/// owns the same broadcast and its keys continue. A new run is a new route.
///
/// ```
/// # fn run(origin: moq_net::origin::Producer) -> Result<(), moq_net::Error> {
/// use moq_net::origin::RouteOptions;
///
/// // Fill the catalog before readers can find it.
/// let route = origin.route("live/alice", RouteOptions::hidden())?;
/// let _catalog = route.broadcast().create_track("catalog.json", None).ok_or(moq_net::Error::Duplicate)?;
/// route.announce()?; // visible now, same identity
/// route.set_cost(5)?; // re-prices in place
/// route.withdraw(); // hidden; announce() again continues the same stream
/// # Ok(())
/// # }
/// ```
///
/// Clones share one route. Dropping the last clone retracts it, and so does closing
/// its broadcast. The broadcast lives on for the subscriptions already on it for as
/// long as another of its producer handles does. The route keeps the origin's
/// [`Driver`] running, so a publisher can drop every [`Producer`] and keep serving.
#[derive(Clone)]
#[must_use = "dropping the last clone of a route retracts it"]
pub struct Route {
	// Declared first so the advertisement retracts before the broadcast handle drops.
	state: Arc<RouteState>,
	broadcast: broadcast::Producer,
}

/// A prefix route on an origin: a claim that every path beneath a prefix can be served,
/// answering each request as it arrives.
///
/// Created by [`Producer::claim`]. Requests arrive on [`Self::poll_requested`]; answer
/// each by serving a broadcast already held or by creating the path's own [`Route`].
///
/// Clones share one claim. Dropping the last clone retracts it and refuses the requests
/// still waiting. The claim keeps the origin's [`Driver`] running.
#[derive(Clone)]
#[must_use = "dropping the last clone of a claim retracts it"]
pub struct Claim {
	state: Arc<RouteState>,
	/// The queue requests arrive on.
	server: kio::Shared<ServeState>,
	/// Present for an application's claim, whose requests may create their own exact
	/// routes. A session-forwarded request can only serve its peer's broadcast.
	publisher: Option<Arc<Producer>>,
}

/// What a [`Route`] and a [`Claim`] share: the advertisement and how it is changed.
struct RouteState {
	/// The advertisement, retracted on drop.
	announcement: AnnounceProducer,
	control: kio::Lock<RouteControl>,
	/// Whether a session landed it for its peer, so dropping it means the session lost
	/// the route ([`RouteKind::Offline`]), not that its origin ended it.
	forwarded: bool,
	/// A route is lifecycle work: the origin's driver keeps running for as long as one
	/// lives, even once every producer handle is gone. `None` once [`Claim::disown`]ed.
	keepalive: std::sync::Mutex<Option<Keepalive>>,
}

/// What a route advertises when it announces, changed under one lock so concurrent
/// announces, withdrawals and re-prices land in order.
struct RouteControl {
	options: RouteOptions,
	/// The identity and epoch the route advertises.
	identity: (Identity, u64),
	/// The request a job's route releases when it first announces.
	request: Option<ListedClaim>,
}

impl RouteControl {
	fn new(options: RouteOptions, announcement: &AnnounceProducer, request: Option<ListedClaim>) -> Self {
		let identity = announcement.identity().expect("a route just inserted has its entries");
		Self {
			options,
			identity,
			request,
		}
	}

	/// What to advertise.
	fn info(&self) -> RouteInfo {
		let (identity, epoch) = &self.identity;
		RouteInfo {
			identity: Some(identity.clone()),
			epoch: *epoch,
			..self.options.info()
		}
	}
}

impl RouteState {
	/// The broadcast closed: retract the route for good and refuse a job's unanswered
	/// request.
	fn ended(&self) {
		// Retracted under the control lock, so an announce racing the close either lands
		// first or finds the entries gone, never advertises after it.
		let mut control = self.control.lock();
		let request = control.request.take();
		self.announcement.retract(Retract::Ended);
		drop(control);
		// Dropped outside every lock: refusing it wakes the requesters.
		drop(request);
	}
}

impl RouteState {
	/// See [`Route::identity`] and [`Claim::identity`].
	fn identity(&self) -> Identity {
		self.control.lock().identity.0.clone()
	}

	/// See [`Route::withdraw`] and [`Claim::withdraw`].
	fn withdraw(&self) {
		let _control = self.control.lock();
		self.announcement.withdraw();
	}

	/// See [`Route::is_announced`] and [`Claim::is_announced`].
	fn is_announced(&self) -> bool {
		self.announcement.route().is_some()
	}

	/// Apply `update` to the options, re-advertising a visible route in place. A failed
	/// change keeps the options as they were, so a closed route holds nothing it was given.
	fn change(&self, update: impl FnOnce(&mut RouteOptions)) -> Result<(), Error> {
		let mut control = self.control.lock();
		let previous = control.options.clone();
		update(&mut control.options);
		// One rollback for both failures: closed before the check, or between it and the update.
		let result = match self.announcement.is_live() {
			Ok(true) => self.announcement.update_if(control.info(), |_| true).map(drop),
			Ok(false) if control.options.cost != previous.cost => self.announcement.priced(control.options.cost),
			Ok(false) => Ok(()),
			Err(err) => Err(err),
		};
		if result.is_err() {
			control.options = previous;
		}
		result
	}
}

impl Route {
	/// The broadcast this route owns, to fill with tracks.
	pub fn broadcast(&self) -> &broadcast::Producer {
		&self.broadcast
	}

	/// The stream this route serves, minted when it was created unless
	/// [`RouteOptions::with_identity`] named one, and fixed for the route's life.
	pub fn identity(&self) -> Identity {
		self.state.identity()
	}

	/// Make the route visible, or keep it so. Idempotent.
	///
	/// Visible to local consumers before it returns. A job's route ([`Request::route`])
	/// also releases the requesters waiting on its path through the claim, which resolve
	/// it afresh: onto this route, under its own identity, unless pinned to the claim's.
	///
	/// Fails with [`Error::Closed`] once the route's broadcast closed or the origin's
	/// [`Driver`] was dropped, and with [`StreamError::Unroutable`](crate::StreamError::Unroutable), announcing nothing, when a
	/// job's request was released or its claim retracted meanwhile: that route can never
	/// announce. A job's route priced above its visible claim at the claim's own path (see
	/// [`Request::route`]) fails the same way, and its first announce can never be retried.
	pub fn announce(&self) -> Result<(), Error> {
		let mut control = self.state.control.lock();
		let info = control.info();
		let Some(request) = control.request.take() else {
			return self.state.announcement.update_if(info, |_| true).map(|_| ());
		};
		// Taken under the table lock that every release takes first, so the route lands
		// only for a request still pending and no release can slip in between.
		let admitted = self.state.announcement.update_if(info, |table| {
			// The claim's entries leave the table before its retraction releases the
			// request, so one gone from it no longer answers, even before that release.
			let home = table.routes.covering(&request.path).any(|entry| {
				entry
					.server
					.as_ref()
					.is_some_and(|server| server.is_clone(&request.home))
			});
			home && request.home.lock().take(&request.path, &request.producer).is_some()
		});
		if !matches!(admitted, Ok(true)) {
			// A failed answer can never announce. Retracted under the control lock, as
			// `ended` does, so a clone's racing announce finds the entries gone rather than
			// advertising through the ordinary branch now that the request is taken.
			self.state.announcement.retract(Retract::Ended);
			drop(control);
			drop(request);
			return Err(admitted.err().unwrap_or(Error::Stream(crate::StreamError::Unroutable)));
		}
		drop(control);
		// The claim's identity is not this route's, so the claim never answers with it: that
		// would hand its requesters another stream than the one they resolved. Released
		// instead, and outside every lock, since a front re-entering the table must not find
		// it held: an unpinned front no longer finds the claim winning the path, so it asks
		// this route, while one pinned to the claim's identity ends.
		if let Ok(mut pending) = request.producer.write() {
			pending
				.resolved
				.get_or_insert(Err(Error::Stream(crate::StreamError::Unroutable)));
		}
		Ok(())
	}

	/// Hide the route from everyone, local and remote alike, keeping its broadcast and
	/// identity: [`Self::announce`] brings the same stream back. Requests for the path
	/// fail with [`StreamError::Unroutable`](crate::StreamError::Unroutable) meanwhile, while tracks already in flight carry
	/// on to their own end. Idempotent.
	pub fn withdraw(&self) {
		self.state.withdraw()
	}

	/// Whether the route is visible.
	pub fn is_announced(&self) -> bool {
		self.state.is_announced()
	}

	/// Re-price the route: lower wins among routes covering the same prefix and anonymity.
	/// A visible route changes in place, as an update to its readers; a hidden one
	/// keeps the price for when it next announces.
	///
	/// Fails with [`Error::Closed`] once the route's broadcast closed or the origin's
	/// [`Driver`] was dropped, and with [`StreamError::Unroutable`](crate::StreamError::Unroutable), keeping the old price, when a
	/// job's route would cost more than its visible claim at the claim's own path (see
	/// [`Request::route`]).
	pub fn set_cost(&self, cost: impl Into<Cost>) -> Result<(), Error> {
		let cost = cost.into();
		self.state.change(|options| options.cost = cost)
	}

	/// Swap the credential the advertising request carries; see [`RouteOptions::with_auth`].
	/// `None` advertises under the session's scope.
	///
	/// Fails with [`Error::Closed`] once the route's broadcast closed or the origin's
	/// [`Driver`] was dropped.
	pub fn set_auth(&self, auth: Option<crate::auth::Credential>) -> Result<(), Error> {
		self.state.change(|options| options.auth = auth)
	}

	/// The route metadata as advertised, or `None` while hidden.
	#[cfg(test)]
	pub(crate) fn route(&self) -> Option<RouteInfo> {
		self.state.announcement.route()
	}

	/// Announce with `info` as given, identity included when it names one, as a
	/// session's update does: for tests that shape an exact route's metadata.
	#[cfg(all(test, feature = "async"))]
	pub(crate) fn announce_info(&self, mut info: RouteInfo) -> Result<(), Error> {
		let mut control = self.state.control.lock();
		match &info.identity {
			Some(identity) => {
				control.identity = (identity.clone(), info.epoch);
			}
			None => {
				info.identity = Some(control.identity.0.clone());
				info.epoch = control.identity.1;
			}
		}
		control.options.cost = info.cost;
		control.options.auth = info.auth.clone();
		self.state.announcement.update_if(info, |_| true).map(|_| ())
	}
}

impl Claim {
	/// The stream this claim serves, minted when it was created unless
	/// [`RouteOptions::with_identity`] named one. A session's claim follows its peer's.
	pub fn identity(&self) -> Identity {
		self.state.identity()
	}

	/// Make the claim visible, or keep it so. Idempotent. Visible to local consumers
	/// before it returns.
	///
	/// Fails with [`Error::Closed`] once the origin's [`Driver`] was dropped, and with
	/// [`StreamError::Unroutable`](crate::StreamError::Unroutable), staying hidden, when it would cost less than a visible job's
	/// route at the claim's own path (see [`Request::route`]).
	pub fn announce(&self) -> Result<(), Error> {
		let control = self.state.control.lock();
		self.state.announcement.update_if(control.info(), |_| true).map(|_| ())
	}

	/// Hide the claim from everyone, local and remote alike, keeping its identity:
	/// [`Self::announce`] brings it back. Requests beneath it fail with
	/// [`StreamError::Unroutable`](crate::StreamError::Unroutable) meanwhile. Idempotent.
	pub fn withdraw(&self) {
		self.state.withdraw()
	}

	/// Whether the claim is visible.
	pub fn is_announced(&self) -> bool {
		self.state.is_announced()
	}

	/// Re-price the claim: lower wins among routes covering the same prefix and anonymity.
	/// A visible claim changes in place, as an update to its readers; a hidden one
	/// keeps the price for when it next announces.
	///
	/// Fails with [`Error::Closed`] once the origin's [`Driver`] was dropped, and with
	/// [`StreamError::Unroutable`](crate::StreamError::Unroutable), keeping the old price, when the claim would cost less than a
	/// visible job's route at the claim's own path (see [`Request::route`]).
	pub fn set_cost(&self, cost: impl Into<Cost>) -> Result<(), Error> {
		let cost = cost.into();
		self.state.change(|options| options.cost = cost)
	}

	/// Swap the credential the advertising request carries; see [`RouteOptions::with_auth`].
	/// `None` advertises under the session's scope.
	///
	/// Fails with [`Error::Closed`] once the origin's [`Driver`] was dropped.
	pub fn set_auth(&self, auth: Option<crate::auth::Credential>) -> Result<(), Error> {
		self.state.change(|options| options.auth = auth)
	}

	/// The next path a consumer requests beneath this claim, as a [`Request`] to answer.
	///
	/// Takes `&self` so a handler can answer from one task while another re-prices the
	/// claim; concurrent callers each receive distinct requests. Returns `None` once the
	/// claim is retracted or the origin's [`Driver`] was dropped, so handler loops end.
	#[cfg_attr(feature = "async", kio::wrapper)]
	pub fn poll_requested(&self, waiter: &kio::Waiter) -> Poll<Option<Request>> {
		loop {
			let mut state = ready!(self.server.poll(waiter, |state| {
				if state.closed || state.requests.has_queued() {
					Poll::Ready(())
				} else {
					Poll::Pending
				}
			}));

			// The teardown already drained the queue, so there is nothing left to pop.
			if state.closed {
				return Poll::Ready(None);
			}

			let path = state.requests.pop().expect("predicate guaranteed a request");
			// The popped request stays pending, so a repeat request in the window between
			// hand-off and answer coalesces onto it instead of re-invoking the handler. The
			// producer is a shared clone; answering or dropping the `Request` removes the
			// entry. This mirrors how `poll_requested_track` keeps a served track
			// discoverable via the weak cache across the same window.
			let producer = state.requests.get(&path).expect("popped key must be pending").clone();
			drop(state);
			let request = ListedClaim {
				path,
				producer,
				home: self.server.clone(),
				publisher: self.publisher.clone(),
			};
			let request = Request(request);
			if self.publisher.is_some() && self.publishes(request.path()) {
				// Only a request pinned to this claim's identity reaches it while a broadcast
				// this origin publishes wins the path, such as the job answering it: that
				// stream is not the claim's, so the claim refuses rather than start another.
				request.reject(Error::Stream(crate::StreamError::Unroutable));
				continue;
			}
			return Poll::Ready(Some(request));
		}
	}

	/// Whether a broadcast this origin publishes under another identity wins `path`. Read
	/// without the queue's lock, which the table's is never taken under.
	fn publishes(&self, path: &Path) -> bool {
		let identity = self.state.identity();
		publishes(&self.state.announcement.shared.read(), path, &identity)
	}

	/// The claim metadata as advertised, or `None` while hidden.
	#[cfg(test)]
	pub(crate) fn route(&self) -> Option<RouteInfo> {
		self.state.announcement.route()
	}

	/// The queue the claim's requests arrive on, for tests that inspect it.
	#[cfg(test)]
	fn server(&self) -> &kio::Shared<ServeState> {
		&self.server
	}

	/// Replace a forwarded claim's metadata in place, taken as given.
	///
	/// A claim naming no [`RouteInfo::identity`], or the same one, re-prices: consumers
	/// observe an update and every handle survives. Another identity is another stream:
	/// consumers see a restart, and a re-request never joins what was resolved under the
	/// old one. Requests still waiting on this handle carry over: the handler is asked
	/// again under the new identity, and its answer to a request asked before the change
	/// is dropped, never served under the new one. A request pinned to the old identity
	/// is refused with [`StreamError::Unroutable`]. The answers already served are forgotten,
	/// so the next request for one of those paths asks the handler again too. The
	/// broadcasts it served keep running for the subscriptions already on them.
	///
	/// Fails with [`Error::Closed`] once the origin's [`Driver`] has been dropped.
	#[cfg(any(feature = "async", test))]
	pub(crate) fn update(&self, info: RouteInfo) -> Result<(), Error> {
		let mut control = self.state.control.lock();
		if let Some(identity) = &info.identity {
			control.identity = (identity.clone(), info.epoch);
		}
		control.options.cost = info.cost;
		control.options.auth = info.auth.clone();
		self.state.announcement.update(info)
	}

	/// Retire an explicit peer withdrawal, hiding derived paths only once its
	/// last live advertisement at the prefix is gone. Readers see it end. A lost
	/// session just drops, and readers see it go offline.
	#[cfg_attr(not(any(feature = "async", test)), expect(dead_code, reason = "async-only"))]
	pub(crate) fn withdrawn(self) {
		self.state.announcement.retract(Retract::Withdrawn);
	}

	/// The route layer let go of the claim this follows: every copy of it the table holds,
	/// each of the same identity and [`Lane::lifecycle`] from any claimant at any epoch, goes with this one
	/// under one lock, rather than readers seeing the rest in turn as their sessions
	/// retract them. They end with `ended`, else go offline.
	#[cfg_attr(not(any(feature = "async", test)), expect(dead_code, reason = "async-only"))]
	pub(crate) fn retire(self, ended: bool) {
		self.state.announcement.retract(Retract::Retired { ended });
	}

	/// Retire a route its announcer ended without a hop chain to stale, such as a
	/// moq-transport PUBLISH_NAMESPACE_DONE: readers see it end, not go offline.
	#[cfg_attr(not(feature = "async"), expect(dead_code, reason = "async-only"))]
	pub(crate) fn ended(self) {
		self.state.announcement.retract(Retract::Ended);
	}
}

impl Drop for RouteState {
	fn drop(&mut self) {
		// Retract before a job's unanswered request drops, so its requesters are refused
		// rather than asked again through this route.
		self.announcement.retract(match self.forwarded {
			true => Retract::Lost,
			false => Retract::Ended,
		});
	}
}

/// Why an advertisement leaves the table.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Retract {
	/// The session it arrived on lost it: readers see it go offline.
	Lost,
	/// Its announcer ended it: readers see it end.
	Ended,
	/// A peer withdrew it, which also stales the routes derived through that peer.
	Withdrawn,
	/// The route layer let go of the claim it follows: see [`Claim::retire`]. Ended, it
	/// stales as [`Self::Withdrawn`] does.
	Retired { ended: bool },
}

/// The write half of an advertisement: a live claim that paths under a prefix can be
/// served.
///
/// Held by a [`Route`]; dropping it retracts the route, which [`Routes`]s
/// observe and sessions withdraw from their peers.
#[must_use = "dropping an announcement retracts the route"]
pub(crate) struct AnnounceProducer {
	shared: kio::Shared<SendCell<OriginState>>,
	/// The table entries this advertisement created, by prefix and id. A prefix
	/// remains unchanged; scopes only filter its visibility and requests.
	entries: Vec<(Path, u64)>,
	/// The ingress counters an advertised interval's announce guard comes from.
	ingress: stats::Scope,
	/// Ingress announce stats guard, held only while the entries are advertised.
	guard: kio::Lock<Option<stats::Announce>>,
}

impl AnnounceProducer {
	/// Replace the route in place, identity included when it names one; see
	/// [`Claim::update`].
	///
	/// The prefix is fixed at announce time and a [`RouteInfo`] cannot name one: to
	/// move an advertisement, drop this and announce again. Fails with
	/// [`Error::Closed`] once the origin's [`Driver`] has been dropped.
	#[cfg(any(feature = "async", test))]
	pub fn update(&self, route: RouteInfo) -> Result<(), Error> {
		self.update_if(route, |_| true).map(|_| ())
	}

	/// [`Self::update`] once `admit` agrees, returning whether it did. `admit` runs
	/// under the table lock, so nothing ordered after that lock (a release, a
	/// retraction, the teardown) can change its answer before the route lands.
	fn update_if(&self, route: RouteInfo, admit: impl FnOnce(&OriginState) -> bool) -> Result<bool, Error> {
		let mut shared = self.shared.lock();
		if shared.closed {
			return Err(Error::Closed);
		}
		if !self
			.entries
			.iter()
			.all(|(prefix, id)| shared.routes.entry(prefix, *id).is_some())
		{
			return Err(Error::Closed);
		}
		if self.inverts(&shared, route.cost) {
			return Err(Error::Stream(crate::StreamError::Unroutable));
		}
		if !admit(&shared) {
			return Ok(false);
		}
		// The requests an identity change released, refused once the table lock is gone: the
		// refusal wakes their fronts, which read the table.
		let mut released = Vec::new();
		for (prefix, id) in &self.entries {
			shared.reannounced(prefix, &route.hops);
			let stale = shared.withdrawn_through(prefix, &route.hops);
			let stamp = shared.next_route;
			shared.next_route += 1;
			// Each entry keeps its advertised prefix; only the metadata moves.
			let edited = shared.routes.edit(prefix, *id, |entry| {
				let held = (
					entry.live(),
					entry.specificity(),
					route_rank(entry),
					entry.identity.clone(),
					entry.epoch,
				);
				if let Some(identity) = &route.identity {
					// Another stream: what its server was asked, or answered, for the old one is
					// not its own. Under the table lock, so no front sees the new identity while
					// an old answer can still land. A higher epoch of the same one continues it.
					if *identity != entry.identity
						&& let Some(server) = &entry.server
					{
						released.extend(server.lock().renew());
					}
					entry.identity = identity.clone();
					entry.epoch = route.epoch;
				}
				entry.hops = route.hops.clone();
				entry.stale = stale;
				entry.cost = route.cost;
				entry.auth = route.auth.clone();
				entry.via = route.via;
				entry.peer_node = route.peer_node;
				entry.node = route.node;
				entry.lane = Lane {
					above: route.lane.above.saturating_add(entry.below),
					..route.lane.clone()
				};
				entry.draining = route.draining;
				entry.available = route.available;
				entry.marked = route.marked;
				entry.advertised = true;
				if held
					!= (
						true,
						entry.specificity(),
						route_rank(entry),
						entry.identity.clone(),
						entry.epoch,
					) {
					entry.since = stamp;
				}
			});
			if edited.is_none() {
				return Err(Error::Closed);
			}
			shared.sync_route(prefix, Gone::End);
			shared.prune_withdrawn(prefix);
		}
		// Under the table lock, as withdrawing and retracting clear it, so a racing one
		// never leaves the guard held for entries no longer advertised.
		self.guard.lock().get_or_insert_with(|| self.ingress.announce());
		drop(shared);
		for producer in released {
			if let Ok(mut request) = producer.write() {
				request
					.resolved
					.get_or_insert(Err(Error::Stream(crate::StreamError::Unroutable)));
			}
		}
		Ok(true)
	}

	/// Whether advertising `cost` would price a job's route above its claim at the claim's
	/// own path, or the claim below one of its live jobs there. Both rank in one tier, where
	/// cost comes before a broadcast published here, so the claim would keep winning the path
	/// its job answers and ask its handler for another job, on this origin and at every relay.
	/// A job beneath a broader claim is more specific and wins whatever it costs.
	fn inverts(&self, table: &OriginState, cost: Cost) -> bool {
		self.entries.iter().any(|(prefix, id)| {
			let Some(entry) = table.routes.entry(prefix, *id) else {
				return false;
			};
			let depth = prefix.parts().count();
			// Only a handler's job and its claim invert, so a prefix without one is skipped
			// whatever else it holds.
			let Some(node) = table.routes.node(prefix).filter(|node| node.jobs > 0) else {
				return false;
			};
			let mut at = node.iter().filter(|other| other.id != *id && other.live());
			match (&entry.job, &entry.server) {
				(Some(claim), _) => at.any(|other| {
					other.server.as_ref().is_some_and(|server| server.is_clone(claim))
						&& other.specificity() == depth
						&& cost > other.cost
				}),
				(None, Some(server)) if entry.specificity() == depth => {
					at.any(|other| other.job.as_ref().is_some_and(|claim| claim.is_clone(server)) && other.cost > cost)
				}
				_ => false,
			}
		})
	}

	/// Refuse `cost` with [`StreamError::Unroutable`] where it [inverts](Self::inverts) a job and its
	/// claim, for a hidden route that keeps the price until it next announces, which checks again.
	fn priced(&self, cost: Cost) -> Result<(), Error> {
		let shared = self.shared.lock();
		if shared.closed {
			return Err(Error::Closed);
		}
		match self.inverts(&shared, cost) {
			true => Err(Error::Stream(crate::StreamError::Unroutable)),
			false => Ok(()),
		}
	}

	/// The identity and epoch the entries carry, or `None` once they are gone.
	fn identity(&self) -> Option<(Identity, u64)> {
		let shared = self.shared.lock();
		let (prefix, id) = self.entries.first()?;
		let entry = shared.routes.entry(prefix, *id)?;
		Some((entry.identity.clone(), entry.epoch))
	}

	/// Whether the entries are advertised, or [`Error::Closed`] once they are gone.
	fn is_live(&self) -> Result<bool, Error> {
		let shared = self.shared.lock();
		if shared.closed {
			return Err(Error::Closed);
		}
		let mut advertised = false;
		for (prefix, id) in &self.entries {
			advertised |= shared.routes.entry(prefix, *id).ok_or(Error::Closed)?.advertised;
		}
		Ok(advertised)
	}

	/// The route as last given, while advertised: every entry carries the same one.
	pub(crate) fn route(&self) -> Option<RouteInfo> {
		let shared = self.shared.lock();
		let (prefix, id) = self.entries.first()?;
		let entry = shared.routes.entry(prefix, *id).filter(|entry| entry.advertised)?;
		Some(RouteInfo {
			identity: Some(entry.identity.clone()),
			epoch: entry.epoch,
			hops: entry.hops.clone(),
			cost: entry.cost,
			auth: entry.auth.clone(),
			via: entry.via,
			peer_node: entry.peer_node,
			node: entry.node,
			lane: Lane {
				above: entry.lane.above.saturating_sub(entry.below),
				..entry.lane.clone()
			},
			draining: entry.draining,
			available: entry.available,
			marked: entry.marked,
		})
	}

	/// Hide the entries from everyone, local and remote alike: cursors see a
	/// retraction and requests stop resolving through them. The entries stay,
	/// so announcing again restores the same route. What [`Route::withdraw`] does.
	///
	/// A prefix route's pending requests, queued or handed to a handler, are released
	/// under the table lock, so an answer prepared for one, such as a hidden job route,
	/// can no longer land once the route is withdrawn.
	fn withdraw(&self) {
		let mut shared = self.shared.lock();
		let guard = self.guard.lock().take();
		let mut released = Vec::new();
		for (prefix, id) in &self.entries {
			let withdrawn = shared.routes.edit(prefix, *id, |entry| {
				if !entry.advertised {
					return false;
				}
				entry.advertised = false;
				if let Some(server) = &entry.server {
					released.extend(server.lock().renew());
				}
				true
			});
			if withdrawn == Some(true) {
				shared.sync_route(prefix, Gone::End);
			}
		}
		drop(shared);
		drop(guard);
		// Refused once the table lock is gone: the refusal wakes their fronts, which read
		// the table.
		for producer in released {
			if let Ok(mut request) = producer.write() {
				request
					.resolved
					.get_or_insert(Err(Error::Stream(crate::StreamError::Unroutable)));
			}
		}
	}

	/// Retract the route now: remove its table entries and reject anything still
	/// waiting on its queue. Idempotent, and what dropping the advertisement does.
	fn retract(&self, how: Retract) {
		let mut shared = self.shared.lock();
		let guard = self.guard.lock().take();
		let mut servers = Vec::new();
		for (prefix, id) in &self.entries {
			let Some(entry) = shared.routes.remove(prefix, *id) else {
				continue;
			};
			servers.extend(entry.server.clone());
			// Retiring copies changes what other routes show, so every cursor looks again.
			let retired = matches!(how, Retract::Retired { .. }) && shared.retire_copies(&entry);
			// A peer remains reachable while any of its sessions advertises this
			// prefix. Remove this session's route before testing the remaining
			// claims, under the same lock, so overlapping withdrawals cannot
			// invalidate a newer advertisement or miss the last withdrawal. A live copy
			// of the same lite-07 claim, such as one a later showing serves over another
			// chain, says its claimant still advertises it too. Retired, the route layer
			// already let go of every copy of this showing, so a live copy left from
			// another claimant whose chain passes through the peer is a later showing it
			// still serves there.
			let same_claim = |other: &RouteEntry, peer: &Hop| {
				let claimant = other.node == entry.node
					|| (matches!(how, Retract::Retired { .. }) && other.node.is_some() && other.hops.contains(peer));
				entry.node.is_some() && claimant && other.identity == entry.identity
			};
			if matches!(how, Retract::Withdrawn | Retract::Retired { ended: true })
				&& let Some(&peer) = entry.hops.iter().last()
				&& peer != Hop::UNKNOWN
				&& !shared.routes.node(prefix).is_some_and(|node| {
					node.sent_by(&peer)
						|| node
							.of(&entry.identity)
							.any(|other| other.live() && same_claim(other, &peer))
				}) {
				shared.withdrawn.entry(prefix.clone()).or_default().insert(peer);
				shared.restale(prefix, peer);
			}
			let gone = match how {
				Retract::Lost | Retract::Retired { ended: false } => Gone::Offline,
				Retract::Ended | Retract::Withdrawn | Retract::Retired { ended: true } => Gone::End,
			};
			let changed = match retired {
				true => Changed::Any,
				false => Changed::Removed(&entry),
			};
			shared.sync_changed(&entry.prefix, gone, changed);
			shared.prune_withdrawn(&entry.prefix);
		}
		drop(shared);
		drop(guard);
		// Reject anything still waiting on this route's server; a request already
		// handed to the handler resolves through its own `Request`. Closing wakes
		// the server's waiters, so it runs after the table unlocks; the entries
		// already left it, so nothing new routes here meanwhile, and a job route
		// answering one of them finds its prefix route gone (see [`Route::announce`]).
		for server in servers {
			let released = {
				let mut server = server.lock();
				server.closed = true;
				server.requests.drain_all()
			};
			for producer in released {
				if let Ok(mut request) = producer.write() {
					request
						.resolved
						.get_or_insert(Err(Error::Stream(crate::StreamError::Unroutable)));
				}
			}
		}
	}
}

impl Drop for AnnounceProducer {
	fn drop(&mut self) {
		self.retract(Retract::Ended);
	}
}

/// Feeds a route layer node the routes this node serves itself, best per prefix,
/// for as long as the origin lives.
struct OwnClaims {
	routes: Routes,
	/// The same routes, less those learned on an upstream link.
	downstream: Routes,
	/// The same routes, less those that entered from a cluster peer or upstream: the
	/// local view ([`Consumer::local`]).
	here: Routes,
	/// The claim fed at each prefix: its identity, and whether another node announced it.
	best: HashMap<Path, (Identity, crate::route::node::Claim, bool)>,
	/// The identity at each prefix that a route not learned upstream serves.
	unmarked: HashMap<Path, Identity>,
	/// The identity at each prefix that a route in the local view serves.
	entered: HashMap<Path, Identity>,
	/// Claims that left since the last feed, told after it: a successor at the same
	/// prefix must reach the node first, or a peer reading the two apart sees an end.
	gone: BTreeMap<crate::route::node::Broadcast, crate::route::node::Change>,
	/// Whether the origin forwards. One that does not tells no peer a claim it learned.
	proxy: bool,
	node: crate::route::Node,
}

/// The driver's task feeding [`OwnClaims`], which [`Consumer::route_node`] also catches up.
/// It ends once nothing owns the origin, after feeding the withdrawals still queued: its
/// cursors end only in the driver's teardown, which waits for this task.
struct FeedOwnClaims {
	claims: Arc<std::sync::Mutex<OwnClaims>>,
	origin: TasksWeak,
}

impl kio::Task for FeedOwnClaims {
	type Output = ();

	fn poll(&mut self, waiter: &kio::Waiter) -> Poll<()> {
		// Wakes wait for the feeder's lock, which drops before the hold; see
		// `Consumer::route_node`.
		let _hold = kio::hold();
		let mut claims = lock_own(&self.claims);
		if self.origin.poll_orphaned(waiter).is_ready() {
			claims.catch_up();
			return Poll::Ready(());
		}
		claims.poll(waiter)
	}
}

/// The driver's task firing the route node's timers on the origin's clock: a claim no
/// route reaches going offline. It ends once nothing owns the origin, letting go of what
/// closed sessions left behind, since no timer would take it offline after.
struct RouteTimer {
	node: crate::route::Node,
	deadline: crate::clock::Deadline,
	origin: TasksWeak,
}

impl kio::Task for RouteTimer {
	type Output = ();

	fn poll(&mut self, waiter: &kio::Waiter) -> Poll<()> {
		if self.origin.poll_orphaned(waiter).is_ready() {
			self.node.release_orphans();
			return Poll::Ready(());
		}
		loop {
			if let Poll::Ready(at) = self.node.poll_deadline(self.deadline.deadline(), waiter) {
				self.deadline.set(at);
				continue;
			}
			ready!(self.deadline.poll(waiter));
			// Firing moves the deadline past now, which the next pass arms.
			self.node.timeout();
			if self.node.poll_deadline(self.deadline.deadline(), waiter).is_pending() {
				// It stayed put: wait for it to move rather than fire it again.
				return Poll::Pending;
			}
		}
	}
}

fn lock_own(own: &std::sync::Mutex<OwnClaims>) -> std::sync::MutexGuard<'_, OwnClaims> {
	own.lock().unwrap_or_else(|poison| poison.into_inner())
}

impl OwnClaims {
	fn poll(&mut self, waiter: &kio::Waiter) -> Poll<()> {
		match self.drain(|cursor| cursor.poll_next_with_lost(waiter)) {
			true => Poll::Pending,
			false => Poll::Ready(()),
		}
	}
}

impl OwnClaims {
	/// Feed the node every change the table already holds, so a stream registered next
	/// sees them without waiting for the driver.
	fn catch_up(&mut self) {
		// `try_next` cannot tell a closed cursor from an idle one; the driver's poll sees it.
		self.drain(|cursor| {
			cursor
				.try_next_with_lost()
				.map_or(Poll::Pending, |event| Poll::Ready(Some(event)))
		});
	}

	/// Read every cursor with `next` until none progresses, then feed what changed. False
	/// once a cursor has closed.
	fn drain(&mut self, mut next: impl FnMut(&mut Routes) -> Poll<Option<(RouteEvent, bool)>>) -> bool {
		let mut changed = Vec::new();
		let mut open = true;
		// One change to the table reaches every cursor, so none is read without the others:
		// a claim fed between them would be filed as one that crossed a marked link or
		// entered elsewhere, or as one that did not, for no longer than that, and a peer
		// shown the difference sees the claim lost. A change landing mid-pass (the table is
		// not under this lock) reaches the cursors already read only on the next pass.
		loop {
			let mut progressed = false;
			while open && let Poll::Ready(event) = next(&mut self.downstream) {
				match event {
					Some((event, _)) => changed.push(serving(&mut self.unmarked, event)),
					None => open = false,
				}
				progressed = true;
			}
			while open && let Poll::Ready(event) = next(&mut self.here) {
				match event {
					Some((event, _)) => changed.push(serving(&mut self.entered, event)),
					None => open = false,
				}
				progressed = true;
			}
			while open && let Poll::Ready(event) = next(&mut self.routes) {
				match event {
					Some((event, lost)) => changed.extend(self.apply(event, lost)),
					None => open = false,
				}
				progressed = true;
			}
			if !open || !progressed {
				break;
			}
		}
		self.feed(changed);
		open
	}

	/// The best route at a prefix changed: the prefix whose claim is to be fed again, if
	/// one is left there.
	fn apply(&mut self, event: RouteEvent, lost: bool) -> Option<Path> {
		use crate::route::node::{Attr, Change, Claim};
		let announce = match event {
			RouteEvent {
				kind: RouteKind::Start | RouteKind::Update | RouteKind::Restart,
				announce,
			} => announce,
			RouteEvent { kind, announce } => {
				if let Some((identity, ..)) = self.best.remove(&announce.prefix) {
					let change = match kind {
						RouteKind::End => Change::Ended,
						_ => Change::Lost,
					};
					self.gone.insert((announce.prefix, identity), change);
				}
				return None;
			}
		};
		let route = announce.route;
		let identity = route.identity?;
		// Only a route published here has crossed no node.
		let learned = !route.hops.is_empty();
		let claim = Claim {
			item: Attr {
				epoch: route.epoch,
				// Filed at a grant prefix beneath the prefix it claims, it is shown no higher.
				above: route.lane.above.into(),
			},
			cost: route.cost.value(),
			// A publisher's own claim carries the highest priority; a learned one the lowest
			// of a link on its way here, which the ranked cursor delivers.
			priority: match learned {
				true => route.lane.priority.unwrap_or_default(),
				false => i8::MAX,
			},
			draining: route.draining,
			unavailable: false,
			// Kept, so the claim that crossed into lite-07 here is still recognized
			// wherever it leaves for lite-06 again. A hop that names nobody says nothing.
			chain: route
				.hops
				.iter()
				.filter_map(|hop| crate::NodeId::new(hop.id()))
				.collect(),
			marked: false,
		};
		let was = self
			.best
			.insert(announce.prefix.clone(), (identity.clone(), claim, learned));
		// Another identity took the prefix: the one it served before is gone.
		// Preserve explicit ends (`Change::Ended`) when the old publisher withdrew, and
		// send `Change::Lost` when the old identity went offline (including dominance
		// suppression) so it never poisons `withdrawn` holds on failover.
		if let Some((was, ..)) = was.filter(|(was, ..)| *was != identity) {
			let change = match lost {
				true => Change::Lost,
				false => Change::Ended,
			};
			self.gone.insert((announce.prefix.clone(), was), change);
		}
		Some(announce.prefix)
	}

	/// Feed the node the claim at each of `prefixes`, marked unless a route not learned
	/// upstream serves the same identity there, and unless this origin forwards what it
	/// learned, and remote unless a route in the local view serves it. Then end the claims
	/// that left, less any that came back since.
	fn feed(&mut self, mut prefixes: Vec<Path>) {
		prefixes.sort();
		prefixes.dedup();
		let mut batch = Vec::with_capacity(prefixes.len() + self.gone.len());
		for prefix in prefixes {
			let Some((identity, claim, learned)) = self.best.get(&prefix) else {
				continue;
			};
			let filing = crate::route::node::Filing {
				marked: (*learned && !self.proxy) || self.unmarked.get(&prefix) != Some(identity),
				remote: self.entered.get(&prefix) != Some(identity),
			};
			let change = crate::route::node::Change::Live(claim.clone());
			batch.push((filing, (prefix, identity.clone()), change));
		}
		for ((prefix, identity), change) in std::mem::take(&mut self.gone) {
			if self.best.get(&prefix).is_some_and(|(best, ..)| *best == identity) {
				continue;
			}
			batch.push((Default::default(), (prefix, identity), change));
		}
		if !batch.is_empty() {
			self.node.own_batch(batch);
		}
	}
}

/// A narrower view of [`OwnClaims::routes`] changed at a prefix, which is returned: record
/// in `identities` what it serves there, which decides how the claim there is filed.
fn serving(identities: &mut HashMap<Path, Identity>, event: RouteEvent) -> Path {
	match event {
		RouteEvent {
			kind: RouteKind::End | RouteKind::Offline,
			announce,
		} => {
			identities.remove(&announce.prefix);
			announce.prefix
		}
		RouteEvent {
			kind: RouteKind::Start | RouteKind::Update | RouteKind::Restart,
			announce,
		} => {
			if let Some(identity) = announce.route.identity {
				identities.insert(announce.prefix.clone(), identity);
			}
			announce.prefix
		}
	}
}

/// Drives origin lifecycle work and cache expiration with caller-supplied time.
///
/// Returned by [`Producer::new`]. Poll on external activity or at the deadline
/// it returns, supplying nondecreasing instants. RouteInfo changes, track serving, linger,
/// failover, and teardown run here; the route table and announce cursors update
/// synchronously when a route is announced or retracted.
///
/// It holds no [`Producer`] clone, so it never keeps the origin alive. It
/// finishes once every owner is gone: each [`Producer`] clone and [`Route`]. Read handles ([`Consumer`], [`Routes`])
/// are not owners. Dropping it aborts active fronts, rejects pending requests,
/// ends announcements, and makes subsequent producer mutations fail with
/// [`Error::Closed`].
/// `moq_tokio::origin::spawn` handles construction and driving for Tokio callers.
#[must_use = "poll the driver or the origin makes no progress"]
pub struct Driver {
	state: DriverState,
	// Shared by this origin's lifecycle tasks; advanced only when polled.
	timers: Deadlines,
	// The cache pool this origin's groups charge into, swept on a wall-clock
	// cadence so its idle window binds a track whose publisher stopped writing, and
	// collected at its reads' wall-clock deadlines.
	pool: cache::Pool,
}

/// Lifecycle work and the state it tears down.
struct DriverState {
	/// The front drivers: producers submit, this polls.
	set: TaskSet,
	/// The route table, announce cursors, and the remotely-served fronts, for
	/// ending everything on drop.
	shared: kio::Shared<SendCell<OriginState>>,
	/// Cached completion so a poll after `Ready` doesn't re-poll the drained set.
	done: bool,
}

/// Read-only access to the relay's route table. Holds no producer or discovery interest.
#[cfg(feature = "_relay")]
#[derive(Clone)]
pub struct Inspection(kio::Shared<SendCell<OriginState>>);

/// One live advertisement and its local attribution, never its credential.
#[cfg(feature = "_relay")]
#[derive(Clone, Debug)]
#[non_exhaustive]
pub struct Provenance {
	/// Entry key in this origin.
	pub id: u64,
	/// Absolute advertised prefix.
	pub prefix: Path,
	/// Advertised stream.
	pub identity: Identity,
	/// Stream and epoch.
	pub incarnation: Incarnation,
	/// How this route entered the origin.
	pub link: Link,
	/// The local node id assigned to the announcing session, including a client.
	pub session: Option<crate::NodeId>,
	/// The registration of the announcing session, if observed by a relay.
	pub registration: Option<u64>,
	/// Whether the advertiser reports a reachable source.
	pub available: bool,
}

#[cfg(feature = "_relay")]
impl Inspection {
	// A fresh handle per accepted connection, shared by its two origin directions and
	// the session. Announcements can precede the embedder registering supervision.
	#[cfg(feature = "async")]
	pub(crate) fn connection(
		publish: Option<&Consumer>,
		subscribe: Option<&Producer>,
	) -> Option<Arc<stats::Observation>> {
		let changes = publish
			.and_then(|origin| origin.shared.read().changes.clone())
			.or_else(|| subscribe.and_then(|origin| origin.shared.read().changes.clone()))?;
		Some(Arc::new(stats::Observation::new(changes)))
	}

	/// Enable invalidations for every route change, including standby changes.
	pub fn changes(&self) -> stats::Changes {
		let mut shared = self.0.lock();
		let changes = shared.changes.get_or_insert_with(stats::Changes::new).clone();
		if shared.closed {
			changes.close();
		}
		changes
	}

	/// Copy the inventory in one traversal. Ranking needs a concrete request path.
	pub fn inventory(&self) -> Vec<Provenance> {
		self.inventory_prefix(&Path::empty())
	}

	/// Live advertisements filed at, above or below an absolute prefix, without ranking.
	pub fn inventory_prefix(&self, prefix: &Path) -> Vec<Provenance> {
		let shared = self.0.read();
		let mut out = Vec::new();
		if !shared.closed {
			let (above, subtree) = shared.routes.split(prefix);
			let mut collect = |node: &RouteNode| {
				out.extend(node.entries.iter().filter(|entry| entry.live()).map(Provenance::from));
			};
			above.into_iter().for_each(&mut collect);
			if let Some(node) = subtree {
				node.walk(&mut collect);
			}
		}
		out
	}

	/// Selected entry id and all live advertisements serving this absolute path.
	pub fn routes(&self, path: &Path) -> (Option<u64>, Vec<Provenance>) {
		let shared = self.0.read();
		if shared.closed {
			return (None, Vec::new());
		}
		let routes = &shared.routes;
		let selected = routes
			.best_route(path, Horizon::default(), &HashSet::new(), |_| true)
			.map(|best| best.id);
		let entries = routes
			.covering(path)
			.filter(|entry| entry.live() && entry.authorizes(path) && entry.serves(path))
			.map(Provenance::from)
			.collect();
		(selected, entries)
	}
}

#[cfg(feature = "_relay")]
impl From<&RouteEntry> for Provenance {
	fn from(entry: &RouteEntry) -> Self {
		Self {
			id: entry.id,
			prefix: entry.prefix.clone(),
			identity: entry.identity.clone(),
			incarnation: Incarnation(entry.identity.clone(), entry.epoch),
			link: entry.link,
			session: entry.peer_node,
			registration: entry
				.registration
				.as_ref()
				.and_then(|observation| observation.id.get().copied()),
			available: entry.available,
		}
	}
}

impl Driver {
	/// Inspect this origin without holding it open.
	#[cfg(feature = "_relay")]
	pub fn inspection(&self) -> Inspection {
		Inspection(self.state.shared.clone())
	}

	/// Process ready origin work using caller-supplied monotonic time.
	///
	/// See [`crate::clock::Driver`] for the contract. Finishes with
	/// [`Error::Closed`] once every owner (a [`Producer`] clone or [`Route`]) has dropped and the remaining lifecycle work
	/// has drained.
	pub fn poll(&mut self, now: Instant, waiter: &kio::Waiter) -> Result<Option<Instant>, Error> {
		waiter.batch(|| {
			self.timers.advance(now);
			let result = self.state.poll(waiter);
			let gc = self.pool.poll(now, waiter);
			if result.is_ready() {
				return Err(Error::Closed);
			}
			Ok(self.timers.park(waiter).into_iter().chain(gc).min())
		})
	}
}

impl crate::clock::Driver for Driver {
	fn poll(&mut self, now: Instant, waiter: &kio::Waiter) -> Result<Option<Instant>, Error> {
		self.poll(now, waiter)
	}
}

/// What an origin holds on behalf of its sessions and readers, for the session fuzz target's
/// leak check.
#[cfg(all(feature = "async", any(test, feature = "_fuzz")))]
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct Footprint {
	tasks: usize,
	routes: usize,
	cursors: usize,
	listeners: usize,
	withdrawn: usize,
}

#[cfg(all(feature = "async", any(test, feature = "_fuzz")))]
impl Driver {
	/// Count what this origin holds; see [`Footprint`].
	pub(crate) fn footprint(&self) -> Footprint {
		let shared = self.state.shared.lock();
		Footprint {
			tasks: self.state.set.len(),
			routes: shared.routes.entries().count(),
			cursors: shared.cursors.len(),
			listeners: shared.listeners.len(),
			withdrawn: shared.withdrawn.len(),
		}
	}
}

impl DriverState {
	fn poll(&mut self, waiter: &kio::Waiter) -> Poll<()> {
		// Never gates completion: the pool outlives this origin (a relay shares one
		// across every origin), so a sweep that is still due must not keep the driver
		// alive after its lifecycle work has drained.
		if !self.done {
			ready!(self.set.poll(waiter));
			self.done = true;
		}
		Poll::Ready(())
	}

	/// Tear the origin down: cancel the lifecycle work, abort and unpublish every
	/// front, retract every route, end announcement cursors, and reject pending
	/// requests.
	fn teardown(&mut self) {
		// Cancel queued and running lifecycle work first, so no front serves
		// while the table is ended below.
		drop(std::mem::replace(&mut self.set, TaskSet::owned()));

		// Refuse new work and take the pending requests, under the same lock
		// `route` holds across its attach: a concurrent create either
		// finishes before this (the walk below cleans its entry up) or observes
		// `closed` and fails with `Closed`.
		let (servers, cursors, fronts, route_node) = {
			let mut shared = self.shared.lock();
			shared.closed = true;
			#[cfg(feature = "_relay")]
			if let Some(changes) = &shared.changes {
				changes.close();
			}
			// Fronts and parked requesters observe `closed` on their next pass.
			shared.routes.poke_all();
			let servers: Vec<_> = shared
				.routes
				.entries()
				.filter_map(|entry| entry.server.clone())
				.collect();
			let cursors: Vec<_> = shared.cursors.values().map(|cursor| cursor.state.clone()).collect();
			let fronts: Vec<_> = shared.fronts.values().map(|front| front.request.clone()).collect();
			// Sessions stop hearing interests; their queued snapshots release as they drop.
			for listener in &shared.listeners {
				listener.queue.close();
			}
			// The node holds what closed sessions left behind, and each of those holds this
			// state: let go of it, or the two keep each other alive. Dropped outside the
			// lock, since an orphan's release takes it.
			(servers, cursors, fronts, shared.route_node.take())
		};
		drop(route_node);

		// Reject requesters still parked on a remote front's channel: its watcher
		// was cancelled above and will never resolve them.
		for producer in fronts {
			if let Ok(mut request) = producer.write()
				&& matches!(*request, PendingFront::Resolving | PendingFront::Selected(_))
			{
				*request = PendingFront::Failed {
					error: Error::Closed,
					refused: false,
				};
			}
		}
		// Reject every pending route request, including those already handed to a
		// handler: the teardown is terminal, so a handler resolving late must not
		// beat it (resolution is first-write-wins).
		for server in servers {
			let released = {
				let mut server = server.lock();
				server.closed = true;
				server.requests.drain_all()
			};
			for producer in released {
				if let Ok(mut request) = producer.write() {
					request.resolved.get_or_insert(Err(Error::Closed));
				}
			}
		}

		// End the announce cursors: each drains its pending updates, then reports
		// the end. Registrations stay (the cursors remove themselves on drop). A
		// snapshot still in flight is released like a landing, owing what is queued.
		for state in cursors {
			if let Ok(mut state) = state.write() {
				state.end();
				if state.waiting.swap(0, Ordering::Relaxed) > 0 {
					state.owe();
				}
			}
		}
	}
}

impl Drop for DriverState {
	fn drop(&mut self) {
		self.teardown();
	}
}

/// Everything [`FrontServeRun`] owns, queued by [`Consumer::request`].
struct FrontTask {
	fallback: bool,
	/// The route table the front selects from.
	shared: kio::Shared<SendCell<OriginState>>,
	/// The broadcast the front serves.
	broadcast: broadcast::Producer,
	/// Absolute path of the front.
	path: Path,
	/// The requesters' horizon, applied to every (re)selection.
	horizon: Horizon,
	/// The identity the front serves from the start, for requests naming another one than
	/// the path's winner; see [`FrontKey`].
	pin: Option<Identity>,
	/// Wakes the front when a route covering its path changes.
	watch: Watch,
	/// Resolves the requesters parked on the front's channel.
	request: kio::Producer<PendingFront>,
	timers: Deadlines,
}

/// A route asked for its copy of a track: the copy, its info once its query
/// resolved, and a subscription with what the readers want.
struct Asked {
	source: u64,
	/// The track instance the query reached, whatever its source serves under the name later.
	copy: track::Consumer,
	/// The front's own demand on the copy, held for as long as the front holds the copy: a
	/// bare handle is no demand, so this stands in for the readers' queries and fetches.
	query: track::Resolving,
	info: Option<track::Info>,
	/// Some sessions only learn a track's info by subscribing (moq-transport's
	/// SUBSCRIBE_OK), and read the demand only then, so the readers' demand rides the
	/// query. Kept once spliced until the last reader leaves, so the copy is never left
	/// with nobody subscribed while readers are still subscribing to it on their own.
	sub: Option<super::resume::Held>,
	/// The copy staged for fetches while its info is in flight, withdrawn if it is never
	/// spliced.
	staged: super::resume::Staged,
}

/// The driver's side of one logical track: the handles behind the names the
/// machine uses.
struct TrackIo {
	/// Queues just this track when a resource it watches changes.
	ready: Arc<crate::util::QueueWake<track::Key>>,
	park: kio::Park,
	logical: Logical,
	/// Whether anyone reads the logical track.
	weak: track::TrackWeak,
	/// Which copy serves the track, and how it ends; see [`super::resume`].
	routes: super::resume::Producer,
	/// A copy whose info is still in flight.
	query: Option<Asked>,
	/// The copy whose info resolved, waiting for the machine to splice it.
	staged: Option<Asked>,
	/// The source whose copy serves the track, the copy, and the query holding it; plus the
	/// subscription that query made.
	copy: Option<(u64, track::Consumer, track::Resolving)>,
	/// How far the copies of this track that failed were written (see
	/// [`track::Consumer::written`]). A copy delivered only once it reaches past it: a source
	/// keeps a failed track for later lookups while it holds a group, and any source can replay
	/// what failed on a fresh channel, so asking again earns another try only with progress.
	reached: Option<track::Position>,
	held: Option<super::resume::Held>,
	/// Whether the track had a reader as of the last demand edge.
	wanted: bool,
	/// What the front asked the track's standby to watch; see [`super::standby`].
	watch: Option<Watching>,
	/// The sweep of its identity's other routes the judge asked of its standby.
	sweep: Sweeping,
}

/// What a judge asked of a track's standby: to sweep its identity's other routes before a verdict
/// ([`super::rival::Sweep`]), and how far it got.
struct Sweeping {
	/// The generation of the sweep the judge asks for, or 0 for none.
	asked: Arc<AtomicU64>,
	examined: Option<super::rival::Examined>,
	/// When the route the standby watches has had its budget.
	deadline: crate::clock::Deadline,
}

impl Sweeping {
	fn new(timers: &Deadlines) -> Self {
		Self {
			asked: Arc::default(),
			examined: None,
			deadline: crate::clock::Deadline::new(timers),
		}
	}

	/// Whether the judge asks for a sweep now, numbered afresh if it is a new one.
	fn sync(&mut self) -> bool {
		let asked = self.asked.load(Ordering::Acquire);
		if asked == 0 {
			self.examined = None;
			self.deadline.set(None);
		} else if self
			.examined
			.as_ref()
			.is_none_or(|examined| examined.generation() != asked)
		{
			self.examined = Some(super::rival::Examined::new(asked));
		}
		self.examined.is_some()
	}

	/// Ready once the standby, on `watching` and owing a frame or not, examined the route it
	/// watches under `budget` and has another of `routes` left; registers `waiter` for when the
	/// route it watches had its budget otherwise.
	fn poll_move(
		&mut self,
		routes: &[u64],
		watching: Option<super::rival::Watched>,
		owes: bool,
		budget: Duration,
		timers: &Deadlines,
		waiter: &kio::Waiter,
	) -> Poll<()> {
		let Some(examined) = &mut self.examined else {
			return Poll::Pending;
		};
		loop {
			match examined.step(routes, watching, owes, budget, timers.now()) {
				super::rival::Examine::Move => return Poll::Ready(()),
				super::rival::Examine::Until(at) => {
					self.deadline.set(Some(at));
					if self.deadline.poll(waiter).is_pending() {
						return Poll::Pending;
					}
				}
				super::rival::Examine::Done | super::rival::Examine::Wait => {
					self.deadline.set(None);
					return Poll::Pending;
				}
			}
		}
	}

	/// Whether its standby is examining routes for a sweep it has not finished.
	fn examining(&self) -> bool {
		self.examined.as_ref().is_some_and(|examined| !examined.is_done())
	}

	/// The latest sweep its standby finished, or 0.
	fn swept(&self) -> u64 {
		(self.examined.as_ref())
			.filter(|examined| examined.is_done())
			.map_or(0, super::rival::Examined::generation)
	}
}

/// A track's standby as the front asked for it: on the alternate whose source is `source`
/// (`None` while its route is still asked), reporting quiet after `patience` doublings.
struct Watching {
	route: u64,
	/// When the standby was sent to `route`: a sweep allows its setup there
	/// [`super::rival::setup`].
	sent: Instant,
	source: Option<u64>,
	patience: u32,
	/// Open only while the track has a payload subscription: a reader holding the track
	/// without one, such as a fetch or a downstream standby's metadata request, subscribes
	/// nothing here.
	standby: Option<super::standby::Standby>,
}

impl Watching {
	/// Open the standby on `name`'s metadata copy from `sources` under `budget`.
	fn open(
		&self,
		name: &track::Key,
		sources: &HashMap<u64, broadcast::Consumer>,
		budget: Duration,
		timers: &Deadlines,
	) -> super::standby::Standby {
		let meta = track::Key {
			name: name.name.clone(),
			meta: Some(crate::meta::Format::Times),
		};
		// No source yet: the standby reports only quiet, once its patience runs out with the
		// route still unanswered.
		let copy = (self.source)
			.map(|source| {
				(sources.get(&source))
					.ok_or(Error::Stream(crate::StreamError::Unroutable))
					.and_then(|source| source_track(source, &meta).map_err(broadcast::Unserved::error))
			})
			.transpose();
		super::standby::Standby::new(copy, budget, self.patience, timers)
	}
}

/// The read payload tracks of every front serving one identity at one path, which the judge of
/// that identity there weighs; see [`super::rival`]. Each front keeps its own tracks registered
/// while a reader reads their payload, and takes them with it when it goes.
#[derive(Default)]
struct Probes {
	/// How many fronts joined, which numbers each, and how many probes registered, which numbers
	/// each.
	next: (u64, u64),
	/// Each front's probes, by track name.
	fronts: BTreeMap<u64, HashMap<Arc<str>, Probe>>,
}

/// One read payload track of a front, as its judge weighs it.
struct Probe {
	/// Numbers it among the judge's probes for as long as it stays registered.
	id: u64,
	/// Its front's horizon: it watches a rival only through a route that horizon admits.
	horizon: Horizon,
	/// Its readers' demand and budget.
	weak: track::TrackWeak,
	/// The serving identity's copy it reads, if any.
	copy: Option<track::Consumer>,
	/// Whether its own standby owes a frame.
	owes: bool,
	/// The latest sweep its standby finished, or 0.
	swept: u64,
	/// Asks its standby for a sweep by generation, 0 for none, which `wake` makes its front see.
	sweep: Arc<AtomicU64>,
	wake: Waker,
}

/// A front's place with the judge of the identity it serves; see [`Probes`].
struct Judging {
	probes: kio::Producer<Probes>,
	front: u64,
}

impl Judging {
	/// Keep `name`, a payload track of the front, registered as `probe` has it: its copy, whether
	/// its standby owes a frame, and the latest sweep its standby finished; or let it go with
	/// `None`, once nobody reads its payload. `track` is the driver's side of it: its readers, the
	/// judge's ask for a sweep, and the wake that makes the front see that ask.
	fn sync(
		&self,
		name: &Arc<str>,
		track: (
			&track::TrackWeak,
			&Arc<AtomicU64>,
			&Arc<crate::util::QueueWake<track::Key>>,
		),
		horizon: Horizon,
		probe: Option<(Option<&track::Consumer>, bool, u64)>,
	) {
		// Unchanged, it tells the judge nothing, which a write would wake.
		let same = {
			let state = self.probes.read();
			let current = state.fronts.get(&self.front).and_then(|probes| probes.get(&**name));
			match (current, &probe) {
				(None, None) => true,
				(Some(current), Some((copy, owes, swept))) => {
					current.owes == *owes
						&& current.swept == *swept
						&& match (&current.copy, copy) {
							(None, None) => true,
							(Some(current), Some(copy)) => current.same_channel(copy),
							_ => false,
						}
				}
				_ => false,
			}
		};
		if same {
			return;
		}
		let Ok(mut state) = self.probes.write() else { return };
		let Probes { next, fronts } = &mut *state;
		let probes = fronts.entry(self.front).or_default();
		match probe {
			None => {
				// A sweep it was asked for ends with it, so readers that return start none.
				if probes.remove(&**name).is_some() {
					track.1.store(0, Ordering::Release);
				}
			}
			Some((copy, owes, swept)) => match probes.get_mut(&**name) {
				Some(current) => {
					current.copy = copy.cloned();
					current.owes = owes;
					current.swept = swept;
				}
				None => {
					next.1 += 1;
					let (weak, sweep, ready) = track;
					probes.insert(
						name.clone(),
						Probe {
							id: next.1,
							horizon,
							weak: weak.clone(),
							copy: copy.cloned(),
							owes,
							swept,
							sweep: sweep.clone(),
							wake: Waker::from(ready.clone()),
						},
					);
				}
			},
		}
	}

	/// Let `name` go, a track the front forgot.
	fn remove(&self, name: &str) {
		let registered = (self.probes.read().fronts.get(&self.front)).is_some_and(|probes| probes.contains_key(name));
		if registered
			&& let Ok(mut state) = self.probes.write()
			&& let Some(probes) = state.fronts.get_mut(&self.front)
		{
			probes.remove(name);
		}
	}
}

/// A front leaving takes its probes with it.
impl Drop for Judging {
	fn drop(&mut self) {
		if let Ok(mut state) = self.probes.write() {
			state.fronts.remove(&self.front);
		}
	}
}

/// The route of another identity a judge may watch in turn as its rival, and the horizons of its
/// probes' fronts that admit it: a probe watches a rival only through a route its front sees.
#[derive(Clone)]
struct Rival {
	route: u64,
	identity: Identity,
	horizons: Vec<Horizon>,
}

/// The rival a judge watches; see [`super::rival`].
struct RivalIo {
	route: u64,
	identity: Identity,
	/// The horizons of the probes' fronts that see its route.
	horizons: Vec<Horizon>,
	reach: RivalReach,
	silence: super::rival::Silence,
	/// Each probe's watch on the rival's copy of its track, by the probe's id.
	watches: HashMap<u64, super::rival::Watch>,
}

/// How far asking the rival's route for the judge's path got.
enum RivalReach {
	/// Not asked: asked once a reader wants it.
	Idle,
	Asking(FrontUpstream),
	Attached(broadcast::Consumer),
	/// It refused, failed, or its source closed: it reports nothing until the rival moves on.
	Spent,
}

/// What a judge's look at its probes came to.
enum Judged {
	/// The serving identity showed no progress, the standbys it asked swept its other routes and
	/// found none, and the rival, this identity, reported a frame afresh.
	Silent(Identity),
	/// Neither identity showed progress for the patience: the rival moves on.
	Quiet,
	/// The rival's route is to be asked.
	Ask(u64),
	Waiting,
}

/// The judge of one identity at one path, shared by every front serving it; see
/// [`super::rival`]. It runs while any front serving the identity there lives: only with standbys
/// on, for fronts no request pinned.
struct JudgeTask {
	shared: kio::Shared<SendCell<OriginState>>,
	path: Path,
	identity: Identity,
	probes: kio::Consumer<Probes>,
	/// Wakes the judge when a route covering its path changes.
	watch: Watch,
	/// The watch generation the last selection saw.
	seen: u64,
	timers: Deadlines,
	/// The horizons of the fronts whose probes have a reader, as the last selection saw them: a
	/// rival none of them sees is never watched.
	horizons: Vec<Horizon>,
	/// The other identities whose turn as the rival is still to come this pass, best first, as the
	/// path ranked them when the pass began: one that arrives since waits for the next pass, so
	/// every pass ends.
	pass: VecDeque<Identity>,
	/// Whether a rival's turn ended quiet this pass, so the next pass doubles the patience.
	turned: bool,
	/// How many passes ended with a quiet turn since either identity last showed progress, which
	/// doubles the patience.
	doublings: u32,
	rival: Option<RivalIo>,
	/// The serving identity's progress on each probe as last seen, by the probe's id.
	heard: HashMap<u64, super::rival::Seen>,
	/// The sweep the judge asked of its silent probes' standbys, by probe id, and how many it
	/// asked, which numbers each.
	sweep: (Option<super::rival::Sweep<u64>>, u64),
	/// When neither identity has shown progress for long enough to move the rival on.
	quiet: crate::clock::Deadline,
}

impl JudgeTask {
	/// Look at the path afresh: no rival unless the identity wins it for an unpinned request
	/// through a route a probe costs no payload through. The rival in turn is watched through the
	/// same route while that one still is one ([`RouteTable::rival_at`]), so a route change
	/// elsewhere at the path, its own identity's other routes repricing included, costs a lookup
	/// and keeps the evidence. Once it is not, as when it left or a newer epoch of its identity
	/// superseded it, the turn ends there and the pass's next identity takes its turn, so no
	/// churn of one identity's routes holds a pass up; the identity comes again next pass.
	fn select(&mut self) {
		let shared = self.shared.clone();
		let table = shared.lock();
		self.seen = self.watch.seen();
		let winner = (table.routes).best_route(&self.path, Horizon::default(), &HashSet::new(), |_| true);
		let judged =
			!table.closed && winner.is_some_and(|winner| winner.identity == self.identity && winner.probeable());
		if !judged {
			drop(table);
			self.rival = None;
			return;
		}
		if let Some(rival) = &mut self.rival
			&& let Some(still) = (table.routes).rival_at(&self.path, &self.horizons, &self.identity, rival.route)
			&& still.identity == rival.identity
			// A broader probe view can reveal a better route than the current rival.
			&& still.horizons == rival.horizons
		{
			return;
		}
		let next = self.next_rival(&table.routes);
		drop(table);
		self.watch_rival(next);
	}

	/// The next identity of the pass that still has a route to watch, or, once none is left, the
	/// first of a new pass, which ranks the path afresh and doubles the patience when a turn of
	/// the last one ended quiet.
	fn next_rival(&mut self, routes: &RouteTable) -> Option<Rival> {
		for fresh in [false, true] {
			while let Some(identity) = self.pass.pop_front() {
				if let Some(rival) = routes.rival(&self.path, &self.horizons, &self.identity, &identity) {
					return Some(rival);
				}
			}
			if fresh {
				break;
			}
			if std::mem::take(&mut self.turned) {
				self.doublings = self.doublings.saturating_add(1);
			}
			self.pass = routes.rival_identities(&self.path, &self.horizons, &self.identity);
		}
		None
	}

	/// Watch `picked` as the rival from here on. Another route or another identity starts the
	/// watching over, so no answer or verdict outlives the route it came from.
	fn watch_rival(&mut self, picked: Option<Rival>) {
		let now = self.timers.now();
		self.rival = picked.map(|picked| RivalIo {
			route: picked.route,
			identity: picked.identity,
			horizons: picked.horizons,
			reach: RivalReach::Idle,
			silence: super::rival::Silence::new(now),
			watches: HashMap::new(),
		});
	}

	/// Whether an answer the rival's `route` gave for `asked` would serve another identity than
	/// the rival's: the route moved off it, or another rival took its place.
	fn rival_stale(&self, route: u64, asked: &(Identity, u64)) -> bool {
		let table = self.shared.read();
		let entry = table.routes.covering(&self.path).find(|entry| entry.id == route);
		entry.is_none_or(|entry| entry.identity != asked.0)
			|| self.rival.as_ref().is_none_or(|rival| rival.identity != asked.0)
	}

	/// Take one step, ready while something changed, so the judge looks again.
	fn step(&mut self, waiter: &kio::Waiter) -> Poll<()> {
		if self.watch.poll_changed(waiter, self.seen).is_ready() {
			self.select();
			return Poll::Ready(());
		}
		// The rival's answer, and its source's end, need no probe.
		let answered = match self.rival.as_ref().map(|rival| &rival.reach) {
			Some(RivalReach::Asking(upstream)) => upstream
				.pending
				.poll(waiter, |pending| match &pending.resolved {
					Some(result) => Poll::Ready(result.clone()),
					None => Poll::Pending,
				})
				.map(|result| Some(result.unwrap_or(Err(Error::Stream(crate::StreamError::Unroutable))))),
			Some(RivalReach::Attached(source)) => source.poll_closed(waiter).map(|()| None),
			_ => Poll::Pending,
		};
		if let Poll::Ready(answered) = answered {
			let Some(rival) = &mut self.rival else {
				return Poll::Ready(());
			};
			let reach = match (std::mem::replace(&mut rival.reach, RivalReach::Spent), answered) {
				(RivalReach::Asking(upstream), Some(Ok(source)))
					if upstream.renewals.load(Ordering::Acquire) == upstream.asked_renewals
						&& !self.rival_stale(upstream.route, &upstream.asked) =>
				{
					RivalReach::Attached(source)
				}
				_ => RivalReach::Spent,
			};
			if let Some(rival) = &mut self.rival {
				rival.reach = reach;
			}
			return Poll::Ready(());
		}
		let judged = {
			// Woken by any probe registering, changing, or leaving, and by its readers' demand.
			let _ = self.probes.poll(waiter, |_| Poll::<()>::Pending);
			let state = self.probes.read();
			// The probes a reader reads the payload of, with their readers' budget.
			let active: Vec<(&Arc<str>, &Probe, Duration)> = (state.fronts.values())
				.flat_map(HashMap::iter)
				.filter_map(|(name, probe)| {
					let widest = probe.weak.poll_budget(waiter)?;
					Some((name, probe, super::standby::budget(widest)))
				})
				.collect();
			let mut horizons: Vec<Horizon> = Vec::new();
			for (_, probe, _) in &active {
				if !horizons.contains(&probe.horizon) {
					horizons.push(probe.horizon);
				}
			}
			// A rival nobody wants is let go, and one they can reach picked once they return.
			if horizons.len() != self.horizons.len() || horizons.iter().any(|horizon| !self.horizons.contains(horizon))
			{
				drop(active);
				drop(state);
				self.horizons = horizons;
				self.select();
				return Poll::Ready(());
			}
			self.heard
				.retain(|id, _| active.iter().any(|(_, probe, _)| probe.id == *id));
			match &mut self.rival {
				None => {
					self.quiet.set(None);
					end_sweep(&mut self.sweep.0, &active);
					return Poll::Pending;
				}
				Some(rival) if matches!(rival.reach, RivalReach::Idle) => Judged::Ask(rival.route),
				Some(rival) => {
					let mut judge = Judge {
						heard: &mut self.heard,
						sweep: &mut self.sweep,
						doublings: &mut self.doublings,
						quiet: &mut self.quiet,
					};
					judge.judge(rival, &active, self.timers.now(), waiter)
				}
			}
		};
		match judged {
			Judged::Ask(route) => {
				let reach = match ask(&self.shared, &self.path, route) {
					Ask::Source(source, _) => RivalReach::Attached(source),
					Ask::Missing | Ask::Refused => RivalReach::Spent,
					Ask::Pending(upstream) => RivalReach::Asking(upstream),
				};
				if let Some(rival) = &mut self.rival {
					rival.reach = reach;
				}
				Poll::Ready(())
			}
			Judged::Silent(live) => {
				let silent = self.identity.clone();
				tracing::info!(path = %self.path, %silent, %live, "demoting a silent identity");
				self.shared.lock().demote(&self.path, silent, live);
				self.rival = None;
				self.pass.clear();
				self.turned = false;
				self.doublings = 0;
				Poll::Ready(())
			}
			Judged::Quiet => {
				// Asked afresh even when the same identity's turn comes again.
				if let Some(rival) = self.rival.take() {
					tracing::debug!(path = %self.path, rival = %rival.identity, "moving a quiet rival on");
					self.turned = true;
				}
				let shared = self.shared.clone();
				let table = shared.lock();
				let next = self.next_rival(&table.routes);
				drop(table);
				self.watch_rival(next);
				Poll::Ready(())
			}
			Judged::Waiting => Poll::Pending,
		}
	}
}

/// Call off `sweep`, telling the `active` probes it asked to stop.
fn end_sweep(sweep: &mut Option<super::rival::Sweep<u64>>, active: &[(&Arc<str>, &Probe, Duration)]) {
	let Some(sweep) = sweep.take() else { return };
	for (_, probe, _) in active.iter().filter(|(_, probe, _)| sweep.asks(&probe.id)) {
		if probe.sweep.swap(0, Ordering::AcqRel) != 0 {
			probe.wake.wake_by_ref();
		}
	}
}

/// What a judge weighs its probes with, besides the rival.
struct Judge<'a> {
	heard: &'a mut HashMap<u64, super::rival::Seen>,
	sweep: &'a mut (Option<super::rival::Sweep<u64>>, u64),
	doublings: &'a mut u32,
	quiet: &'a mut crate::clock::Deadline,
}

impl Judge<'_> {
	/// Weigh the `active` probes against `rival` at `now`: the serving identity's progress on any
	/// probe restarts the window and calls off a sweep, and a rival report a full budget into a
	/// silent one has the silent probes' standbys sweep the identity's other routes; once they all
	/// did, the next such report makes the identity silent. Progress on either side brings the
	/// patience back to one budget. Arms `quiet` with the patience the widest budget asks now.
	fn judge(
		&mut self,
		rival: &mut RivalIo,
		active: &[(&Arc<str>, &Probe, Duration)],
		now: Instant,
		waiter: &kio::Waiter,
	) -> Judged {
		let widest = (active.iter())
			.map(|(_, _, budget)| *budget)
			.max()
			.unwrap_or(super::standby::DEFAULT_BUDGET);
		let mut reported = false;
		let mut ready = false;
		match &rival.reach {
			RivalReach::Attached(source) => {
				let horizons = &rival.horizons;
				let watched = |id: &u64| {
					(active.iter()).any(|(_, probe, _)| probe.id == *id && horizons.contains(&probe.horizon))
				};
				rival.watches.retain(|id, _| watched(id));
				for (name, probe, budget) in active {
					if !horizons.contains(&probe.horizon) {
						continue;
					}
					let watch = rival.watches.entry(probe.id).or_insert_with(|| {
						let meta = track::Key {
							name: Arc::clone(name),
							meta: Some(crate::meta::Format::Times),
						};
						super::rival::Watch::new(
							source_track(source, &meta).map_err(broadcast::Unserved::error),
							*budget,
						)
					});
					match watch.poll(&mut rival.silence, *budget, now, waiter) {
						super::rival::Report::Ready => {
							reported = true;
							ready = true;
						}
						super::rival::Report::Reported => reported = true,
						super::rival::Report::Pending => {}
					}
				}
			}
			_ => rival.watches.clear(),
		}
		let mut progress = false;
		for (_, probe, _) in active {
			let seen = super::rival::Seen::new(probe.copy.as_ref(), waiter);
			progress |= seen.heard(self.heard.insert(probe.id, seen), probe.owes);
		}
		if progress {
			rival.silence.hear(now);
			end_sweep(&mut self.sweep.0, active);
		}
		if progress || reported {
			*self.doublings = 0;
		}
		if ready && rival.silence.silent(now, widest) {
			let (sweep, sweeps) = &mut *self.sweep;
			match sweep {
				None => {
					*sweeps += 1;
					let generation = *sweeps;
					for (_, probe, _) in active {
						probe.sweep.store(generation, Ordering::Release);
						probe.wake.wake_by_ref();
					}
					*sweep = Some(super::rival::Sweep::new(
						generation,
						active.iter().map(|(_, probe, _)| probe.id),
					));
				}
				Some(sweep) => {
					if sweep.done(active.iter().map(|(_, probe, _)| (probe.id, probe.swept))) {
						end_sweep(&mut self.sweep.0, active);
						return Judged::Silent(rival.identity.clone());
					}
				}
			}
		}
		let patience = super::rival::patience(widest, *self.doublings);
		if rival.silence.quiet(now, patience) {
			return Judged::Quiet;
		}
		self.quiet.set(Some(rival.silence.deadline(patience)));
		match self.quiet.poll(waiter) {
			Poll::Ready(()) => Judged::Quiet,
			Poll::Pending => Judged::Waiting,
		}
	}
}

impl kio::Task for JudgeTask {
	type Output = ();

	fn poll(&mut self, waiter: &kio::Waiter) -> Poll<()> {
		loop {
			// Every front serving the identity at the path is gone.
			if self.probes.poll_closed(waiter).is_ready() {
				return Poll::Ready(());
			}
			if self.step(waiter).is_pending() {
				return Poll::Pending;
			}
		}
	}
}

/// A judge that ends leaves the origin's judges, unless a successor took its place.
impl Drop for JudgeTask {
	fn drop(&mut self) {
		let mut table = self.shared.lock();
		let key = (self.path.clone(), self.identity.clone());
		if (table.judges.get(&key)).is_some_and(|probes| probes.upgrade().is_none()) {
			table.judges.remove(&key);
		}
	}
}

/// The logical track the front answers its readers with.
enum Logical {
	/// Until the first copy says what it is.
	Requested(track::RouteRequest),
	/// Accepted with that copy's info. Nothing writes it: its readers read the serving
	/// route's copy through `routes`.
	Accepted(track::RouteProducer),
	/// Finished, aborted, or refused.
	Ended,
}

impl Logical {
	/// Accept a request still waiting, with the first copy's `info`.
	fn accept(&mut self, info: track::Info) {
		if let Self::Requested(_) = self
			&& let Self::Requested(request) = std::mem::replace(self, Self::Ended)
		{
			*self = Self::Accepted(request.accept(info));
		}
	}
}

impl TrackIo {
	/// Whether anyone reads the track: a reader of the open track, or anything still holding
	/// a finished one whose reads move with the front, such as a fetch of a group below its
	/// end. A track that failed or concluded owes its holders nothing.
	fn read(&self) -> bool {
		match self.routes.moves() {
			true => self.weak.is_held(),
			false => self.weak.is_wanted(),
		}
	}

	/// Serve the track from `asked`'s copy, accepting it with that copy's info first.
	fn splice(&mut self, asked: Asked) {
		self.ready.wake_by_ref();
		if let Some(info) = asked.info.clone() {
			self.logical.accept(info);
		}
		self.routes.splice(asked.copy.clone(), asked.staged);
		self.copy = Some((asked.source, asked.copy, asked.query));
		self.held = asked.sub;
	}

	/// End the track: cleanly with `Ok`, or failed for good. Readers drain what the
	/// serving copy still holds. A request still waiting is refused as the failure says.
	fn end(&mut self, result: Result<(), track::Refusal>) {
		self.ready.wake_by_ref();
		self.query = None;
		self.staged = None;
		self.copy = None;
		self.held = None;
		match std::mem::replace(&mut self.logical, Logical::Ended) {
			// Ended before any route served it: nothing to read, nor to fetch.
			Logical::Requested(request) => {
				self.routes
					.end(result.clone().map_err(|refusal| refusal.error().clone()));
				request.refuse(result.err().unwrap_or(track::Refusal::Absent));
			}
			Logical::Accepted(accepted) => {
				let result = result.map_err(|refusal| refusal.error().clone());
				match &result {
					Ok(()) => accepted.finish(),
					// A failed track refuses newcomers too, so they ask afresh.
					Err(err) => accepted.abort(err.clone()),
				};
				self.routes.end(result);
			}
			Logical::Ended => self.routes.end(result.map_err(|refusal| refusal.error().clone())),
		}
	}
}

/// The front's answer to listings of its broadcast: the serving source's listing,
/// forwarded through the front's [`broadcast::Lister`].
#[derive(Default)]
struct FrontListing {
	/// The source being read.
	source: Option<u64>,
	reader: ListingReader,
	/// The last complete inventory, including subsequent live changes.
	listed: HashSet<(broadcast::Kind, Arc<str>)>,
}

#[derive(Default)]
enum ListingReader {
	Reading {
		tracks: broadcast::Tracks,
		/// Even route news that beats a failure is reason to try the same source again.
		asked: u64,
		/// Until sync, additions are visible but belong only to this attempt.
		partial: Option<Box<PartialListing>>,
	},
	/// Wait for a route change before asking again, even if the same source wins.
	Failed { asked: u64 },
	/// A clean end waits for a different source or the front's own end.
	#[default]
	Ended,
}

struct PartialListing {
	names: HashSet<(broadcast::Kind, Arc<str>)>,
	retried: bool,
}

impl FrontListing {
	fn open(&mut self, source: Option<&broadcast::Consumer>, asked: u64, retried: bool) {
		// A closing source lists nothing more; the front moves off it soon.
		self.reader = match source.and_then(|source| source.tracks().ok()) {
			Some(tracks) => ListingReader::Reading {
				tracks,
				asked,
				partial: Some(Box::new(PartialListing {
					names: HashSet::new(),
					retried,
				})),
			},
			None => ListingReader::Ended,
		};
	}

	fn unlist(&mut self, kind: broadcast::Kind, name: Arc<str>) {
		let key = (kind, name);
		self.listed.remove(&key);
		if let ListingReader::Reading {
			partial: Some(answer), ..
		} = &mut self.reader
		{
			answer.names.remove(&key);
		}
	}

	/// An incomplete answer released its upstream slots. Keep only confirmed names
	/// so repeated failures cannot accumulate one inventory per attempt.
	fn abandon(&mut self, lister: &broadcast::Lister) {
		lister.unsync();
		if let ListingReader::Reading {
			partial: Some(partial), ..
		} = &self.reader
		{
			for (kind, name) in partial.names.difference(&self.listed) {
				let _ = lister.remove(*kind, name.clone());
			}
		}
		self.reader = ListingReader::Ended;
	}
}

/// A track the ended front left in flight, held until its last reader leaves. It
/// keeps none of the driver's wake state, which would queue its name for a driver
/// that is gone.
struct InFlight {
	weak: track::TrackWeak,
	routes: super::resume::Producer,
	/// Why the front ended, used if its pending copy cannot answer.
	end: Error,
	// Kept for its readers: the logical track, still owed an answer when the front ended
	// before the copy's info arrived, the query holding its copy, and the copy's
	// subscription, which follows their demand as it did while the front served it.
	logical: Logical,
	query: track::Resolving,
	held: Option<super::resume::Held>,
}

/// Keep the query's subscription on a copy following the readers' demand, and let it go
/// with the last reader. Left behind, its first preferences would mask a later, lower
/// aggregate from the copy's source: a shorter budget, or a demoted priority. With `copy`,
/// a reader arriving subscribes it too.
fn follow_demand(
	held: &mut Option<super::resume::Held>,
	copy: Option<&track::Consumer>,
	weak: &track::TrackWeak,
	routes: &super::resume::Producer,
	waiter: &kio::Waiter,
) {
	if held.is_none() && copy.is_none() {
		return;
	}
	// Woken by the demand changing, which `follow` reads from each reader's own edits, whether
	// or not the logical track was accepted yet.
	weak.watch_subscription(waiter);
	match held {
		Some(hold) => {
			if !routes.follow(hold, weak) {
				*held = None;
			}
		}
		None => {
			*held = weak
				.subscription()
				.and_then(|(subscription, subscribers)| Some(routes.subscribe(copy?, subscription, subscribers)));
		}
	}
}

impl InFlight {
	/// Let go once its last reader left. Nobody reads the logical track any more, so it ends
	/// as a cancel rather than as a producer dropped unfinished.
	fn release(self) {
		self.routes.release();
		match self.logical {
			Logical::Requested(request) => request.reject(Error::Stream(crate::StreamError::Cancel)),
			Logical::Accepted(accepted) => {
				accepted.abort(Error::Stream(crate::StreamError::Cancel));
			}
			Logical::Ended => {}
		}
	}
}

/// Drives one front until it ends, then holds the tracks it left in flight until
/// their last reader leaves, or until nothing owns the origin: a reader never keeps
/// the driver from finishing.
struct FrontServeRun {
	state: FrontRunState,
	origin: TasksWeak,
}

#[expect(clippy::large_enum_variant, reason = "a machine's enum is its storage")]
enum FrontRunState {
	/// Not polled yet: the front starts serving on its first poll, so a set that drops
	/// it unpolled never starts it.
	Start(FrontTask),
	Serve(FrontServe),
	/// Each keeps its copy for the readers still on their way, then lets go as an unread
	/// track parks, so the copy never keeps its source subscribed for nobody. Unread once
	/// is unread for good: the front closed its broadcast, which refuses every lookup, so
	/// no reader can arrive once the last one left.
	InFlight(Vec<InFlight>),
}

impl FrontServeRun {
	fn new(task: FrontTask, origin: TasksWeak) -> Self {
		Self {
			state: FrontRunState::Start(task),
			origin,
		}
	}
}

/// A front dropped before it ended, as when its origin is torn down, ends the logical tracks it
/// was serving as closed, rather than leave them to warn as producers dropped unfinished.
impl Drop for FrontServeRun {
	fn drop(&mut self) {
		let close = |logical: &mut Logical| {
			if let Logical::Accepted(accepted) = std::mem::replace(logical, Logical::Ended) {
				accepted.abort(Error::Closed);
			}
		};
		match &mut self.state {
			FrontRunState::Start(_) => {}
			FrontRunState::Serve(serve) => serve.tracks.values_mut().for_each(|io| close(&mut io.logical)),
			FrontRunState::InFlight(in_flight) => in_flight.iter_mut().for_each(|io| close(&mut io.logical)),
		}
	}
}

impl kio::Task for FrontServeRun {
	type Output = ();

	fn poll(&mut self, waiter: &kio::Waiter) -> Poll<()> {
		let in_flight = loop {
			match &mut self.state {
				FrontRunState::Start(_) => {
					let FrontRunState::Start(task) =
						std::mem::replace(&mut self.state, FrontRunState::InFlight(Vec::new()))
					else {
						unreachable!("matched above");
					};
					self.state = FrontRunState::Serve(FrontServe::new(task, self.origin.clone()));
				}
				FrontRunState::Serve(serve) => {
					let in_flight = ready!(serve.poll(waiter));
					self.state = FrontRunState::InFlight(in_flight);
				}
				FrontRunState::InFlight(in_flight) => break in_flight,
			}
		};
		// Dropped without a release, so a reader on its way keeps the copy; it stays held
		// only while the logical track's state does, for an origin nobody owns.
		if self.origin.poll_orphaned(waiter).is_ready() {
			for io in in_flight.iter_mut() {
				if let Logical::Requested(_) = io.logical
					&& let Logical::Requested(request) = std::mem::replace(&mut io.logical, Logical::Ended)
				{
					request.reject(io.end.clone());
				}
			}
			return Poll::Ready(());
		}
		for mut io in std::mem::take(in_flight) {
			if let Logical::Requested(request) = &mut io.logical {
				request.watch_subscription(waiter);
				match io.query.poll_ok(waiter) {
					Poll::Ready(Ok(info)) => io.logical.accept(info),
					Poll::Ready(Err(err)) => {
						// No metadata ever arrived: a lost route cannot answer the request.
						let refusal = match err.retryable() {
							true => io.end.clone().into(),
							false => io.query.refusal().unwrap_or_else(|| err.into()),
						};
						io.routes.end(Err(refusal.error().clone()));
						if let Logical::Requested(request) = std::mem::replace(&mut io.logical, Logical::Ended) {
							request.refuse(refusal);
						}
						continue;
					}
					Poll::Pending => {}
				}
			}
			follow_demand(&mut io.held, None, &io.weak, &io.routes, waiter);
			match io.weak.poll_unwanted(waiter) {
				Poll::Pending => in_flight.push(io),
				Poll::Ready(_) => io.release(),
			}
		}
		match in_flight.is_empty() {
			true => Poll::Ready(()),
			false => Poll::Pending,
		}
	}
}

/// Whether a broadcast published on this origin under another identity than `identity` wins
/// `path`: a claim of `identity` is then asked only by a request pinned to it, which it cannot
/// answer without starting a second stream there.
fn publishes(table: &OriginState, path: &Path, identity: &Identity) -> bool {
	table
		.best_route(path, Horizon::default(), &HashSet::new(), |_| true)
		.is_some_and(|winner| winner.local && winner.identity != *identity)
}

/// The route a front may serve from. `resolved` is the identity the front first
/// resolved, once it has. Its routes serve one continuous key space, so any of them
/// at its newest epoch may take over. The front stays until those routes go, even once
/// another identity wins the path: its subscriptions are sticky, and new requests
/// resolve the winner on a fresh front.
fn pick<'a>(
	table: &'a OriginState,
	path: &Path,
	horizon: Horizon,
	front: &Front,
	resolved: Option<&Identity>,
) -> Option<&'a RouteEntry> {
	let excluded = front.excluded_routes();
	match resolved {
		None => table.best_route(path, horizon, excluded, |_| true),
		Some(identity) => table.routes.best_of(path, horizon, excluded, identity),
	}
}

/// What [`FrontServe::poll_step`] returns: one thing that happened.
enum FrontStep {
	Answer(Answer),
	/// Boxed, as it dwarfs every other step.
	Assigned(Box<(track::RouteRequest, super::resume::Producer)>),
	Resolved(Result<broadcast::Consumer, Error>),
	SourceClosed(u64),
	Info(track::Key, u64, Result<track::Info, Error>),
	Ended(track::Key, u64, Result<(), Error>, bool),
	Demand(track::Key),
	Holders,
	/// The broadcast closed: nobody can hold it again.
	Closed,
	Deadline,
	Table,
	/// Someone lists the broadcast, or the serving source changed: read its listing.
	Listing,
	/// Nobody lists the broadcast any more.
	Unlisted,
	Listed(Result<Option<broadcast::TracksEvent>, Error>),
	/// The request through an alternate route resolved.
	AlternateResolved(u64, Result<broadcast::Consumer, Error>),
	/// A track's standby concluded.
	Standby(track::Key, super::standby::Verdict),
	/// A track's standby examined the route it watches for the judge's sweep: on to the next.
	Sweep(track::Key),
}

/// What asking a route for the front's path came to at once.
enum Ask {
	/// A source, with the route's identity and epoch when asked.
	Source(broadcast::Consumer, (Identity, u64)),
	/// The route left the table or stopped serving: its refusal speaks for nobody.
	Missing,
	/// The route cannot serve, though it stands.
	Refused,
	/// Its claimant is asked; the answer arrives on the request.
	Pending(FrontUpstream),
}

/// Ask `route` for `path`: a source it already serves, or a request to its claimant. A route that
/// materialized the path attaches without another round trip.
fn ask(shared: &kio::Shared<SendCell<OriginState>>, path: &Path, route: u64) -> Ask {
	// The entry and what it serves.
	let (found, published) = {
		let table = shared.read();
		let found = table
			.routes
			.covering(path)
			.find(|entry| entry.id == route && entry.live())
			.map(|entry| {
				let identity = (entry.identity.clone(), entry.epoch);
				(entry.source.clone(), entry.server.clone(), identity)
			});
		let published = found
			.as_ref()
			.is_some_and(|(_, _, (identity, _))| publishes(&table, path, identity));
		(found, published)
	};
	let Some((source, server, identity)) = found else {
		return Ask::Missing;
	};
	if let Some(source) = source {
		return Ask::Source(source, identity);
	}
	let Some(server) = server else {
		return Ask::Refused;
	};
	let mut serve = server.lock();
	// Retracted under us, its handler dropped while the announcement stands, or an
	// application claim asked while a broadcast this origin publishes wins the path (see
	// [`Claim::poll_requested`]): it cannot serve. A retraction leaves the table before it
	// closes the server, so the table tells it apart.
	if serve.closed || (serve.publishing && published) {
		return Ask::Refused;
	}
	// A source this route already materialized for the path attaches without another
	// upstream round trip. Its session retires a source nothing holds, atomically with this
	// mint, so one found closed is gone and the route is asked afresh.
	if let Some(source) = serve
		.served
		.get(path)
		.map(|weak| weak.consume())
		.filter(|source| !source.is_closed())
	{
		drop(serve);
		return Ask::Source(source, identity);
	}
	// A request nobody waits on any more is final: its claimant may already be skipping it,
	// so ask afresh rather than revive it. `join` refuses atomically, since its last reader
	// leaves outside this lock.
	let pending = match serve.requests.join(path).map(|producer| producer.join()) {
		Some(Some(consumer)) => consumer,
		stale => {
			if stale.is_some() {
				serve.requests.take(path);
			}
			let producer = kio::Producer::<PendingBroadcast>::default();
			let consumer = producer.consume();
			match serve.requests.insert(path.clone(), producer) {
				Ok(()) => consumer,
				// No live handler behind the route: it cannot serve, whatever the table says.
				Err(_) => return Ask::Refused,
			}
		}
	};
	Ask::Pending(FrontUpstream {
		route,
		asked: identity,
		pending,
		renewals: serve.renewals.clone(),
		asked_renewals: serve.renewals.load(Ordering::Acquire),
	})
}

/// The candidate the machine knows `entry` by.
fn candidate(entry: &RouteEntry) -> Candidate {
	Candidate {
		route: entry.id,
		local: entry.local,
		carried: !entry.identity.is_minted(),
		claim: entry.node.is_some(),
	}
}

/// A front's in-flight upstream request.
struct FrontUpstream {
	route: u64,
	/// The route's identity and epoch when asked.
	asked: (Identity, u64),
	pending: kio::Consumer<PendingBroadcast>,
	/// The queue's [`ServeState::renewals`], and its count when asked: a renewal
	/// since released the request, whatever it resolved to and whenever.
	renewals: Arc<AtomicU64>,
	asked_renewals: u64,
}

/// Feeds the world's events to a [`Front`] and performs the actions it returns,
/// until the front ends; resolves to the tracks it ended in flight. The decisions live
/// in the machine; this only waits and executes, so nothing here decides anything
/// twice.
///
/// Declared in drop order: the state the front builds goes before the task's handles it
/// is built from, the newest first.
struct FrontServe {
	reroute: u64,
	fallback: Fallback,
	/// The current wait's waiter. Each wait gets a fresh one: a reused waiter keeps the
	/// registrations an earlier wait left, which wake the front spuriously.
	park: kio::Park,
	/// Once the front picks a route a session received, it asks sessions to keep
	/// discovering its path for as long as it lives, so the route outlives whatever
	/// reader found it, such as a listing that has since closed.
	discovered: Option<Interest>,
	events: VecDeque<Event>,
	/// Whether a consumer held the broadcast as of the last edge fed to the machine,
	/// starting with the request that minted the front.
	held: bool,
	/// What the front first resolved; see [`pick`].
	resolved: Option<Identity>,
	/// The watch generation the last selection saw.
	seen: u64,
	deadline: crate::clock::Deadline,
	ready: kio::Queue<track::Key>,
	tracks: HashMap<track::Key, TrackIo>,
	upstream: Option<FrontUpstream>,
	/// The requests in flight through alternate routes, by route.
	alternate_upstreams: HashMap<u64, FrontUpstream>,
	/// The alternates last fed to the machine, and those a selection found changed since.
	alternates: (Vec<Candidate>, Option<Vec<Candidate>>),
	/// The front's place with the judge of the identity it resolved, once it joined one: only
	/// with standbys on, for a front no request pinned. See [`super::rival`].
	judging: Option<Judging>,
	/// Where a judge the front starts runs.
	tasks: TasksWeak,
	next_source: u64,
	/// The identity and epoch each source's route served when it was asked: what its
	/// content is from.
	identities: HashMap<u64, (Identity, u64)>,
	sources: HashMap<u64, broadcast::Consumer>,
	front: Front,
	listing: Option<FrontListing>,
	lister: broadcast::Lister,
	/// The front serves its broadcast on demand: every track a reader names is
	/// handed here, and its readers read it from whichever source serves the path.
	dynamic: broadcast::Requests,
	timers: Deadlines,
	request: kio::Producer<PendingFront>,
	watch: Watch,
	pin: Option<Identity>,
	horizon: Horizon,
	path: Path,
	broadcast: broadcast::Producer,
	shared: kio::Shared<SendCell<OriginState>>,
}

/// The copy of `key` a front's source serves: its metadata copy where it keeps one apart,
/// and otherwise its payload copy, whose headers a metadata reader takes.
fn source_track(source: &broadcast::Consumer, key: &track::Key) -> Result<track::Consumer, broadcast::Unserved> {
	source.lookup(&key.name, key.meta)
}

impl FrontServe {
	fn new(task: FrontTask, tasks: TasksWeak) -> Self {
		let FrontTask {
			fallback,
			shared,
			broadcast,
			path,
			horizon,
			pin,
			watch,
			request,
			timers,
		} = task;
		let dynamic = broadcast.requests();
		let lister = dynamic
			.lister()
			.expect("only the front answers its broadcast's listings");
		let deadline = crate::clock::Deadline::new(&timers);
		let standby = shared.read().standby;
		broadcast.serve_datagrams_from(None);
		let mut serve = Self {
			reroute: 0,
			fallback: if fallback { Fallback::Idle } else { Fallback::TableOnly },
			park: kio::Park::default(),
			discovered: None,
			events: VecDeque::new(),
			held: true,
			resolved: None,
			seen: 0,
			deadline,
			ready: kio::Queue::new(),
			tracks: HashMap::new(),
			upstream: None,
			alternate_upstreams: HashMap::new(),
			alternates: (Vec::new(), None),
			judging: None,
			tasks,
			next_source: 0,
			identities: HashMap::new(),
			sources: HashMap::new(),
			front: Front::new(track::IDLE_LINGER).with_standby(standby),
			listing: None,
			lister,
			dynamic,
			timers,
			request,
			watch,
			pin,
			horizon,
			path,
			broadcast,
			shared,
		};
		let event = serve.select();
		serve.events.push_back(event);
		serve
	}

	/// Read the table for the machine: the best route and whether
	/// the serving source is on its way out. Also what the watch wakes for.
	fn select(&mut self) -> Event {
		let mut table = self.shared.lock();
		if table.closed {
			return Event::Closed;
		}
		// Read alongside the decision, under the lock a poke takes first.
		self.seen = self.watch.seen();
		self.front.retain_routes(|route| table.routes.covers(&self.path, route));
		let best = pick(
			&table,
			&self.path,
			self.horizon,
			&self.front,
			self.resolved.as_ref().or(self.pin.as_ref()),
		);
		// Under the table's lock, which a request reads it under too: a request that
		// sees another winner from here on mints its own front rather than join this one.
		if self.resolved.is_none()
			&& let Some(entry) = best
			&& let Ok(mut pending) = self.request.write()
			&& let PendingFront::Selected(selected) = &*pending
			&& (selected.0 != entry.identity || selected.1 != entry.epoch)
		{
			*pending = PendingFront::Selected(Incarnation(entry.identity.clone(), entry.epoch));
		}
		// Whether another identity than the front's wins the path, through every route this
		// origin holds: a request naming the claim's node still resolves the winner on its own
		// front. A pinned front serves the identity its requests named, so another winning
		// supersedes it too. The front's own horizon may hide the winner, as from a peer or an
		// upstream that holds it itself, which then resolves it on a front of its own once the
		// refusal reaches it. A reader no route ever brings the winner to, such as an upstream
		// when the winner came from another, still gets the claim's refusal: nothing else of the
		// claim's identity will answer, so it ends rather than parks.
		let horizon = if matches!(self.fallback, Fallback::TableOnly) {
			Horizon::default()
		} else {
			self.horizon
		};
		let superseded = (self.resolved.as_ref().or(self.pin.as_ref())).is_some_and(|identity| {
			table
				.best_route(&self.path, horizon, &HashSet::new(), |_| true)
				.is_some_and(|winner| winner.identity != *identity)
		});
		// Only a received route carries a hop chain or a claiming node: a local one needs
		// no discovery.
		let received = best.is_some_and(|entry| !entry.hops.is_empty() || entry.node.is_some());
		// The other routes of the identity, which the tracks' standbys watch: only with standbys
		// on, once the front resolved an identity that promises one key space across routes.
		if self.front.standby()
			&& let Some(identity) = self.resolved.as_ref().filter(|identity| !identity.is_minted())
		{
			let best = best.map(|entry| entry.id);
			let alternates: Vec<Candidate> = (table.routes)
				.ranked(&self.path, self.horizon, self.front.excluded_routes(), identity)
				.into_iter()
				.filter(|entry| Some(entry.id) != best)
				.map(candidate)
				.collect();
			if alternates != self.alternates.0 {
				self.alternates.1 = Some(alternates);
			}
		}
		let mut best = best.map(candidate);
		// A new answer must have a fresh route key, even when replacing a closed
		// session on the same path. No fallback ever enters the advertised table.
		let mut previous = None;
		let reroute = self.watch.signal.read().reroute;
		if !matches!(self.fallback, Fallback::TableOnly) {
			if best.is_none()
				&& !superseded
				&& table
					.best_route(&self.path, self.horizon, &HashSet::new(), |_| true)
					.is_none()
			{
				// A table wake or standby scan is not a directory change. In particular
				// keep a pending replacement when the old source closes.
				let route = match &self.fallback {
					Fallback::Pending { route, .. } | Fallback::Waiting(route) if reroute == self.reroute => *route,
					Fallback::Selected(route)
						if reroute == self.reroute && self.front.serving_route() == Some(*route) =>
					{
						*route
					}
					_ => {
						let route = table.next_route;
						table.next_route += 1;
						previous = Some(std::mem::replace(&mut self.fallback, Fallback::Selected(route)));
						route
					}
				};
				best = Some(Candidate {
					route,
					local: self.horizon.local,
					carried: true,
					claim: false,
				});
			} else {
				previous = Some(std::mem::replace(&mut self.fallback, Fallback::Idle));
			}
			self.reroute = reroute;
		}
		// No candidate irreversibly ends this front, unless it waits on a claim. Leave the
		// cache under the same lock a lookup takes, before a route can return and a newcomer
		// join the broadcast the end actions are about to close. Existing requesters keep
		// their original verdict.
		if best.is_none() && !self.front.waiting() {
			table
				.fronts
				.remove_if(&(self.path.clone(), self.horizon, self.pin.clone()), |front| {
					front.request.is_clone(&self.request)
				});
		}
		let serving_closing = self
			.front
			.serving()
			.and_then(|id| self.sources.get(&id))
			.is_some_and(|source| source.is_closing());
		drop(table);
		drop(previous);
		if received && self.discovered.is_none() {
			let mut table = self.shared.lock();
			self.discovered = Some(Interest::new(&mut table, &self.shared, self.path.clone()));
		}
		Event::Selected {
			best,
			serving_closing,
			superseded,
		}
	}

	/// Let `name` go from the judge, a payload track the front forgot or replaced: a metadata
	/// track is never a probe, and its payload track stays one.
	fn retire_probe(&self, name: &track::Key) {
		if let Some(judging) = &self.judging
			&& name.meta.is_none()
		{
			judging.remove(&name.name);
		}
	}

	/// Join the judge of the identity the front resolved at its path, starting one if none runs:
	/// only with standbys on, for a front no request pinned, since a verdict moves the requests
	/// that resolve the path, not those naming an identity. See [`super::rival`].
	fn join_judge(&mut self) {
		if self.judging.is_some() || !self.front.standby() || self.pin.is_some() {
			return;
		}
		let Some(identity) = self.resolved.clone() else { return };
		let mut table = self.shared.lock();
		if table.closed {
			return;
		}
		let key = (self.path.clone(), identity);
		let (probes, task) = match table.judges.get(&key).and_then(kio::Weak::upgrade) {
			Some(probes) => (probes, None),
			None => {
				let probes = kio::Producer::<Probes>::default();
				table.judges.insert(key.clone(), probes.downgrade());
				let watch = table.watch(&self.shared, &self.path);
				let (path, identity) = key;
				let task = JudgeTask {
					shared: self.shared.clone(),
					path,
					identity,
					probes: probes.consume(),
					watch,
					seen: 0,
					timers: self.timers.clone(),
					horizons: Vec::new(),
					pass: VecDeque::new(),
					turned: false,
					doublings: 0,
					rival: None,
					heard: HashMap::new(),
					sweep: (None, 0),
					quiet: crate::clock::Deadline::new(&self.timers),
				};
				(probes, Some(task))
			}
		};
		drop(table);
		// Outside the table's lock: a set already gone drops the task, which takes it.
		if let Some(task) = task {
			self.tasks.push(task);
		}
		let front = match probes.write() {
			Ok(mut state) => {
				state.next.0 += 1;
				state.next.0
			}
			Err(_) => return,
		};
		self.judging = Some(Judging { probes, front });
		// Each read payload track registers as it looks again.
		self.tracks.values().for_each(|io| io.ready.wake_by_ref());
	}

	/// Whether a route's refusal is the answer: only the current winner speaks for the
	/// path. A retraction resolves like a rejection, and a route beaten while its
	/// request was pending speaks for nobody, so either one re-selects instead.
	fn standing(&self, route: u64) -> bool {
		let table = self.shared.read();
		pick(
			&table,
			&self.path,
			self.horizon,
			&self.front,
			self.resolved.as_ref().or(self.pin.as_ref()),
		)
		.is_some_and(|best| best.id == route)
	}

	/// Whether an answer `route` gave for `asked` (an identity and its epoch) would serve
	/// another identity than the front's, or an epoch of it that no longer stands: the route
	/// has since moved off it, before the front resolved another identity won the path while
	/// the request was in flight, or a higher epoch of the route's claim did, including one
	/// that replaced the route in the table.
	fn stale(&self, route: u64, asked: &(Identity, u64)) -> bool {
		let table = self.shared.read();
		let entry = table.routes.covering(&self.path).find(|entry| entry.id == route);
		if let Some(entry) = entry
			&& (entry.identity != asked.0 || self.resolved.as_ref().is_some_and(|resolved| *resolved != asked.0))
		{
			return true;
		}
		let best = pick(
			&table,
			&self.path,
			self.horizon,
			&self.front,
			self.resolved.as_ref().or(self.pin.as_ref()),
		);
		best.is_some_and(|best| match entry {
			Some(entry) => best.identity != asked.0 || (best.claimed() == entry.claimed() && best.epoch > entry.epoch),
			// The route left the table: its answer still serves its identity, unless another
			// identity or a higher epoch of it wins now.
			None => best.identity != asked.0 || best.epoch > asked.1,
		})
	}

	/// Ask `route` for the front's path: a source it already serves, or a request to its
	/// claimant. A route that materialized the path attaches without another round trip.
	fn ask(&self, route: u64) -> Ask {
		ask(&self.shared, &self.path, route)
	}
	/// Register `source`, from the route's `identity` and epoch when asked, under a fresh id.
	fn register(&mut self, source: broadcast::Consumer, identity: (Identity, u64)) -> u64 {
		let id = self.next_source;
		self.next_source += 1;
		self.sources.insert(id, source);
		self.identities.insert(id, identity);
		id
	}

	/// Whether an answer the alternate `route` gave for `asked` would serve another identity
	/// than the front's: the route moved off it, or the front resolved another.
	fn alternate_stale(&self, route: u64, asked: &(Identity, u64)) -> bool {
		let table = self.shared.read();
		let entry = table.routes.covering(&self.path).find(|entry| entry.id == route);
		entry.is_none_or(|entry| entry.identity != asked.0)
			|| self.resolved.as_ref().is_some_and(|resolved| *resolved != asked.0)
	}

	/// Wait for the next thing to happen, the one place the front parks.
	fn poll_step(&mut self, waiter: &kio::Waiter) -> Poll<FrontStep> {
		if let Fallback::Pending { answer, .. } = &self.fallback {
			if self.watch.poll_changed(waiter, self.seen).is_ready() {
				return Poll::Ready(FrontStep::Table);
			}
			if let Poll::Ready(answer) = answer.poll(waiter, |state| match &**state {
				Some(result) => Poll::Ready(result.clone()),
				None => Poll::Pending,
			}) {
				return Poll::Ready(FrontStep::Answer(
					answer.unwrap_or(Answer::Rejected(Error::Stream(crate::StreamError::Unroutable))),
				));
			}
		}
		if let Poll::Ready(Ok(request)) = self.dynamic.poll_routed(waiter) {
			return Poll::Ready(FrontStep::Assigned(Box::new(request)));
		}
		if let Some(upstream) = &self.upstream
			&& let Poll::Ready(result) = upstream.pending.poll(waiter, |p| match &p.resolved {
				Some(result) => Poll::Ready(result.clone()),
				None => Poll::Pending,
			}) {
			return Poll::Ready(FrontStep::Resolved(match result {
				Ok(resolved) => resolved,
				// The queue died unresolved (its handler dropped): the route
				// could not serve.
				Err(_closed) => Err(Error::Stream(crate::StreamError::Unroutable)),
			}));
		}
		for (route, upstream) in &self.alternate_upstreams {
			if let Poll::Ready(result) = upstream.pending.poll(waiter, |p| match &p.resolved {
				Some(result) => Poll::Ready(result.clone()),
				None => Poll::Pending,
			}) {
				return Poll::Ready(FrontStep::AlternateResolved(
					*route,
					result.unwrap_or(Err(Error::Stream(crate::StreamError::Unroutable))),
				));
			}
		}
		for id in self.front.alternate_sources() {
			if self
				.sources
				.get(&id)
				.is_some_and(|source| source.poll_closed(waiter).is_ready())
			{
				return Poll::Ready(FrontStep::SourceClosed(id));
			}
		}
		// The listing first: a source ends its listing before it closes, so this forwards
		// the tracks it finished last before its close detaches it.
		match &mut self.listing {
			None => {
				if self.front.serving().is_some() && matches!(self.lister.poll_wanted(waiter), Poll::Ready(Ok(()))) {
					return Poll::Ready(FrontStep::Listing);
				}
			}
			Some(state) => {
				if self.lister.poll_unwanted(waiter).is_ready() {
					return Poll::Ready(FrontStep::Unlisted);
				}
				if state.source != self.front.serving()
					|| matches!(state.reader, ListingReader::Failed { asked } if asked != self.front.news())
				{
					return Poll::Ready(FrontStep::Listing);
				}
				if let ListingReader::Reading { tracks, .. } = &mut state.reader
					&& let Poll::Ready(result) = tracks.poll_next_update(waiter)
				{
					return Poll::Ready(FrontStep::Listed(result));
				}
			}
		}
		if let Some(id) = self.front.serving()
			&& let Some(source) = self.sources.get(&id)
			&& source.poll_closed(waiter).is_ready()
		{
			return Poll::Ready(FrontStep::SourceClosed(id));
		}
		while let Poll::Ready(Ok(name)) = self.ready.poll_pop(waiter) {
			let Some(io) = self.tracks.get_mut(&name) else { continue };
			io.ready.popped();
			let waker = Waker::from(io.ready.clone());
			let step = io.park.poll(&Context::from_waker(&waker), |waiter| {
				if let Some(asked) = &mut io.query {
					if asked.info.is_none()
						&& let Poll::Ready(result) = asked.query.poll(waiter)
					{
						match result {
							Ok(info) => asked.info = Some(info),
							Err(err) => return Poll::Ready(FrontStep::Info(name.clone(), asked.source, Err(err))),
						}
					}
					// An awaited copy follows the readers, or it may never send the group
					// they now want. That holds before its info too: a subscription joining
					// after the query went out (a bounded one sent with its info request)
					// reaches the copy now, not only once the info it waits on arrives. The
					// readers of an ended track stay on the copy it ended on, so one rerouted
					// for its group reads subscribes nothing.
					if !matches!(io.logical, Logical::Ended) {
						follow_demand(&mut asked.sub, Some(&asked.copy), &io.weak, &io.routes, waiter);
					}
					// While another copy may still deliver, a matching replacement answers only
					// once it delivers or ends: one failing first refuses, and that copy keeps
					// serving. Different metadata is refused at once. An ended track's readers
					// stay on its last copy, so a copy rerouted for its group reads answers with
					// its info alone: it may never deliver anything unasked.
					if let Some(info) = &asked.info
						&& (matches!(io.logical, Logical::Ended)
							|| io
								.copy
								.as_ref()
								.is_none_or(|(_, copy, _)| copy.poll_complete(waiter).is_ready())
							|| matches!(&io.logical, Logical::Accepted(accepted) if accepted.info() != info)
							|| asked.copy.poll_grouped(waiter).is_ready()
							|| asked.copy.poll_complete(waiter).is_ready())
					{
						return Poll::Ready(FrontStep::Info(name.clone(), asked.source, Ok(info.clone())));
					}
				}
				follow_demand(&mut io.held, None, &io.weak, &io.routes, waiter);
				// Settled once the copy closes: a group still open below a declared end is
				// owed until then, and a session closing first means it never came.
				if let Some((source, copy, _)) = &io.copy
					&& copy.poll_closed(waiter).is_ready()
				{
					let result = match copy.poll_complete(&kio::Waiter::noop()) {
						Poll::Ready(result) => result,
						Poll::Pending => {
							// A channel cannot reopen after poll_closed reported its end.
							debug_assert!(false, "closed copy did not report completion");
							Err(Error::Stream(crate::StreamError::Cancel))
						}
					};
					let delivered = copy.written() > io.reached;
					return Poll::Ready(FrontStep::Ended(name.clone(), *source, result, delivered));
				}
				// The readers' budget as it stands, which their edits move. Only a payload
				// subscription opens a standby or makes the track a probe of the judge: a fetch or a
				// downstream standby's info lookup holds the track without one, and gets neither,
				// and a metadata track never has a standby.
				let widest = match (&io.watch, &self.judging) {
					(None, None) => None,
					(None, Some(_)) if name.meta.is_some() => None,
					_ => io.weak.poll_budget(waiter),
				};
				let copy = io.copy.as_ref().map(|(_, copy, _)| copy);
				let standby = match (&mut io.watch, widest) {
					(None, _) => None,
					(Some(watch), None) => {
						watch.standby = None;
						None
					}
					(Some(watch), Some(widest)) => {
						let budget = super::standby::budget(widest);
						let standby = match &mut watch.standby {
							Some(standby) => standby,
							None => watch
								.standby
								.insert(watch.open(&name, &self.sources, budget, &self.timers)),
						};
						// What it reported so far, so the sweep sees a frame owed as soon as it arrived.
						standby.observe(copy, budget, waiter);
						let watched = super::rival::Watched {
							route: watch.route,
							sent: watch.sent,
							accepted: standby.accepted(),
						};
						Some((watched, standby))
					}
				};
				// Before the standby's verdict, so a route it watched a full budget counts before
				// its own patience moves it on: the sweep the judge asked of it.
				if io.sweep.sync()
					&& let Some(widest) = widest
					&& name.meta.is_none()
				{
					let owes = standby.as_ref().is_some_and(|(_, standby)| standby.owes());
					let watching = standby.as_ref().map(|(watched, _)| *watched);
					let routes = self.front.standby_candidates(&name);
					let budget = super::standby::budget(widest);
					if (io
						.sweep
						.poll_move(&routes, watching, owes, budget, &self.timers, waiter))
					.is_ready()
					{
						return Poll::Ready(FrontStep::Sweep(name.clone()));
					}
				}
				if let Some((watched, standby)) = standby
					&& let Some(widest) = widest
				{
					let budget = super::standby::budget(widest);
					// While a sweep waits for the route to answer, the standby stays there that long.
					let settle = (io.sweep.examining() && watched.accepted.is_none())
						.then(|| watched.sent.saturating_add(super::rival::setup(budget)));
					if let Poll::Ready(verdict) = standby.poll(copy, budget, settle, waiter) {
						return Poll::Ready(FrontStep::Standby(name.clone(), verdict));
					}
				}
				// After the standby, as it stands once it read its reports.
				if let Some(judging) = &self.judging
					&& name.meta.is_none()
				{
					let probe = widest.map(|_| {
						let owes = (io.watch.as_ref())
							.and_then(|watch| watch.standby.as_ref())
							.is_some_and(super::standby::Standby::owes);
						(io.copy.as_ref().map(|(_, copy, _)| copy), owes, io.sweep.swept())
					});
					judging.sync(&name.name, (&io.weak, &io.sweep.asked, &io.ready), self.horizon, probe);
				}
				// Watch the demand edge in whichever direction is unmet (`TrackIo::read`).
				// Only `Pending` parks, so an answer steps and the handler looks again,
				// polling anew when nothing changed. Any other closed track is unread: it owes
				// one `Unwanted` if recorded read, and is no edge after.
				let edge = match (io.routes.moves(), io.wanted) {
					(true, wanted) => io.weak.poll_held_changed(waiter, wanted).is_ready(),
					(false, true) => io.weak.poll_unwanted(waiter).is_ready(),
					(false, false) => matches!(io.weak.poll_wanted(waiter), Poll::Ready(Ok(()))),
				};
				if edge {
					return Poll::Ready(FrontStep::Demand(name.clone()));
				}
				Poll::Pending
			});
			if let Poll::Ready(step) = step {
				// A ready answer did not park on its next edge. Revisit this track
				// once the machine has consumed the event and applied its actions.
				io.ready.wake_by_ref();
				return Poll::Ready(step);
			}
		}
		// The same for whoever holds the broadcast itself.
		let edge = match self.held {
			true => self.broadcast.poll_unheld(waiter),
			false => self.broadcast.poll_held(waiter),
		};
		match edge {
			Poll::Ready(Ok(())) => return Poll::Ready(FrontStep::Holders),
			// Answers at once from here on, so it must end the front, not be polled again.
			Poll::Ready(Err(_)) => return Poll::Ready(FrontStep::Closed),
			Poll::Pending => {}
		}
		if self.deadline.poll(waiter).is_ready() {
			return Poll::Ready(FrontStep::Deadline);
		}
		self.watch.poll_changed(waiter, self.seen).map(|()| FrontStep::Table)
	}
}

impl kio::Task for FrontServe {
	type Output = Vec<InFlight>;

	fn poll(&mut self, waiter: &kio::Waiter) -> Poll<Vec<InFlight>> {
		loop {
			while let Some(event) = self.events.pop_front() {
				let refused = matches!(
					&event,
					Event::Resolved {
						result: Err(Refusal { standing: true, .. }),
						..
					}
				);
				let answered = match &event {
					Event::TrackInfo { track, source, .. } => Some((track.clone(), *source)),
					_ => None,
				};
				// Every transition, for telling how a front ended a track in a run that failed.
				let traced = tracing::enabled!(tracing::Level::DEBUG).then(|| format!("{event:?}"));
				let selected = matches!(event, Event::Selected { .. });
				let news = self.front.news();
				let previous = self.front.serving();
				let actions = self.front.step(event);
				let serving = self.front.serving();
				if serving != previous {
					// Route datagrams before Resolve exposes the broadcast. On later switches,
					// admit nobody between sources, even while the old claim still wins.
					self.broadcast
						.serve_datagrams_from(serving.and_then(|id| self.sources.get(&id)).cloned());
					if self.resolved.is_some()
						&& let Ok(mut pending) = self.request.write()
						&& let PendingFront::Serving(last) | PendingFront::Fallback(last) | PendingFront::Detached(last) =
							&*pending
					{
						*pending = match serving.and_then(|id| self.identities.get(&id)) {
							Some((_, epoch)) => self.fallback.serving(Incarnation(last.0.clone(), *epoch)),
							None => PendingFront::Detached(last.clone()),
						};
					}
				}
				// The table moved while the serving route still wins: news for every group
				// waiting on a route that lost it.
				if self.front.news() != news {
					for io in self.tracks.values() {
						io.routes.news();
					}
				}
				if let Some(event) = traced {
					tracing::debug!(path = %self.path, %event, ?actions, "front step");
				}
				if selected && let Some(routes) = self.alternates.1.take() {
					self.alternates.0 = routes.clone();
					self.events.push_front(Event::Alternates { routes });
					// Each probe tells the judge how many routes its standby takes turns on.
					if self.judging.is_some() {
						self.tracks.values().for_each(|io| io.ready.wake_by_ref());
					}
				}
				for action in actions {
					match action {
						Action::Reselect => {
							let event = self.select();
							self.events.push_back(event);
						}
						Action::Request { route } => {
							self.upstream = None;
							if matches!(self.fallback, Fallback::Selected(id) if id == route) {
								self.resolve_missing(route);
								continue;
							}
							let event = match self.ask(route) {
								Ask::Source(source, identity) => Event::Resolved {
									route,
									result: Ok(self.register(source, identity)),
								},
								Ask::Missing => Event::Resolved {
									route,
									result: Err(Refusal {
										err: Error::Stream(crate::StreamError::Unroutable),
										standing: false,
									}),
								},
								Ask::Refused => Event::Resolved {
									route,
									result: Err(Refusal {
										err: Error::Stream(crate::StreamError::Unroutable),
										standing: self.standing(route),
									}),
								},
								Ask::Pending(upstream) => {
									self.upstream = Some(upstream);
									continue;
								}
							};
							self.events.push_back(event);
						}
						Action::RequestAlternate { route } => {
							let result = match self.ask(route) {
								Ask::Source(source, identity) => Ok(self.register(source, identity)),
								Ask::Missing | Ask::Refused => Err(Error::Stream(crate::StreamError::Unroutable)),
								Ask::Pending(upstream) => {
									self.alternate_upstreams.insert(route, upstream);
									continue;
								}
							};
							self.events.push_back(Event::AlternateResolved { route, result });
						}
						Action::Watch {
							track: name,
							route,
							source,
							patience,
						} => {
							let Some(io) = self.tracks.get_mut(&name) else { continue };
							io.ready.wake_by_ref();
							// The route answering keeps the time the standby was sent there.
							let sent = (io.watch.as_ref())
								.filter(|watch| watch.route == route)
								.map_or_else(|| self.timers.now(), |watch| watch.sent);
							io.watch = Some(Watching {
								route,
								sent,
								source,
								patience,
								standby: None,
							});
						}
						Action::Unwatch { track: name } => {
							if let Some(io) = self.tracks.get_mut(&name) {
								// Its standby owes nothing from here on, which its probe tells.
								io.ready.wake_by_ref();
								io.watch = None;
							}
						}
						Action::Detach { source, drain } => {
							self.sources.remove(&source);
							self.identities.remove(&source);
							for io in self.tracks.values_mut() {
								if !drain && io.query.as_ref().is_some_and(|asked| asked.source == source) {
									io.query = None;
								}
								if !drain && io.staged.as_ref().is_some_and(|asked| asked.source == source) {
									io.staged = None;
								}
								// Any source leaving is rare: drop every parked shortcut rather
								// than track which source each came from.
								io.routes.unpark();
							}
						}
						Action::Resolve => {
							// The broadcast is whatever its first source serves, from the identity
							// its route had when asked.
							let Some(source) = self.front.serving() else {
								continue;
							};
							let Some((identity, epoch)) = self.identities.get(&source).cloned() else {
								continue;
							};
							self.resolved = Some(identity.clone());
							if let Ok(mut pending) = self.request.write()
								&& matches!(*pending, PendingFront::Resolving | PendingFront::Selected(_))
							{
								*pending = self.fallback.serving(Incarnation(identity, epoch));
							}
							// The identity names the routes standbys watch, which a selection
							// before it could not: read them now, not on the table's next change.
							if self.front.standby() {
								self.join_judge();
								let event = self.select();
								self.events.push_back(event);
							}
						}
						Action::Query { track: name, source } => {
							let Some(io) = self.tracks.get_mut(&name) else { continue };
							io.ready.wake_by_ref();
							let closing = self.sources.get(&source).is_some_and(|s| s.is_closing());
							match self.sources.get(&source).map(|s| source_track(s, &name)) {
								Some(Ok(lookup)) => {
									// Subscribe before the query exposes upstream demand, and query
									// that same identity even if the broadcast changes meanwhile.
									let sub = io
										.weak
										.subscription()
										.map(|(demand, subscribers)| io.routes.subscribe(&lookup, demand, subscribers));
									let query = match &sub {
										Some(sub) => sub.info(),
										None => lookup.info().into_inner(),
									};
									let copy = query.track();
									io.query = Some(Asked {
										source,
										staged: io.routes.stage(copy.clone()),
										copy,
										query,
										info: None,
										sub,
									});
								}
								Some(Err(unserved)) => self.events.push_back(Event::TrackInfo {
									track: name,
									source,
									closing,
									result: Err(unserved.into()),
								}),
								None => {}
							}
						}
						Action::Reroute { track: name, source } => {
							let Some(io) = self.tracks.get_mut(&name) else { continue };
							// Nothing reads it any more, so nothing would continue on the copy.
							if !io.weak.is_held() {
								continue;
							}
							io.ready.wake_by_ref();
							let closing = self.sources.get(&source).is_some_and(|s| s.is_closing());
							let lookup = match self.sources.get(&source).map(|s| source_track(s, &name)) {
								Some(Ok(lookup)) => lookup,
								// Refused before any lookup, as a query would be: the front judges
								// it the same way, so a held fetch is not left waiting on it.
								Some(Err(unserved)) => {
									self.events.push_back(Event::TrackInfo {
										track: name,
										source,
										closing,
										result: Err(unserved.into()),
									});
									continue;
								}
								None => continue,
							};
							// No subscription: the track is over, and a read that continues on the
							// copy asks it for what it needs.
							let query = lookup.info().into_inner();
							let copy = query.track();
							io.query = Some(Asked {
								source,
								staged: io.routes.stage(copy.clone()),
								copy,
								query,
								info: None,
								sub: None,
							});
						}
						Action::Conclude { track: name } => {
							let Some(io) = self.tracks.get_mut(&name) else { continue };
							io.ready.wake_by_ref();
							io.routes.conclude();
							io.query = None;
							io.staged = None;
						}
						Action::Splice { track: name, source } => {
							let Some(io) = self.tracks.get_mut(&name) else { continue };
							let Some(asked) = io.staged.take() else {
								continue;
							};
							if asked.source != source {
								continue;
							}
							io.splice(asked);
						}
						Action::Park { track: name } => {
							let Some(io) = self.tracks.get_mut(&name) else { continue };
							io.ready.wake_by_ref();
							// Drop the copy so its source goes idle at once. A returning
							// reader gets a fresh one, so nothing cached can be stale.
							io.routes.park();
							io.query = None;
							io.staged = None;
							io.copy = None;
							io.held = None;
						}
						Action::Forget { track: name } => {
							// A reader that looked the track up since the machine decided keeps
							// it, as does one still holding it once it finished. Feed its `Wanted`
							// edge here: the demand poll only sees the current level, so a reader
							// gone before the next poll would otherwise leave the track unread
							// with no linger armed.
							if let Some(io) = self.tracks.get_mut(&name)
								&& (!io.weak.abort_unwanted(Error::Stream(crate::StreamError::Cancel)) || io.read())
							{
								if !io.wanted {
									io.wanted = true;
									self.events.push_back(Event::Wanted { track: name });
								}
								continue;
							}
							// Nobody reads it, so nobody follows its copy: let the route go idle.
							if let Some(io) = self.tracks.remove(&name) {
								io.routes.park();
							}
							self.retire_probe(&name);
							self.events.push_back(Event::Forgotten { track: name });
						}
						Action::Finish { track: name } => {
							if let Some(io) = self.tracks.get_mut(&name) {
								io.end(Ok(()));
							}
						}
						Action::Abort { track: name, refusal } => {
							if let Some(io) = self.tracks.get_mut(&name) {
								tracing::debug!(name = %name, err = %refusal.error(), "aborting track");
								io.end(Err(refusal));
							}
						}
						Action::Arm { at } => self.deadline.set(at),
						Action::Retire => {
							// Closing refuses every holder from here on, atomically with minting
							// one: a request that joined first keeps the front, and one after
							// finds it closed and mints a fresh one.
							let event = match self.broadcast.close_unheld() {
								true => Event::Retired,
								false => {
									self.held = true;
									Event::Held
								}
							};
							self.events.push_back(event);
						}
						Action::End { err } => {
							// Leave the table before anything shows the end, whatever ended the
							// front: a requester seeing it re-requests, and must mint a fresh
							// front rather than join this one again. A successor already in the
							// slot stays.
							self.shared
								.lock()
								.fronts
								.remove_if(&(self.path.clone(), self.horizon, self.pin.clone()), |front| {
									front.request.is_clone(&self.request)
								});
							if let Ok(mut pending) = self.request.write()
								&& matches!(*pending, PendingFront::Resolving | PendingFront::Selected(_))
							{
								*pending = PendingFront::Failed {
									error: err.clone(),
									refused,
								};
							}
							// Ending the broadcast only retracts it: no new requesters or
							// tracks, and a newcomer at the path gets a fresh front. Tracks
							// in flight carry on (moq-lite: retraction does not disturb
							// subscriptions already in flight): their readers follow the copy
							// they read to its end, since no front is left to replace it.
							self.broadcast.close();
							let mut in_flight = Vec::new();
							for (name, mut io) in self.tracks.drain() {
								let wanted = io.weak.is_wanted();
								let err = self.front.lost(&name).unwrap_or_else(|| err.clone());
								// A reader still waiting on its source's answer is in flight
								// too: serve it the copy it asked, so it ends as that copy does.
								let waiting = io.staged.take().or_else(|| io.query.take());
								if io.copy.is_none()
									&& wanted && let Some(asked) = waiting
								{
									io.splice(asked);
								}
								let (_, _, query) = match io.copy.take() {
									Some(copy) if wanted => copy,
									// Nothing in flight: unread, or nothing serving it.
									copy => {
										io.copy = copy;
										// A track that already ended keeps its copy, which subscribes
										// nothing any more, so a fetch still reads what it cached.
										let ended = io.routes.ended();
										io.end(Err(err.clone().into()));
										// An unread track the front has not parked yet still holds
										// its copy, which would keep its source subscribed.
										if !wanted && !ended {
											io.routes.release();
										}
										continue;
									}
								};
								io.routes.conclude();
								let TrackIo {
									weak,
									routes,
									logical,
									held,
									..
								} = io;
								in_flight.push(InFlight {
									weak,
									routes,
									end: err.clone(),
									logical,
									query,
									held,
								});
							}
							return Poll::Ready(in_flight);
						}
					}
				}
				let front = &self.front;
				self.alternate_upstreams
					.retain(|route, _| front.asking_alternate(*route));
				// The machine stopped asking the route this request went to, by asking another or
				// giving the switch up: drop it, so its claimant learns nobody waits on it.
				if self
					.upstream
					.as_ref()
					.is_some_and(|asked| self.front.asking() != Some(asked.route))
				{
					self.upstream = None;
				}
				// A staged copy the machine did not splice was refused or is no longer wanted:
				// let it go, or its source stays subscribed for nobody.
				if let Some((name, source)) = answered
					&& let Some(io) = self.tracks.get_mut(&name)
					&& io.staged.as_ref().is_some_and(|asked| asked.source == source)
				{
					io.staged = None;
				}
			}

			let mut park = std::mem::take(&mut self.park);
			let Poll::Ready(step) = park.poll(&waiter.context(), |waiter| self.poll_step(waiter)) else {
				self.park = park;
				return Poll::Pending;
			};

			let event = match step {
				FrontStep::Assigned(request) => {
					let (request, routes) = *request;
					let name = request.key().clone();
					let track_ready = crate::util::QueueWake::new(name.clone(), self.ready.clone());
					track_ready.wake_by_ref();
					self.tracks.insert(
						name.clone(),
						TrackIo {
							ready: track_ready,
							park: Default::default(),
							weak: request.weak(),
							logical: Logical::Requested(request),
							routes,
							query: None,
							staged: None,
							copy: None,
							reached: None,
							held: None,
							wanted: false,
							watch: None,
							sweep: Sweeping::new(&self.timers),
						},
					);
					// A track replacing one by its name is a new probe: the judge weighs its readers,
					// not the ones the old one had.
					self.retire_probe(&name);
					Event::TrackAssigned {
						track: name,
						now: self.timers.now(),
					}
				}
				FrontStep::Answer(answer) => {
					let Fallback::Pending { route, .. } = std::mem::replace(&mut self.fallback, Fallback::Idle) else {
						unreachable!("only pending resolvers answer")
					};
					self.fallback = Fallback::Selected(route);
					let result = match answer {
						Answer::Source(source, identity) if !source.is_closed() => {
							Ok(self.register(source, (identity, 0)))
						}
						Answer::Rejected(err) => Err(err),
						// A replacement can disconnect before the directory catches up,
						// including between the callback and this poll. Only existing
						// readers have a stream to resume on the next directory change.
						_ if self.resolved.is_some() => {
							self.fallback = Fallback::Waiting(route);
							continue;
						}
						Answer::Source(..) => Err(Error::Stream(crate::StreamError::Unroutable)),
						#[cfg(feature = "async")]
						Answer::Disconnected(err) => Err(err),
					}
					.map_err(|err| Refusal { err, standing: true });
					Event::Resolved { route, result }
				}
				FrontStep::Resolved(result) => {
					let Some(FrontUpstream {
						route,
						asked,
						renewals,
						asked_renewals,
						..
					}) = self.upstream.take()
					else {
						continue;
					};
					// Counted rather than read off the request, which an answer just before
					// the change already took out of the queue, and rather than compared by
					// identity, which may have come back since.
					let released = renewals.load(Ordering::Acquire) != asked_renewals;
					match result {
						// An identity change released the request, the route moved to another
						// identity, or another won the path, while the request was in flight:
						// ask again rather than resolve requesters onto a broadcast that is
						// already replaced.
						_ if released => Event::Resolved {
							route,
							result: Err(Refusal {
								err: Error::Stream(crate::StreamError::Unroutable),
								standing: false,
							}),
						},
						Ok(_) if self.stale(route, &asked) => Event::Resolved {
							route,
							result: Err(Refusal {
								err: Error::Stream(crate::StreamError::Unroutable),
								standing: false,
							}),
						},
						Ok(source) => Event::Resolved {
							route,
							result: Ok(self.register(source, asked)),
						},
						Err(err) => Event::Resolved {
							route,
							result: Err(Refusal {
								err,
								standing: self.standing(route),
							}),
						},
					}
				}
				FrontStep::SourceClosed(source) => Event::SourceClosed { source },
				FrontStep::AlternateResolved(route, result) => {
					let Some(FrontUpstream {
						asked,
						renewals,
						asked_renewals,
						..
					}) = self.alternate_upstreams.remove(&route)
					else {
						continue;
					};
					let released = renewals.load(Ordering::Acquire) != asked_renewals;
					let result = match result {
						_ if released => Err(Error::Stream(crate::StreamError::Unroutable)),
						Ok(_) if self.alternate_stale(route, &asked) => {
							Err(Error::Stream(crate::StreamError::Unroutable))
						}
						Ok(source) => Ok(self.register(source, asked)),
						Err(err) => Err(err),
					};
					Event::AlternateResolved { route, result }
				}
				FrontStep::Sweep(track) => Event::Sweep { track },
				FrontStep::Standby(track, super::standby::Verdict::Lagged) => Event::Lagged { track },
				FrontStep::Standby(track, super::standby::Verdict::Quiet) => Event::Quiet { track },
				FrontStep::Info(name, source, result) => {
					let Some(io) = self.tracks.get_mut(&name) else { continue };
					let Some(asked) = io.query.take() else { continue };
					// An aborted copy with history still splices, so its readers drain that
					// history before the outcome, as local readers do. One reaching no further
					// than the copies that already failed here, nothing at all on a fresh track,
					// is a refusal, which leaves a draining incumbent serving. The refusal the
					// copy holds says whether its source has no such track.
					let refused = |err: Error| asked.query.refusal().unwrap_or_else(|| err.into());
					let result = match result {
						Ok(info) => match asked.copy.poll_complete(&kio::Waiter::noop()) {
							Poll::Ready(Err(err)) if asked.copy.written() <= io.reached => Err(refused(err)),
							_ => Ok(info),
						},
						Err(err) => Err(refused(err)),
					};
					// Read after the copy's outcome: a subscriber closes a source before it fails
					// that source's copies, so a failure seen above is already reflected here.
					let closing = self.sources.get(&source).is_some_and(|s| s.is_closing());
					// Staged only while the track has a reader, or a read holds the finished
					// track: without one the machine will not splice, and a held copy would
					// keep the source subscribed.
					if let Ok(info) = &result
						&& (io.wanted || io.routes.ended())
					{
						io.staged = Some(Asked {
							info: Some(info.clone()),
							..asked
						});
					}
					Event::TrackInfo {
						track: name,
						source,
						closing,
						result,
					}
				}
				FrontStep::Ended(name, source, result, delivered) => {
					let closing = self.sources.get(&source).is_some_and(|s| s.is_closing());
					let Some(io) = self.tracks.get_mut(&name) else { continue };
					if let Some((_, copy, _)) = io.copy.take()
						&& result.is_err()
					{
						io.reached = io.reached.max(copy.written());
					}
					io.held = None;
					// A copy that failed may have failed with its route, which the table can
					// already have replaced: the front takes that change first, so it fails over
					// to the replacement rather than giving up on the route that died.
					if result.is_err() && self.watch.poll_changed(&kio::Waiter::noop(), self.seen).is_ready() {
						let selected = self.select();
						self.events.push_back(selected);
					}
					Event::TrackEnded {
						track: name,
						source,
						closing,
						result,
						delivered,
					}
				}
				FrontStep::Demand(name) => {
					let Some(io) = self.tracks.get_mut(&name) else { continue };
					// Read again: the edge may have flipped back since it fired, and the next
					// wait parks on it.
					if io.read() == io.wanted {
						continue;
					}
					io.wanted = !io.wanted;
					// Nothing will be spliced now: let go of the copies a query holds, or the
					// source stays subscribed with nobody reading. An ended track's query is a
					// reroute for the reads still holding it, which subscribes nothing: finishing
					// is what closes the track, so its edge may come only after the reroute.
					if !io.wanted && !io.routes.ended() {
						io.query = None;
						io.staged = None;
					}
					match io.wanted {
						true => Event::Wanted { track: name },
						false => Event::Unwanted {
							track: name,
							now: self.timers.now(),
						},
					}
				}
				FrontStep::Holders => {
					// Read again: the edge may have flipped back since it fired.
					if self.broadcast.is_held() == self.held {
						continue;
					}
					self.held = !self.held;
					match self.held {
						true => Event::Held,
						false => Event::Unheld,
					}
				}
				FrontStep::Closed => Event::Retired,
				FrontStep::Deadline => {
					// Cleared here so a fired deadline cannot keep firing; the machine
					// re-arms what is still parked.
					self.deadline.set(None);
					Event::Deadline { now: self.timers.now() }
				}
				FrontStep::Table => self.select(),
				FrontStep::Listing => {
					// A route claiming a prefix names no broadcast, so a path it serves on request
					// has no inventory to list, also where a claim limited to exact paths is filed
					// beneath its prefix. A claim a grant clipped to a prefix beneath it names the
					// broadcast at that prefix, as on a route filed there.
					let covering = self.front.serving_route().is_some_and(|route| {
						self.shared
							.read()
							.routes
							.covering(&self.path)
							.find(|entry| entry.id == route)
							.is_some_and(|entry| {
								(entry.below > 0 && !entry.exact.is_whole()) || entry.prefix != self.path
							})
					});
					if covering {
						self.listing = None;
						self.lister.abort(Error::Stream(crate::StreamError::NotFound));
						continue;
					}
					let state = self.listing.get_or_insert_default();
					state.abandon(&self.lister);
					state.source = self.front.serving();
					state.open(
						state.source.and_then(|id| self.sources.get(&id)),
						self.front.news(),
						false,
					);
					continue;
				}
				FrontStep::Unlisted => {
					self.listing = None;
					self.lister.clear();
					continue;
				}
				FrontStep::Listed(result) => {
					let Some(state) = &mut self.listing else { continue };
					let ListingReader::Reading { asked, partial, .. } = &mut state.reader else {
						continue;
					};
					// The lister refuses only once the broadcast ended, which ends the front too.
					match result {
						Ok(Some(broadcast::TracksEvent::Added { name, info })) => {
							let key = (info.kind(), name);
							let added = match partial {
								Some(answer) => answer.names.insert(key.clone()) && !state.listed.contains(&key),
								None => state.listed.insert(key.clone()),
							};
							if added {
								let _ = self.lister.add(key.1, info);
							}
						}
						Ok(Some(broadcast::TracksEvent::Removed { kind, name })) => {
							state.unlist(kind, name.clone());
							let _ = self.lister.remove(kind, name);
						}
						Ok(Some(broadcast::TracksEvent::Finished { kind, name })) => {
							state.unlist(kind, name.clone());
							let _ = self.lister.finish(kind, name);
						}
						// This stream keeps its names and sends deltas through recovery.
						Ok(Some(broadcast::TracksEvent::Incomplete)) => self.lister.unsync(),
						Ok(Some(broadcast::TracksEvent::Synced)) => {
							if let Some(answer) = partial.take() {
								for (kind, name) in state.listed.difference(&answer.names) {
									let _ = self.lister.remove(*kind, name.clone());
								}
								state.listed = answer.names;
							}
							self.lister.synced();
						}
						Ok(None) => state.abandon(&self.lister),
						// A route failure can beat its withdrawal. Let a replacement
						// reconcile the last complete inventory or the front end it.
						Err(err) if err.unroutable() || err.closing() => {
							let asked = *asked;
							state.abandon(&self.lister);
							state.reader = ListingReader::Failed { asked };
						}
						// A stream reset need not move the route. Retry once per
						// setup, including the first, then surface a repeated failure.
						Err(err) if err.transient() && !partial.as_ref().is_some_and(|answer| answer.retried) => {
							state.abandon(&self.lister);
							state.open(
								state.source.and_then(|id| self.sources.get(&id)),
								self.front.news(),
								true,
							);
						}
						Err(err) => {
							self.listing = None;
							self.lister.abort(err);
						}
					}
					continue;
				}
			};
			self.events.push_back(event);
		}
	}
}

/// The announced routes, keyed by prefix: a trie with one node per path
/// segment. Every question about a path walks its segments, so the cost of an
/// announcement, a cursor registration, or a request is bounded by the tree
/// around that path and never by the size of the table.
#[derive(Default)]
struct RouteTable {
	root: RouteNode,
	/// The identities demoted at each path; see [`OriginState::demote`]. Empty unless a front
	/// with standbys on proved one silent, so ranking costs nothing for them otherwise.
	demoted: HashMap<Path, Vec<Demotion>>,
	/// Whether a route change lifted or rewrote a verdict since the last sync: a verdict falls
	/// back past a live identity a cursor cannot see to one it can, so every cursor beneath
	/// ranks again, even one that cannot see the route that changed.
	reconciled: bool,
	/// How many routes it holds.
	len: usize,
	/// What changed among the routes of identities limited to exact paths, for the sessions
	/// judging their claims ([`Consumer::serves`]).
	limited: limited::Changes,
}

/// An identity proven silent at a path while another, proven live there, advanced; see
/// [`OriginState::demote`].
struct Demotion {
	silent: Identity,
	live: Identity,
	/// The newest epoch of `silent` among its live routes announced at the path itself when it
	/// was proven silent, the tier a judge serves: a newer one there, its publisher restarted, is
	/// heard afresh. A claim covering the path from above keeps epochs of its own.
	epoch: u64,
}

/// One prefix in the [`RouteTable`]: what is announced exactly there, which
/// cursors hang there, and the prefixes one segment below.
#[derive(Default)]
struct RouteNode {
	/// Routes announced exactly at this prefix.
	entries: Entries,
	/// Cursors with an interest head at this prefix (see [`TableCursor::heads`]).
	cursors: Vec<ConsumerId>,
	/// Cursors at this node or below. An announcement walks only the subtrees
	/// that hold one, so a deep table of routes nobody watches costs nothing.
	cursors_below: usize,
	/// Who is waiting on the routes covering this prefix: the fronts serving it
	/// and the requesters parked on it (see [`Watch`]).
	watches: Vec<(u64, WatchProducer)>,
	/// Watches at this node or below, so a route change walks only the subtrees
	/// holding one.
	watches_below: usize,
	/// Snapshots in flight at exactly this prefix; see [`Snapshot`].
	snapshots: Vec<SnapshotEntry>,
	/// Snapshots at this node or below, so a cursor registering walks only the
	/// subtrees holding one.
	snapshots_below: usize,
	/// Readers asking sessions to discover routes at or beneath exactly this
	/// prefix; see [`Interest`].
	interests: usize,
	/// Interests at this node or below, so finding the narrower ones a change
	/// covers or uncovers walks only the subtrees holding one.
	interests_below: usize,
	/// The routes above this prefix as cursors rooted exactly here rank them, while one is.
	rooted: Option<Box<Rooted>>,
	/// Cursor roots at this node or below, so a route change finds the ones it ranks
	/// beneath it walking only the subtrees holding one.
	roots_below: usize,
	children: HashMap<String, RouteNode>,
}

/// The best live routes filed above a cursor root, in the order its root row ranks them (see
/// [`RouteTable::best_at_root`]). That order hashes the root, not the prefix each route is filed
/// at, so the routes cannot share their own node's ranking. Each root keeps the front of its own,
/// updated as a route arrives, changes, or leaves, so a cursor's root row costs work in the routes
/// ranked ahead of its winner, never in every route stacked above it.
///
/// Only the front, at most [`Rooted::DEPTH`] rows, so what a root retains is bounded however
/// many routes are stacked above it and however many distinct roots a session's cursors name.
/// It refills from a scan of the routes above once a departure empties it, and a root row whose
/// winner lies past it scans them too; a winner usually leads, so both are rare.
struct Rooted {
	/// The absolute root.
	root: Path,
	/// The cursors rooted here.
	cursors: usize,
	/// The best live routes above the root by [`Rooted::key`], each with how deep it is filed:
	/// always the first `ranked.len()` of them all.
	ranked: BTreeSet<(RootKey, usize)>,
	/// How many live routes above the root rank behind `ranked`, left out of it.
	unranked: usize,
}

/// How a root row ranks a route filed above the root: the most specific claim, then one that
/// serves the root, then [`route_order`] resolving it. Lower wins.
type RootKey = (Reverse<usize>, bool, RouteOrder);

impl Rooted {
	fn key(root: &Path, entry: &RouteEntry) -> RootKey {
		(
			Reverse(entry.specificity()),
			!entry.serves(root),
			route_order(root, entry),
		)
	}

	/// The most rows a root keeps: enough that a root row's winner is almost always among them.
	const DEPTH: usize = 16;

	/// The front of the live routes above `root`, ranked afresh.
	fn rank(table: &RouteTable, root: &Path, cursors: usize) -> Self {
		let mut rooted = Self {
			root: root.clone(),
			cursors,
			ranked: BTreeSet::new(),
			unranked: 0,
		};
		for (depth, entries) in table.ancestors(root).enumerate() {
			for entry in entries.iter() {
				rooted.insert(depth, entry);
			}
		}
		rooted
	}

	/// File `entry`, `depth` segments deep, if live.
	fn insert(&mut self, depth: usize, entry: &RouteEntry) {
		if !entry.live() {
			return;
		}
		let row = (Self::key(&self.root, entry), depth);
		// Behind the whole front while routes are left out, one of those may rank ahead of it.
		if self.unranked > 0 && self.ranked.last().is_none_or(|last| row > *last) {
			self.unranked += 1;
			return;
		}
		self.ranked.insert(row);
		if self.ranked.len() > Self::DEPTH {
			self.ranked.pop_last();
			self.unranked += 1;
		}
	}

	/// Undo [`Self::insert`] of `entry`, as it was filed.
	fn remove(&mut self, depth: usize, entry: &RouteEntry) {
		if entry.live() && !self.ranked.remove(&(Self::key(&self.root, entry), depth)) {
			self.unranked -= 1;
		}
	}

	/// Whether the front is empty while routes rank behind it: it must be ranked afresh.
	fn drained(&self) -> bool {
		self.ranked.is_empty() && self.unranked > 0
	}
}

/// One identity's routes at a prefix, and their newest epoch, so a route at it is known
/// unsuperseded without a scan of the others.
#[derive(Default)]
struct Identified {
	ids: BTreeSet<u64>,
	/// The newest epoch among the routes, live or not.
	newest: u64,
	/// How many routes hold [`Self::newest`].
	at_newest: usize,
}

/// The routes announced at one prefix, indexed so that a route arriving, changing, or
/// leaving costs work in what it changes, never in every route held there: a peer may
/// stack as many claims at one path as its announce cap allows.
#[derive(Default)]
struct Entries {
	/// Every route, by id.
	by_id: BTreeMap<u64, RouteEntry>,
	/// The live routes in the order a cursor presenting this prefix ranks them (see
	/// [`Entries::ranking`]).
	ranked: BTreeSet<Ranking>,
	/// The live `node.is_none()` routes in [`Self::ranking`] order, so `NodeFilter::Own`
	/// cursors never walk stacked lite-07 claims at the same prefix.
	own_ranked: BTreeSet<Ranking>,
	/// Every route by identity: the epochs and closest ways that rank a route are among
	/// its identity's.
	identities: HashMap<Identity, Identified>,
	/// The live routes by the last hop of their chain: the peer they came from.
	senders: HashMap<Hop, BTreeSet<u64>>,
	/// Every route by each hop of its chain: the ones a withdrawal through a hop marks stale.
	hops: HashMap<Hop, BTreeSet<u64>>,
	/// How many routes each announcing session (`via`) sent, so a split horizon finds whether one
	/// came from a peer without a scan of them all.
	vias: HashMap<Hop, usize>,
	/// How many routes a handler's job serves.
	jobs: usize,
	/// TEMPORARY MIGRATION (lite-06 -> lite-07): count of pre-lite-07 peer transit routes
	/// (`node.is_none() && link != Link::Local && link != Link::Upstream`).
	legacy_peer: usize,
	/// TEMPORARY MIGRATION (lite-06 -> lite-07): count of pre-lite-07 upstream transit routes
	/// (`node.is_none() && link == Link::Upstream`).
	legacy_upstream: usize,
	/// TEMPORARY MIGRATION (lite-06 -> lite-07): indexed live/available exported lite-07 dominators
	/// at this prefix, so dominance checks and wakeups never scan all routes at a prefix.
	dominators: Option<Box<Dominators>>,
}

/// TEMPORARY MIGRATION (lite-06 -> lite-07): summary of one eligible lite-07 dominator.
#[derive(Clone, Copy, PartialEq, Eq)]
struct DominatorSummary {
	upstream_visible: bool,
	above: u8,
	kind: DominatorKind,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum DominatorKind {
	/// Real (non-minted) lite-07 claim (0 lite-06 hops): dominates any legacy transit
	/// route with `entry_priority >= priority`. Because lite-06 carries no `Identity`,
	/// a real lite-07 claim at the same path intentionally suppresses remote lite-06
	/// transit routes until it becomes unavailable.
	Real { priority: Reverse<Priority> },
	/// Minted lite-07 claim: dominates matching-origin legacy transit routes on
	/// `(Reverse(priority), lite06_hops, cost)` and anonymous-only ones on `(Reverse(priority), cost)`.
	Minted {
		first_hop: Option<u64>,
		hop_rank: (Reverse<Priority>, usize, Cost),
		anon_rank: (Reverse<Priority>, Cost),
	},
}

impl DominatorSummary {
	fn of(entry: &RouteEntry) -> Option<Self> {
		let node = entry.node?;
		// Only the claimant's exported way, the one the route layer sends on ([`dominated_by`]).
		if !entry.lane.exported || !entry.live() || !entry.available || !entry.authorizes_subtree() {
			return None;
		}
		let priority = Reverse(entry.link_priority());
		let kind = match entry.identity.is_minted() {
			false => DominatorKind::Real { priority },
			true => DominatorKind::Minted {
				first_hop: first_identified_hop(&entry.hops),
				hop_rank: (priority, lite06_hops_before(&entry.hops, node.relay.get()), entry.cost),
				anon_rank: (priority, entry.cost),
			},
		};
		Some(Self {
			upstream_visible: upstream_visible(entry),
			above: entry.lane.above,
			kind,
		})
	}
}

/// TEMPORARY MIGRATION (lite-06 -> lite-07): per-prefix index of eligible lite-07 dominators.
#[derive(Default)]
struct Dominators {
	/// `[1]` = every claimant's exported way a scoped upstream is told ([`upstream_visible`];
	/// dominates both peer and upstream legacy routes); `[0]` = every other exported way
	/// (dominates `Link::Upstream` legacy routes only).
	buckets: [DominatorBucket; 2],
	count: usize,
}

type DominatorRanks<K> = BTreeMap<u8, BTreeMap<K, usize>>;
type MintedHopRank = (Reverse<Priority>, usize, Cost);

#[derive(Default)]
struct DominatorBucket {
	real: DominatorRanks<Reverse<Priority>>,
	minted_by_hop: HashMap<u64, DominatorRanks<MintedHopRank>>,
	minted_any: DominatorRanks<(Reverse<Priority>, Cost)>,
}

impl Dominators {
	fn add_rank<K: Ord>(by_above: &mut BTreeMap<u8, BTreeMap<K, usize>>, above: u8, key: K) {
		*by_above.entry(above).or_default().entry(key).or_default() += 1;
	}

	fn remove_rank<K: Ord>(by_above: &mut BTreeMap<u8, BTreeMap<K, usize>>, above: u8, key: &K) {
		let Some(ranks) = by_above.get_mut(&above) else {
			return;
		};
		if let Some(count) = ranks.get_mut(key) {
			*count -= 1;
			if *count == 0 {
				ranks.remove(key);
			}
		}
		if ranks.is_empty() {
			by_above.remove(&above);
		}
	}

	fn min_changed<K: Ord>(by_above: &BTreeMap<u8, BTreeMap<K, usize>>, above: u8, key: &K, added: bool) -> bool {
		let best = by_above.get(&above).and_then(BTreeMap::first_key_value);
		match added {
			true => best.is_some_and(|(min, &count)| min == key && count == 1),
			false => best.is_none_or(|(min, _)| min > key),
		}
	}

	fn insert(&mut self, summary: DominatorSummary) {
		let bucket = &mut self.buckets[usize::from(summary.upstream_visible)];
		self.count += 1;
		match summary.kind {
			DominatorKind::Real { priority } => Self::add_rank(&mut bucket.real, summary.above, priority),
			DominatorKind::Minted {
				first_hop,
				hop_rank,
				anon_rank,
			} => {
				if let Some(first) = first_hop {
					let by_above = bucket.minted_by_hop.entry(first).or_default();
					Self::add_rank(by_above, summary.above, hop_rank);
				}
				Self::add_rank(&mut bucket.minted_any, summary.above, anon_rank);
			}
		}
	}

	fn remove(&mut self, summary: DominatorSummary) {
		let bucket = &mut self.buckets[usize::from(summary.upstream_visible)];
		self.count -= 1;
		match summary.kind {
			DominatorKind::Real { priority } => Self::remove_rank(&mut bucket.real, summary.above, &priority),
			DominatorKind::Minted {
				first_hop,
				hop_rank,
				anon_rank,
			} => {
				if let Some(first) = first_hop
					&& let Some(by_above) = bucket.minted_by_hop.get_mut(&first)
				{
					Self::remove_rank(by_above, summary.above, &hop_rank);
					if by_above.is_empty() {
						bucket.minted_by_hop.remove(&first);
					}
				}
				Self::remove_rank(&mut bucket.minted_any, summary.above, &anon_rank);
			}
		}
	}

	fn affected_by(&self, summary: DominatorSummary, added: bool) -> bool {
		let bucket = &self.buckets[usize::from(summary.upstream_visible)];
		match summary.kind {
			DominatorKind::Real { priority } => Self::min_changed(&bucket.real, summary.above, &priority, added),
			DominatorKind::Minted {
				first_hop,
				hop_rank,
				anon_rank,
			} => {
				let hop_changed = first_hop.is_some_and(|first| match bucket.minted_by_hop.get(&first) {
					Some(by_above) => Self::min_changed(by_above, summary.above, &hop_rank, added),
					None => !added,
				});
				hop_changed || Self::min_changed(&bucket.minted_any, summary.above, &anon_rank, added)
			}
		}
	}

	fn dominates(&self, entry: &RouteEntry) -> bool {
		let entry_priority = Reverse(entry.link_priority());
		let entry_first = first_identified_hop(&entry.hops);
		let entry_hops = entry.hops.iter().filter(|hop| hop.id() != 0).count();
		let buckets = match entry.link == Link::Upstream {
			true => &self.buckets[..],
			false => &self.buckets[1..],
		};
		buckets.iter().any(|bucket| {
			if bucket
				.real
				.range(..=entry.lane.above)
				.any(|(_, ranks)| ranks.first_key_value().is_some_and(|(best, _)| *best <= entry_priority))
			{
				return true;
			}
			match entry_first {
				Some(first) => bucket.minted_by_hop.get(&first).is_some_and(|by_above| {
					by_above.range(..=entry.lane.above).any(|(_, ranks)| {
						ranks
							.first_key_value()
							.is_some_and(|(best, _)| *best < (entry_priority, entry_hops, entry.cost))
					})
				}),
				None => bucket.minted_any.range(..=entry.lane.above).any(|(_, ranks)| {
					ranks
						.first_key_value()
						.is_some_and(|(best, _)| *best < (entry_priority, entry.cost))
				}),
			}
		})
	}
}

/// Where a live route ranks among those at its own prefix: the most specific claim (the
/// least above it), then one that serves the prefix, then its [`route_order`].
type Ranking = (u8, bool, RouteOrder);

impl Entries {
	fn ranking(entry: &RouteEntry) -> Option<Ranking> {
		entry.live().then(|| {
			(
				entry.lane.above,
				!entry.serves(&entry.prefix),
				route_order(&entry.prefix, entry),
			)
		})
	}

	fn index(&mut self, entry: &RouteEntry) {
		if let Some(ranking) = Self::ranking(entry) {
			self.ranked.insert(ranking);
			if entry.node.is_none() {
				self.own_ranked.insert(ranking);
			}
			if let Some(sender) = entry.hops.iter().last() {
				self.senders.entry(*sender).or_default().insert(entry.id);
			}
		}
		let identified = self.identities.entry(entry.identity.clone()).or_default();
		identified.ids.insert(entry.id);
		match entry.epoch.cmp(&identified.newest) {
			std::cmp::Ordering::Greater => {
				identified.newest = entry.epoch;
				identified.at_newest = 1;
			}
			std::cmp::Ordering::Equal => identified.at_newest += 1,
			std::cmp::Ordering::Less => {}
		}
		for hop in entry.hops.iter() {
			self.hops.entry(*hop).or_default().insert(entry.id);
		}
		*self.vias.entry(entry.via).or_default() += 1;
		self.jobs += usize::from(entry.job.is_some());
		if entry.node.is_none() && entry.link != Link::Local {
			if entry.link == Link::Upstream {
				self.legacy_upstream += 1;
			} else {
				self.legacy_peer += 1;
			}
		}
		if let Some(summary) = DominatorSummary::of(entry) {
			self.dominators.get_or_insert_default().insert(summary);
		}
	}

	fn unindex(&mut self, entry: &RouteEntry) {
		fn take<K: std::hash::Hash + Eq>(map: &mut HashMap<K, BTreeSet<u64>>, key: &K, id: u64) {
			if let Some(ids) = map.get_mut(key) {
				ids.remove(&id);
				if ids.is_empty() {
					map.remove(key);
				}
			}
		}
		if let Some(ranking) = Self::ranking(entry) {
			self.ranked.remove(&ranking);
			if entry.node.is_none() {
				self.own_ranked.remove(&ranking);
			}
			if let Some(sender) = entry.hops.iter().last() {
				take(&mut self.senders, sender, entry.id);
			}
		}
		if let Some(identified) = self.identities.get_mut(&entry.identity) {
			identified.ids.remove(&entry.id);
			if identified.ids.is_empty() {
				self.identities.remove(&entry.identity);
			} else if entry.epoch == identified.newest {
				identified.at_newest -= 1;
				// The last at the newest epoch left: rank the rest, which it superseded, afresh.
				if identified.at_newest == 0 {
					let epochs = identified
						.ids
						.iter()
						.filter_map(|id| self.by_id.get(id))
						.map(|other| other.epoch);
					identified.newest = epochs.clone().max().unwrap_or_default();
					identified.at_newest = epochs.filter(|epoch| *epoch == identified.newest).count();
				}
			}
		}
		for hop in entry.hops.iter() {
			take(&mut self.hops, hop, entry.id);
		}
		if let Some(count) = self.vias.get_mut(&entry.via) {
			*count -= 1;
			if *count == 0 {
				self.vias.remove(&entry.via);
			}
		}
		self.jobs -= usize::from(entry.job.is_some());
		if entry.node.is_none() && entry.link != Link::Local {
			if entry.link == Link::Upstream {
				self.legacy_upstream -= 1;
			} else {
				self.legacy_peer -= 1;
			}
		}
		if let Some(summary) = DominatorSummary::of(entry)
			&& let Some(dominators) = &mut self.dominators
		{
			dominators.remove(summary);
			if dominators.count == 0 {
				self.dominators = None;
			}
		}
	}

	/// Whether this prefix holds any pre-lite-07 peer/upstream transit route.
	fn has_legacy_transit(&self) -> bool {
		self.legacy_peer > 0 || self.legacy_upstream > 0
	}

	/// Whether adding (`added`) or removing (`!added`) `entry` could change whether any
	/// pre-lite-07 transit route at this prefix is dominated.
	fn dominance_affected_by(&self, entry: &RouteEntry, added: bool) -> bool {
		let Some(summary) = DominatorSummary::of(entry) else {
			return false;
		};
		let has_target = match summary.upstream_visible {
			true => self.legacy_peer > 0 || self.legacy_upstream > 0,
			false => self.legacy_upstream > 0,
		};
		if !has_target {
			return false;
		}
		match &self.dominators {
			Some(dominators) => dominators.affected_by(summary, added),
			None => !added,
		}
	}

	/// Whether a live lite-07 route at this prefix strictly dominates `entry`.
	fn dominated(&self, entry: &RouteEntry) -> bool {
		if entry.node.is_some() || entry.link == Link::Local {
			return false;
		}
		self.dominators
			.as_ref()
			.is_some_and(|dominators| dominators.dominates(entry))
	}

	fn is_empty(&self) -> bool {
		self.by_id.is_empty()
	}

	fn iter(&self) -> impl Iterator<Item = &RouteEntry> + Clone {
		self.by_id.values()
	}

	fn get(&self, id: u64) -> Option<&RouteEntry> {
		self.by_id.get(&id)
	}

	fn insert(&mut self, entry: RouteEntry) {
		self.index(&entry);
		if let Some(old) = self.by_id.insert(entry.id, entry) {
			// Route ids are never reused.
			debug_assert!(false, "route {} inserted twice", old.id);
			self.unindex(&old);
		}
	}

	fn remove(&mut self, id: u64) -> Option<RouteEntry> {
		let entry = self.by_id.remove(&id)?;
		self.unindex(&entry);
		Some(entry)
	}

	/// Change the route `id` in place, re-indexing it.
	fn edit<R>(&mut self, id: u64, f: impl FnOnce(&mut RouteEntry) -> R) -> Option<R> {
		let mut entry = self.by_id.remove(&id)?;
		self.unindex(&entry);
		let result = f(&mut entry);
		self.index(&entry);
		self.by_id.insert(id, entry);
		Some(result)
	}

	/// The newest epoch among the routes of `identity`, live or not.
	fn newest(&self, identity: &Identity) -> Option<u64> {
		self.identities.get(identity).map(|identified| identified.newest)
	}

	/// The routes of `identity`.
	fn of(&self, identity: &Identity) -> impl Iterator<Item = &RouteEntry> + Clone {
		(self
			.identities
			.get(identity)
			.into_iter()
			.flat_map(|identified| &identified.ids))
		.filter_map(|id| self.by_id.get(id))
	}

	/// The ids of the routes whose chain passes through `hop`.
	fn through(&self, hop: &Hop) -> Vec<u64> {
		self.hops
			.get(hop)
			.map(|ids| ids.iter().copied().collect())
			.unwrap_or_default()
	}

	/// Whether a live route came from `peer`: the last hop of its chain.
	fn sent_by(&self, peer: &Hop) -> bool {
		self.senders.contains_key(peer)
	}

	/// Whether some route here, live or not, passes through `peer` or was announced by it: one
	/// [`RouteEntry::visible_to`] hides from it.
	fn hides_from(&self, peer: &Hop) -> bool {
		self.hops.contains_key(peer) || self.vias.contains_key(peer)
	}

	/// Live routes in [`Self::ranking`] order. An own-only cursor skips stacked peer claims.
	fn ordered(&self, own: bool) -> impl Iterator<Item = &RouteEntry> {
		let ranked = if own { &self.own_ranked } else { &self.ranked };
		ranked
			.iter()
			.filter_map(|(_, _, (_, _, Reverse(id)))| self.by_id.get(id))
	}

	/// The best visible route presenting this prefix, judged among routes filed here alone.
	fn best(&self, own: bool, visible: impl Fn(&RouteEntry) -> bool) -> Option<&RouteEntry> {
		let mut showings = HashMap::new();
		self.ordered(own).find(|entry| {
			visible(entry) && wins(entry, std::iter::once(self), &|_, other| visible(other), &mut showings)
		})
	}
}

/// The newest epoch per claim and the closest ways of one identity's visible routes.
struct Showing<'a> {
	epochs: Epochs<'a>,
	closest: Closest<'a>,
}

/// Whether the visible `entry` wins among its identity's routes across `nodes`. Most candidates
/// are at the newest epoch and no standby, so need no scan or allocation. Otherwise share the
/// scan across every copy, including those ranked past a cursor root's front.
fn wins<'a>(
	entry: &'a RouteEntry,
	nodes: impl Iterator<Item = &'a Entries> + Clone,
	visible: &impl Fn(&Entries, &RouteEntry) -> bool,
	showings: &mut HashMap<&'a Identity, Showing<'a>>,
) -> bool {
	let standby = entry.node.is_some() && !entry.lane.primary;
	if !standby
		&& !nodes
			.clone()
			.any(|entries| entries.newest(&entry.identity).is_some_and(|epoch| epoch > entry.epoch))
	{
		return true;
	}
	let showing = showings.entry(&entry.identity).or_insert_with(|| {
		let routes = nodes.flat_map(|entries| entries.of(&entry.identity).filter(move |other| visible(entries, other)));
		let epochs = Epochs::of(routes.clone());
		let closest = Closest::of(routes.filter(|other| !epochs.superseded(other)));
		Showing { epochs, closest }
	});
	!showing.epochs.superseded(entry) && !showing.closest.standby(entry)
}

/// What a [`Watch`] observes: bumped by every change to a route covering its
/// path (a broadcast published here is one) and by the origin's teardown.
#[derive(Default)]
struct Watched {
	reroute: u64,
	generation: u64,
}

enum WatchProducer {
	Changes(kio::Producer<Watched>),
	#[cfg_attr(not(any(feature = "async", test)), expect(dead_code, reason = "async-only"))]
	Selection(kio::Producer<Selected>),
}

struct Selected {
	path: Path,
	via: Hop,
	identity: Identity,
	/// The selection period, closed when the peer stops selecting the identity.
	current: Option<kio::Producer<()>>,
	/// Open until another identity of the peer takes the path, which may answer a
	/// request still unanswered. A withdrawal alone leaves it open, and a period the
	/// identity wins again keeps it.
	answering: Option<kio::Producer<()>>,
}

/// How a [`Selected`] period changes.
enum Change {
	/// A new period: nothing refused in the last one revives.
	Start,
	/// The peer no longer selects the identity.
	End,
	/// Another identity of the peer took the path.
	Replace,
}

impl Selected {
	/// How the period changes now that the peer's best route is `best`, if it does.
	fn change(&self, best: Option<&RouteEntry>) -> Option<Change> {
		let Some(best) = best else {
			self.current.as_ref()?;
			return Some(Change::End);
		};
		if best.identity == self.identity {
			return self.current.is_none().then_some(Change::Start);
		}
		if self.current.is_none() {
			// Withdrawn earlier: the identity taking the path now may answer what is left.
			return self.answering.is_some().then_some(Change::Replace);
		}
		Some(Change::Replace)
	}

	fn apply(&mut self, change: Change) {
		match change {
			Change::Start => {
				if self.answering.is_none() {
					self.answering = Some(kio::Producer::default());
				}
				self.current = Some(kio::Producer::default());
			}
			Change::End => self.current = None,
			Change::Replace => {
				self.current = None;
				self.answering = None;
			}
		}
	}
}

/// The lifetime of path requests while this peer still selects the held identity.
pub(crate) struct Selection {
	shared: kio::Shared<SendCell<OriginState>>,
	path: Path,
	id: u64,
	signal: kio::Consumer<Selected>,
}

impl Selection {
	pub(super) fn current(&self) -> kio::Consumer<()> {
		self.signal
			.read()
			.current
			.as_ref()
			.map(kio::Producer::consume)
			.unwrap_or_else(|| kio::Producer::new(()).consume())
	}

	/// Closed once another identity takes the path, for a request already sent.
	pub(super) fn answering(&self) -> kio::Consumer<()> {
		self.signal
			.read()
			.answering
			.as_ref()
			.map(kio::Producer::consume)
			.unwrap_or_else(|| kio::Producer::new(()).consume())
	}
}

impl Drop for Selection {
	fn drop(&mut self) {
		self.shared.lock().routes.remove_watch(&self.path, self.id);
	}
}

/// A registration in the route table for changes to the routes covering one
/// path. The table pokes it; the holder waits on it, so an announcement wakes
/// only the fronts and requesters it can affect rather than every one of them.
/// Dropping it unregisters, which takes the table lock: never drop one while
/// holding it.
pub(super) struct Watch {
	shared: kio::Shared<SendCell<OriginState>>,
	path: Path,
	id: u64,
	signal: kio::Consumer<Watched>,
}

impl Watch {
	pub(super) fn poll_reroute(&self, waiter: &kio::Waiter, seen: &mut u64) -> Poll<()> {
		self.signal
			.poll(waiter, |state| {
				if state.reroute == *seen {
					return Poll::Pending;
				}
				*seen = state.reroute;
				Poll::Ready(())
			})
			.map(|_| ())
	}

	/// The generation to wait past with [`Self::poll_changed`]. Read under the
	/// table lock, alongside the decision it guards, so a poke between the two
	/// cannot be missed: a poke takes that same lock first.
	pub(super) fn seen(&self) -> u64 {
		self.signal.read().generation
	}

	/// Ready once the routes covering the path moved past `seen`.
	pub(super) fn poll_changed(&self, waiter: &kio::Waiter, seen: u64) -> Poll<()> {
		self.signal
			.poll(waiter, |watched| match watched.generation != seen {
				true => Poll::Ready(()),
				false => Poll::Pending,
			})
			.map(|_| ())
	}
}

impl Drop for Watch {
	fn drop(&mut self) {
		self.shared.lock().routes.remove_watch(&self.path, self.id);
	}
}

/// A snapshot in flight, as the route table holds it.
struct SnapshotEntry {
	id: u64,
	/// The link its routes arrive on, so a horizon hiding them never waits on it.
	link: Link,
	/// The absolute prefix, so a cursor that could see nothing at or beneath it never waits
	/// on it.
	prefix: Path,
}

/// A session still delivering its peer's initial announcements under a prefix.
///
/// Every announce consumer whose scope the prefix overlaps is unsynced
/// (see [`Routes::poll_synced`]) until this drops: once the session
/// has inserted the announcements its peer counted, or it gave up on them.
pub(crate) struct Snapshot {
	shared: Option<kio::Shared<SendCell<OriginState>>>,
	prefix: Path,
	id: u64,
	/// The session's count this snapshot is on, which its landing takes it off.
	landing: Landing,
}

impl Snapshot {
	/// A snapshot nothing waits on.
	pub(crate) fn landed() -> Self {
		Self {
			shared: None,
			prefix: Path::default(),
			id: 0,
			landing: Landing::default(),
		}
	}

	/// Release the readers waiting on a request whose version marks no end to its initial set,
	/// so nothing says when they hold it. The session never reads as synced afterwards, since
	/// closing another over it could show its peer's routes gone.
	#[cfg_attr(not(feature = "async"), expect(dead_code, reason = "async-only"))]
	pub(crate) fn land_unmarked(mut self) {
		self.landing = Landing::default();
	}
}

impl Drop for Snapshot {
	fn drop(&mut self) {
		if let Some(shared) = self.shared.take() {
			shared.lock().remove_snapshot(&self.prefix, self.id);
			// After the cursors it held are released, so a session that reads as synced
			// never has a reader that does not.
			self.landing.land();
		}
	}
}

/// How many snapshots a session's announce requests have yet to land, which
/// `Session::poll_synced` waits on. The default counts nothing.
#[derive(Clone, Default)]
pub(crate) struct Landing(Option<kio::Producer<usize>>);

impl Landing {
	/// A count starting at zero, and what reads it. The reader sees it closed once the
	/// session and every snapshot it took are gone.
	#[cfg_attr(not(feature = "async"), expect(dead_code, reason = "async-only"))]
	pub(crate) fn new() -> (Self, kio::Consumer<usize>) {
		let count = kio::Producer::new(0);
		let consumer = count.consume();
		(Self(Some(count)), consumer)
	}

	/// Count one more thing the session has yet to hear, until the guard drops.
	fn owe(&self) -> Owed {
		self.add();
		Owed(self.clone())
	}

	fn add(&self) {
		if let Some(count) = &self.0
			&& let Ok(mut count) = count.write()
		{
			*count += 1;
		}
	}

	fn land(&self) {
		if let Some(count) = &self.0
			&& let Ok(mut count) = count.write()
		{
			*count -= 1;
		}
	}
}

/// Something other than a snapshot that a session has yet to hear, from [`Producer::owe`].
pub(crate) struct Owed(Landing);

impl Drop for Owed {
	fn drop(&mut self) {
		self.0.land();
	}
}

/// Counts an absolute prefix as one readers want discovered until dropped: a
/// session fed into the origin asks its peer about the broadest such prefixes.
/// Dropping it takes the table lock: never drop one while holding it.
struct Interest {
	shared: kio::Shared<SendCell<OriginState>>,
	prefix: Path,
}

impl Interest {
	/// Count `prefix` under the held table lock.
	fn new(state: &mut OriginState, shared: &kio::Shared<SendCell<OriginState>>, prefix: Path) -> Self {
		state.add_interest(shared, &prefix);
		Self {
			shared: shared.clone(),
			prefix,
		}
	}
}

impl Drop for Interest {
	fn drop(&mut self) {
		self.shared.lock().remove_interest(&self.shared, &self.prefix);
	}
}

/// A session registered for [`Interests`], as the table holds it.
struct Listener {
	id: u64,
	/// The session's root, absolute: what it asks about is named relative to it.
	root: Path,
	/// The broadest prefixes the session may ask about, relative to `root`.
	heads: Vec<Path>,
	/// The absolute prefixes the session may publish under.
	allowed: Prefixes,
	/// The link the session's routes arrive on, which its snapshots wait for.
	link: Link,
	/// Counts the session's snapshots still landing.
	landing: Landing,
	queue: kio::Queue<InterestChange>,
}

impl Listener {
	/// What the session asks about, relative to its root, for an interest at the
	/// absolute `prefix`: each head an interest above it covers, since the scope
	/// may ask for no more, or the prefix itself inside a head.
	fn asks(&self, prefix: &Path) -> Vec<Path> {
		let Some(relative) = prefix.strip_prefix(&self.root) else {
			return match self.root.has_prefix(prefix) {
				true => self.heads.clone(),
				false => Vec::new(),
			};
		};
		let mut out = Vec::new();
		for head in &self.heads {
			if head.has_prefix(&relative) {
				out.push(head.clone());
			} else if relative.has_prefix(head) {
				return match self.allowed.overlaps(prefix.as_str()) {
					true => vec![relative],
					false => Vec::new(),
				};
			}
		}
		out
	}
}

/// What a session asks its peer about, as it changes: the broadest prefixes
/// readers of the origin want discovered, mapped onto the session's scope.
pub(crate) struct Interests {
	shared: kio::Shared<SendCell<OriginState>>,
	id: u64,
	queue: kio::Queue<InterestChange>,
}

impl Interests {
	/// The next change, or `None` once the origin closed.
	#[cfg_attr(not(feature = "async"), expect(dead_code, reason = "async-only"))]
	pub(crate) fn poll_next(&self, waiter: &kio::Waiter) -> Poll<Option<InterestChange>> {
		Poll::Ready(ready!(self.queue.poll_pop(waiter)).ok())
	}
}

impl Drop for Interests {
	fn drop(&mut self) {
		// Only the table's copy of the queue goes here; the changes still queued drop with
		// this handle's, after the lock is released, since each may hold a snapshot.
		self.shared.lock().listeners.retain(|listener| listener.id != self.id);
	}
}

/// One change to what a session asks its peer about; see [`Interests`].
#[cfg_attr(
	not(feature = "async"),
	expect(dead_code, reason = "only async sessions consume discovery changes")
)]
pub(crate) struct InterestChange {
	/// The prefix, relative to the session's root.
	pub prefix: Path,
	/// Whether readers now want the prefix discovered, or no longer do.
	pub wanted: bool,
	/// Set when wanted: holds the readers under the prefix short of synced from
	/// the moment they asked, until the request the session opens for it
	/// delivers the peer's initial set, or the session drops it unasked.
	pub snapshot: Option<Snapshot>,
}

/// What a registration adds to the subtree counts on its walk.
#[derive(Clone, Copy)]
struct Below {
	cursors: usize,
	watches: usize,
	snapshots: usize,
	interests: usize,
	roots: usize,
}

impl Below {
	const NONE: Self = Self {
		cursors: 0,
		watches: 0,
		snapshots: 0,
		interests: 0,
		roots: 0,
	};
	const CURSOR: Self = Self {
		cursors: 1,
		..Self::NONE
	};
	const WATCH: Self = Self {
		watches: 1,
		..Self::NONE
	};
	const SNAPSHOT: Self = Self {
		snapshots: 1,
		..Self::NONE
	};
	const INTEREST: Self = Self {
		interests: 1,
		..Self::NONE
	};
	const ROOT: Self = Self { roots: 1, ..Self::NONE };
}

impl RouteNode {
	/// Nothing here and nothing below: the node can be pruned.
	fn is_empty(&self) -> bool {
		self.entries.is_empty()
			&& self.cursors.is_empty()
			&& self.watches.is_empty()
			&& self.snapshots.is_empty()
			&& self.interests == 0
			&& self.rooted.is_none()
			&& self.children.is_empty()
	}

	/// The node `parts` below this one, if the table has it.
	fn find<'a>(&self, mut parts: impl Iterator<Item = &'a str>) -> Option<&Self> {
		match parts.next() {
			None => Some(self),
			Some(part) => self.children.get(part)?.find(parts),
		}
	}

	/// The node `parts` below this one, created along the way when missing.
	/// `below` is added to the subtree counts at every node on the walk.
	fn reach<'a>(&mut self, mut parts: impl Iterator<Item = &'a str>, below: Below) -> &mut Self {
		self.cursors_below += below.cursors;
		self.watches_below += below.watches;
		self.snapshots_below += below.snapshots;
		self.interests_below += below.interests;
		self.roots_below += below.roots;
		match parts.next() {
			None => self,
			Some(part) => self.children.entry(part.to_string()).or_default().reach(parts, below),
		}
	}

	/// Run `f` on the node `parts` below this one, then prune every node the
	/// edit emptied. `below` is subtracted from the subtree counts at every node
	/// on the walk. `None` when the node does not exist, leaving the table as is.
	fn edit<'a, R>(
		&mut self,
		mut parts: impl Iterator<Item = &'a str>,
		below: Below,
		f: impl FnOnce(&mut Self) -> R,
	) -> Option<R> {
		let result = match parts.next() {
			None => f(self),
			Some(part) => {
				let child = self.children.get_mut(part)?;
				let result = child.edit(parts, below, f)?;
				if child.is_empty() {
					self.children.remove(part);
				}
				result
			}
		};
		self.cursors_below -= below.cursors;
		self.watches_below -= below.watches;
		self.snapshots_below -= below.snapshots;
		self.interests_below -= below.interests;
		self.roots_below -= below.roots;
		Some(result)
	}

	/// Wake route watchers, and revoke only leases whose selected identity changed.
	fn poke(&self, routes: Option<&RouteTable>) {
		for (_, watch) in &self.watches {
			match watch {
				WatchProducer::Changes(watch) => {
					if let Ok(mut watched) = watch.write() {
						watched.generation += 1;
					}
				}
				WatchProducer::Selection(watch) => {
					if let Ok(mut selected) = watch.write() {
						let change = match routes {
							Some(routes) => selected.change(routes.best_route(
								&selected.path,
								Horizon::default(),
								&HashSet::new(),
								|entry| entry.via == selected.via,
							)),
							None => selected.current.is_some().then_some(Change::End),
						};
						// Only a change wakes the requests waiting on the selection.
						if let Some(change) = change {
							selected.apply(change);
						}
					}
				}
			}
		}
	}

	/// Wake only the watched subtrees covered by this route.
	fn poke_below(&self, routes: &RouteTable) {
		if self.watches_below == 0 {
			return;
		}
		self.poke(Some(routes));
		for child in self.children.values() {
			child.poke_below(routes);
		}
	}

	/// Visit this node and everything below it.
	fn walk<'a>(&'a self, visit: &mut impl FnMut(&'a Self)) {
		visit(self);
		for child in self.children.values() {
			child.walk(visit);
		}
	}

	/// Collect the snapshots at this node and below, skipping subtrees with none.
	fn collect_snapshots<'a>(&'a self, out: &mut Vec<&'a SnapshotEntry>) {
		if self.snapshots_below == 0 {
			return;
		}
		out.extend(&self.snapshots);
		for child in self.children.values() {
			child.collect_snapshots(out);
		}
	}

	/// Collect the cursor roots strictly beneath this node, skipping subtrees with none: the
	/// ones a route filed here ranks at. Lends the node's routes alongside, for a change to them.
	fn collect_roots<'a>(&'a mut self, out: &mut Vec<&'a mut Rooted>) -> &'a mut Entries {
		// Checked first, so a node with many children and no root beneath walks none of them.
		if self.roots_below != self.rooted.as_ref().map_or(0, |rooted| rooted.cursors) {
			Self::collect_child_roots(&mut self.children, out);
		}
		&mut self.entries
	}

	fn collect_child_roots<'a>(children: &'a mut HashMap<String, RouteNode>, out: &mut Vec<&'a mut Rooted>) {
		for child in children.values_mut() {
			if child.roots_below == 0 {
				continue;
			}
			let beneath = child.roots_below != child.rooted.as_ref().map_or(0, |rooted| rooted.cursors);
			out.extend(child.rooted.as_deref_mut());
			if beneath {
				Self::collect_child_roots(&mut child.children, out);
			}
		}
	}

	/// Collect the cursors at this node and below, skipping subtrees with none.
	fn collect_cursors(&self, out: &mut Vec<ConsumerId>) {
		if self.cursors_below == 0 {
			return;
		}
		out.extend(&self.cursors);
		for child in self.children.values() {
			child.collect_cursors(out);
		}
	}

	/// Collect the broadest interests strictly beneath this node, which sits at
	/// `at`: each one no other interest beneath this node covers.
	fn collect_interests(&self, at: &Path, out: &mut Vec<Path>) {
		for (part, child) in &self.children {
			if child.interests_below == 0 {
				continue;
			}
			let path = at.rejoin(&Path::new(part).expect("a segment of a path fits"));
			match child.interests > 0 {
				true => out.push(path),
				false => child.collect_interests(&path, out),
			}
		}
	}
}

impl RouteTable {
	/// The route a request for `path` resolves to: the most specific claim covering it, then
	/// the first eligible serving one in [`route_order`]. Ranked as a cursor presenting `path`
	/// at its root ranks it ([`Self::best_at_root`]), so a peer stacking claims at `path` costs
	/// work only in those ranked above the winner. A most specific tier with nothing serving
	/// `path` still shadows what is broader, and resolves to nothing.
	///
	/// An identity demoted at `path` ([`Self::demoted_at`]) ranks behind every other there.
	fn best_route(
		&self,
		path: &Path,
		horizon: Horizon,
		excluded: &HashSet<u64>,
		only: impl Fn(&RouteEntry) -> bool,
	) -> Option<&RouteEntry> {
		let own = horizon.node == NodeFilter::Own;
		let best = |admit: &dyn Fn(&Identity) -> bool| {
			let visible = |_: &Entries, entry: &RouteEntry| {
				entry.live()
					&& entry.authorizes(path)
					&& horizon.admits(entry)
					&& !excluded.contains(&entry.id)
					&& admit(&entry.identity)
					&& only(entry)
			};
			(self.best_at_root(path, own, visible)).filter(|entry| entry.serves(path))
		};
		Self::demoting(&self.demoted_at(path, horizon.node), best)
	}

	/// Whether `entry`, at `path`, is a route a judge of `serving` may watch as its rival, through
	/// those of `horizons` that admit it: another identity's route a probe costs no payload
	/// through ([`RouteEntry::probeable`]), the one its identity serves the path through. Only routes
	/// announced at the path itself, the tier of a winner the judge serves
	/// ([`RouteEntry::specificity`]): a claim covering it from above answers on demand, so asking
	/// one, even a tier-mate of a winning claim such as another worker's of the same pool, would
	/// start a job. An application's claim at the path itself would too
	/// ([`RouteEntry::answers_on_demand`]).
	fn rival_of<'a>(
		&'a self,
		path: &Path,
		horizons: &[Horizon],
		serving: &Identity,
		entry: &'a RouteEntry,
		showings: &mut HashMap<&'a Identity, Showing<'a>>,
	) -> Option<Rival> {
		let depth = path.parts().count();
		let visible = |_: &Entries, entry: &RouteEntry| {
			entry.live()
				&& entry.authorizes(path)
				&& entry.serves(path)
				&& entry.specificity() == depth
				&& horizons.iter().any(|horizon| horizon.admits(entry))
				&& entry.identity != *serving
				&& entry.probeable()
				&& !entry.answers_on_demand()
		};
		let eligible = entry.prefix == *path && visible(self.node(path)?, entry);
		(eligible && wins(entry, self.nodes(path), &visible, showings)).then(|| Rival {
			route: entry.id,
			identity: entry.identity.clone(),
			horizons: (horizons.iter())
				.filter(|horizon| horizon.admits(entry))
				.copied()
				.collect(),
		})
	}

	/// The rival a judge of `serving` at `path` watches through `route`, if that still is one: a
	/// lookup, so a judge pays nothing for the other routes at the path changing, and a route
	/// superseded by a newer epoch of its identity is no rival.
	fn rival_at(&self, path: &Path, horizons: &[Horizon], serving: &Identity, route: u64) -> Option<Rival> {
		let entry = self.node(path)?.get(route)?;
		self.rival_of(path, horizons, serving, entry, &mut HashMap::new())
	}

	/// The route of `identity` a judge of `serving` at `path` may watch as its rival, its best
	/// one there, if it has one: a lookup among that identity's own routes, taken when a pass
	/// reaches it.
	fn rival(&self, path: &Path, horizons: &[Horizon], serving: &Identity, identity: &Identity) -> Option<Rival> {
		let entries = self.node(path)?;
		let mut showings = HashMap::new();
		(entries.of(identity))
			.filter_map(|entry| {
				let rival = self.rival_of(path, horizons, serving, entry, &mut showings)?;
				Some((Entries::ranking(entry)?, rival))
			})
			.min_by(|(a, _), (b, _)| a.cmp(b))
			.map(|(_, rival)| rival)
	}

	/// The other identities at `path` a judge of `serving` may watch as its rival, best first and
	/// those a verdict demoted there last: the members of a pass. One walk of the path's own
	/// ranking, taken only once a pass ends.
	fn rival_identities(&self, path: &Path, horizons: &[Horizon], serving: &Identity) -> VecDeque<Identity> {
		let Some(entries) = self.node(path) else {
			return VecDeque::new();
		};
		let own = horizons.iter().all(|horizon| horizon.node == NodeFilter::Own);
		let mut showings = HashMap::new();
		let mut seen = HashSet::new();
		let mut identities: Vec<Identity> = Vec::new();
		for entry in entries.ordered(own) {
			if seen.contains(&entry.identity) || self.rival_of(path, horizons, serving, entry, &mut showings).is_none()
			{
				continue;
			}
			seen.insert(&entry.identity);
			identities.push(entry.identity.clone());
		}
		let demoted = self.demoted_at(path, NodeFilter::Any);
		identities.sort_by_key(|identity| demoted.iter().any(|(silent, _)| *silent == identity));
		identities.into()
	}

	/// The verdicts in force at `path` for a reader of `node`'s routes, as (silent, live): each
	/// identity proven silent there, and the furthest replacement down its chain of verdicts that
	/// still has an available route announced at the path itself, past any in between that cannot
	/// reach it for now. One with none in reach is suspended, not forgotten. Only a reader of every
	/// node's routes ranks by them: this node's own claims and a request naming a claim's node rank
	/// as the route layer does, which demotes nothing.
	fn demoted_at(&self, path: &Path, node: NodeFilter) -> Vec<(&Identity, &Identity)> {
		if self.demoted.is_empty() || node != NodeFilter::Any {
			return Vec::new();
		}
		let Some(demotions) = self.demoted.get(path) else {
			return Vec::new();
		};
		(demotions.iter())
			.filter_map(|demotion| {
				let mut live = &demotion.live;
				let mut reached = self.exact(path, live, true).then_some(live);
				// Each verdict demotes the identity its live one replaced no more, so the chain ends.
				for _ in 0..demotions.len() {
					let Some(next) = demotions.iter().find(|next| next.silent == *live) else {
						break;
					};
					live = &next.live;
					if self.exact(path, live, true) {
						reached = Some(live);
					}
				}
				Some((&demotion.silent, reached?))
			})
			.collect()
	}

	/// What `best` picks among the routes of the identities it admits, past the `demotions` in
	/// force: a winner proven silent gives way to the identity proven live in its place, down a
	/// chain of verdicts, or failing that to the best identity no verdict demoted, or stands
	/// when nothing else serves.
	fn demoting<'a>(
		demotions: &[(&Identity, &Identity)],
		best: impl Fn(&dyn Fn(&Identity) -> bool) -> Option<&'a RouteEntry>,
	) -> Option<&'a RouteEntry> {
		let winner = best(&|_| true)?;
		let mut replacement = &winner.identity;
		// Each verdict demotes the identity its live one replaced no more, so the chain ends.
		for _ in 0..demotions.len() {
			match demotions.iter().find(|(silent, _)| *silent == replacement) {
				Some((_, live)) => replacement = live,
				None => break,
			}
		}
		if *replacement == winner.identity {
			return Some(winner);
		}
		let silent = |identity: &Identity| demotions.iter().any(|(silent, _)| *silent == identity);
		best(&|identity| identity == replacement)
			.or_else(|| best(&|identity| !silent(identity)))
			.or(Some(winner))
	}

	/// Whether a live route of `identity` announced at `path` itself, the tier a judge serves and
	/// watches, stands there, and when `available`, can reach it. A claim covering the path from
	/// above answers on demand, so it neither keeps a verdict nor proves anything.
	fn exact(&self, path: &Path, identity: &Identity, available: bool) -> bool {
		let depth = path.parts().count();
		(self.node(path).into_iter().flat_map(Entries::iter)).any(|entry| {
			entry.identity == *identity
				&& entry.live()
				&& entry.specificity() == depth
				&& (!available || entry.available)
		})
	}

	/// Forget the demotions naming `identity` at `path`, once no live route of it announced there
	/// itself remains: a demoted identity that announces again ranks as any other, and one
	/// demoted for an identity that left serves again, unless that one was demoted in turn, when
	/// it gives way to its own replacement instead: an identity proven silent stays out while the
	/// chain still ends in one proven live. A verdict binds the two identities' routes at the path
	/// itself, so a route anywhere else changes none.
	fn undemote(&mut self, path: &Path, identity: &Identity) {
		let names = |demotion: &Demotion| demotion.silent == *identity || demotion.live == *identity;
		if !self
			.demoted
			.get(path)
			.is_some_and(|demotions| demotions.iter().any(names))
			|| self.exact(path, identity, false)
		{
			return;
		}
		self.reconciled = true;
		let Some(demotions) = self.demoted.get_mut(path) else {
			return;
		};
		let onward = (demotions.iter())
			.find(|demotion| demotion.silent == *identity)
			.map(|demotion| demotion.live.clone());
		demotions.retain_mut(|demotion| {
			if demotion.silent == *identity {
				return false;
			}
			if demotion.live != *identity {
				return true;
			}
			match &onward {
				Some(onward) if *onward != demotion.silent => {
					demotion.live = onward.clone();
					true
				}
				_ => false,
			}
		});
		if demotions.is_empty() {
			self.demoted.remove(path);
		}
	}

	/// Forget the verdicts that proved `identity` silent at `prefix`, when a live route of it with
	/// `specificity` announced at that path itself announces an `epoch` past the one it was proven
	/// silent at: its publisher restarted, so it is heard afresh. Verdicts naming it live, those for an
	/// alternate route at the same epoch, and a claim covering the path from above, whose epochs
	/// are its own, leave them standing.
	fn reheard(&mut self, prefix: &Path, identity: &Identity, epoch: u64, specificity: usize) {
		if specificity != prefix.parts().count() {
			return;
		}
		let Some(demotions) = self.demoted.get_mut(prefix) else {
			return;
		};
		let stale = |demotion: &Demotion| demotion.silent == *identity && demotion.epoch < epoch;
		if !demotions.iter().any(stale) {
			return;
		}
		demotions.retain(|demotion| !stale(demotion));
		self.reconciled = true;
		if demotions.is_empty() {
			self.demoted.remove(prefix);
		}
	}

	/// [`Self::best_route`] among the routes of `identity` alone: what a request pinned to it,
	/// or a front sticking to it, resolves to. Reads only that identity's routes at each node
	/// covering `path`, however many others a peer stacks there.
	///
	/// Judged as [`Self::best_at_root`] judges one identity: its epochs and closest ways across
	/// every filing, then the most specific claim and [`route_order`].
	fn best_of(
		&self,
		path: &Path,
		horizon: Horizon,
		excluded: &HashSet<u64>,
		identity: &Identity,
	) -> Option<&RouteEntry> {
		let visible = |entry: &&RouteEntry| {
			entry.live() && entry.authorizes(path) && horizon.admits(entry) && !excluded.contains(&entry.id)
		};
		let candidates = (self.nodes(path).flat_map(|entries| entries.of(identity))).filter(visible);
		let epochs = Epochs::of(candidates.clone());
		let closest = Closest::of(candidates.clone().filter(|entry| !epochs.superseded(entry)));
		(candidates.filter(|entry| !epochs.superseded(entry) && !closest.standby(entry)))
			.min_by_key(|entry| {
				(
					Reverse(entry.specificity()),
					!entry.serves(path),
					route_order(path, entry),
				)
			})
			.filter(|entry| entry.serves(path))
	}

	/// Every route of `identity` [`Self::best_route`] would choose among were it the only one,
	/// best first: the most specific tier's serving routes at their newest epoch. Reads only that
	/// identity's routes, however many others a peer stacks at the path.
	fn ranked(&self, path: &Path, horizon: Horizon, excluded: &HashSet<u64>, identity: &Identity) -> Vec<&RouteEntry> {
		let (above, at) = self.split(path);
		let candidates = (above.iter().copied().chain(at).enumerate())
			.flat_map(|(depth, node)| {
				(node.entries.of(identity))
					.map(move |entry| (depth.saturating_sub(usize::from(entry.lane.above)), entry))
			})
			.filter(|(_, entry)| entry.live())
			.filter(|(_, entry)| entry.authorizes(path))
			.filter(|(_, entry)| horizon.admits(entry))
			.filter(|(_, entry)| !excluded.contains(&entry.id));
		let Some(specificity) = candidates.clone().map(|(specific, _)| specific).max() else {
			return Vec::new();
		};
		let tier = (candidates.filter(|(specific, _)| *specific == specificity)).map(|(_, entry)| entry);
		let epochs = Epochs::of(tier.clone());
		let mut ranked: Vec<&RouteEntry> = (tier.filter(|entry| entry.serves(path)))
			.filter(|entry| !epochs.superseded(entry))
			.collect();
		ranked.sort_by_cached_key(|entry| route_order(path, entry));
		ranked
	}

	/// The nodes above `path` and the node at it, as far as the table has them.
	/// The entries of those nodes are exactly the routes covering `path`.
	fn split(&self, path: &Path) -> (Vec<&RouteNode>, Option<&RouteNode>) {
		let mut above = Vec::new();
		let mut node = &self.root;
		for part in path.parts() {
			above.push(node);
			match node.children.get(part) {
				Some(child) => node = child,
				None => return (above, None),
			}
		}
		(above, Some(node))
	}

	/// The routes covering `path`: those announced at it and at every prefix of it.
	fn covering(&self, path: &Path) -> impl Iterator<Item = &RouteEntry> + Clone {
		self.nodes(path).flat_map(Entries::iter)
	}

	/// The routes announced at `path` and at each prefix of it, the root's first.
	fn nodes(&self, path: &Path) -> impl Iterator<Item = &Entries> + Clone {
		// Walked lazily rather than through [`Self::split`], which allocates: the
		// announce sync asks this per cursor presenting a prefix as its root.
		let mut parts = path.parts();
		let mut next = Some(&self.root);
		std::iter::from_fn(move || {
			let node = next?;
			next = parts.next().and_then(|part| node.children.get(part));
			Some(&node.entries)
		})
	}

	/// The route a cursor presents at its own `root`, among the routes covering it that
	/// `visible` admits (given each route's own node), which must admit only live ones: the
	/// most specific claim, then the first eligible one in [`route_order`] resolving `root`,
	/// wherever each claim of that tier is filed, so the stream advertises what a request for
	/// `root` resolves to. One that cannot serve `root`, such as a broadcast published above it,
	/// still shadows broader claims but ranks behind every tier-mate that can. Only
	/// `node.is_none()` routes are walked at `root` when `own`.
	///
	/// The routes filed at `root` are walked in its node's ranking, which orders them as a
	/// request for `root` does, and those filed above it in the front a cursor rooted there keeps
	/// ([`Rooted`]), so a peer stacking claims costs work only in those ranked ahead of the
	/// winner. Past that front, or at a root no cursor registered with [`Self::add_root`], the
	/// routes above are scanned and ranked instead. Epochs and closest ways are judged across
	/// both, since a claim filed at `root` but shown above it is in the same tier, and the same
	/// claim, as one filed where it is shown.
	fn best_at_root<'a>(
		&'a self,
		root: &Path,
		own: bool,
		visible: impl Fn(&Entries, &RouteEntry) -> bool,
	) -> Option<&'a RouteEntry> {
		let visible = &visible;
		let mut showings = HashMap::new();
		let mut judge = |entries: &Entries, entry: &'a RouteEntry| {
			visible(entries, entry) && wins(entry, self.nodes(root), visible, &mut showings)
		};
		let at = self.root.find(root.parts());
		let rooted = at.and_then(|node| node.rooted.as_deref());
		let front =
			(rooted.into_iter().flat_map(|rooted| &rooted.ranked)).find_map(|((_, _, (_, _, Reverse(id))), depth)| {
				let entries = self.ancestors(root).nth(*depth)?;
				let entry = entries.get(*id)?;
				judge(entries, entry).then_some(entry)
			});
		let best_above = match front {
			Some(entry) => Some(entry),
			// The winner, if any, ranks past the front, or no cursor keeps one here.
			None if rooted.is_none_or(|rooted| rooted.unranked > 0) => {
				let above = (self.ancestors(root))
					.flat_map(|entries| entries.iter().map(move |entry| (entries, entry)))
					.filter(|(_, entry)| entry.live());
				// A one-off request usually needs just the leader's visibility check. A
				// registered front has already rejected it. Past a losing leader, take the
				// linear minimum, skipping hidden and superseded routes before hashing.
				let first = if rooted.is_none() {
					above.clone().min_by_key(|(_, entry)| Rooted::key(root, entry))
				} else {
					None
				};
				match first {
					Some((entries, entry)) if judge(entries, entry) => Some(entry),
					_ => above
						.filter(|(entries, entry)| judge(entries, entry))
						.map(|(_, entry)| entry)
						.min_by_key(|entry| Rooted::key(root, entry)),
				}
			}
			None => None,
		};
		let best_at = at.and_then(|node| {
			let entries = &node.entries;
			entries.ordered(own).find(|entry| judge(entries, entry))
		});
		best_above
			.into_iter()
			.chain(best_at)
			.min_by_key(|entry| Rooted::key(root, entry))
	}

	/// The routes filed above `root`, shallowest first. Walked lazily rather than through
	/// [`Self::split`], which allocates: the announce sync asks this per cursor presenting a
	/// prefix as its root.
	fn ancestors<'b>(&'b self, root: &Path) -> impl Iterator<Item = &'b Entries> + Clone {
		let mut parts = root.parts();
		let mut next = Some(&self.root);
		std::iter::from_fn(move || {
			let node = next?;
			next = node.children.get(parts.next()?);
			Some(&node.entries)
		})
	}

	/// Whether the live route `id` still covers `path`.
	fn covers(&self, path: &Path, id: u64) -> bool {
		self.covering(path).any(|entry| entry.id == id && entry.live())
	}

	/// The routes announced exactly at `prefix`, indexed.
	fn node(&self, prefix: &Path) -> Option<&Entries> {
		self.root.find(prefix.parts()).map(|node| &node.entries)
	}

	/// The node at `prefix`, for a change in place.
	fn node_mut(&mut self, prefix: &Path) -> Option<&mut RouteNode> {
		let mut node = &mut self.root;
		for part in prefix.parts() {
			node = node.children.get_mut(part)?;
		}
		Some(node)
	}

	/// Every route in the table, for the teardown.
	fn entries(&self) -> impl Iterator<Item = &RouteEntry> {
		let mut nodes = Vec::new();
		self.root.walk(&mut |node| nodes.push(node));
		nodes.into_iter().flat_map(|node| node.entries.iter())
	}

	/// Add a route at its prefix, creating the nodes down to it.
	fn insert(&mut self, entry: RouteEntry) {
		// A route announcing a newer epoch of an identity proven silent, its publisher restarted,
		// lifts the verdict even while an older route of it lingers.
		let reheard = (!self.demoted.is_empty() && entry.live()).then(|| {
			(
				entry.prefix.clone(),
				entry.identity.clone(),
				entry.epoch,
				entry.specificity(),
			)
		});
		self.len += 1;
		if !entry.exact.is_whole() {
			self.limited.add(&entry.identity);
		}
		if entry.live() {
			self.limited.record(&entry.identity, &entry.prefix, self.len);
		}
		let mut roots = Vec::new();
		let entries = (self.root.reach(entry.prefix.parts(), Below::NONE)).collect_roots(&mut roots);
		if !roots.is_empty() {
			let depth = entry.prefix.parts().count();
			for rooted in roots {
				rooted.insert(depth, &entry);
			}
		}
		entries.insert(entry);
		if let Some((prefix, identity, epoch, specificity)) = reheard {
			self.reheard(&prefix, &identity, epoch, specificity);
		}
	}

	/// Rank afresh the fronts that `roots` drained.
	fn refill(&mut self, roots: Vec<Path>) {
		for root in roots {
			let Some(node) = self.root.find(root.parts()) else {
				continue;
			};
			let cursors = node.rooted.as_ref().map_or(0, |rooted| rooted.cursors);
			let rooted = Rooted::rank(self, &root, cursors);
			if let Some(node) = self.node_mut(&root) {
				node.rooted = Some(Box::new(rooted));
			}
		}
	}

	/// The route `id` announced at `prefix`.
	fn entry(&self, prefix: &Path, id: u64) -> Option<&RouteEntry> {
		self.node(prefix)?.get(id)
	}

	/// Change the route `id` announced at `prefix` in place, re-ranking it at the cursor roots
	/// beneath.
	fn edit<R>(&mut self, prefix: &Path, id: u64, f: impl FnOnce(&mut RouteEntry) -> R) -> Option<R> {
		if self.demoted.is_empty() {
			return self.edit_entry(prefix, id, f);
		}
		let live = |table: &Self| {
			(table.node(prefix).and_then(|entries| entries.get(id)))
				.filter(|entry| entry.live())
				.map(|entry| (entry.identity.clone(), entry.epoch, entry.specificity()))
		};
		let before = live(self);
		let result = self.edit_entry(prefix, id, f)?;
		let after = live(self);
		// A route withdrawn, gone stale, moved to another identity, or announced from above in
		// place leaves its identity's verdicts as a removal would.
		if let Some((identity, _, specificity)) = &before
			&& after
				.as_ref()
				.is_none_or(|(now, _, then)| now != identity || then != specificity)
		{
			self.undemote(prefix, identity);
		}
		// One announcing, or announcing again, a newer epoch than its identity was proven silent
		// at, its publisher restarted, is heard afresh.
		if let Some((identity, epoch, specificity)) = after {
			self.reheard(prefix, &identity, epoch, specificity);
		}
		Some(result)
	}

	/// [`Self::edit_ranked`], recording what moves what an identity limited to exact paths serves:
	/// the route going live or not, taking another identity, or an Above that starts or stops
	/// limiting it to its own path.
	fn edit_entry<R>(&mut self, prefix: &Path, id: u64, f: impl FnOnce(&mut RouteEntry) -> R) -> Option<R> {
		if self.limited.is_empty() {
			return self.edit_ranked(prefix, id, f);
		}
		let judged = |table: &Self| {
			let entry = table.entry(prefix, id)?;
			let limited = !entry.exact.is_whole();
			Some((
				entry.identity.clone(),
				limited,
				entry.live().then(|| entry.serves_only_its_prefix()),
			))
		};
		let before = judged(self)?;
		let result = self.edit_ranked(prefix, id, f)?;
		let after = judged(self)?;
		if before != after {
			// Recorded while still counted, so the identity's last limited route is too.
			self.limited.record(&before.0, prefix, self.len);
			if before.1 && before.0 != after.0 {
				self.limited.remove(&before.0);
				self.limited.add(&after.0);
			}
			if before.0 != after.0 {
				self.limited.record(&after.0, prefix, self.len);
			}
		}
		Some(result)
	}

	fn edit_ranked<R>(&mut self, prefix: &Path, id: u64, f: impl FnOnce(&mut RouteEntry) -> R) -> Option<R> {
		let mut roots = Vec::new();
		let entries = self.node_mut(prefix)?.collect_roots(&mut roots);
		if roots.is_empty() {
			return entries.edit(id, f);
		}
		let depth = prefix.parts().count();
		for rooted in &mut roots {
			rooted.remove(depth, entries.get(id)?);
		}
		let result = entries.edit(id, f)?;
		let entry = entries.get(id)?;
		for rooted in &mut roots {
			rooted.insert(depth, entry);
		}
		let drained = (roots.into_iter().filter(|rooted| rooted.drained()))
			.map(|rooted| rooted.root.clone())
			.collect();
		self.refill(drained);
		Some(result)
	}

	/// Take the route `id` out of `prefix`, pruning the nodes it leaves empty.
	fn remove(&mut self, prefix: &Path, id: u64) -> Option<RouteEntry> {
		let mut drained = Vec::new();
		let entry = self
			.root
			.edit(prefix.parts(), Below::NONE, |node| {
				let mut roots = Vec::new();
				let entry = node.collect_roots(&mut roots).remove(id)?;
				if !roots.is_empty() {
					let depth = prefix.parts().count();
					for rooted in roots {
						rooted.remove(depth, &entry);
						if rooted.drained() {
							drained.push(rooted.root.clone());
						}
					}
				}
				Some(entry)
			})
			.flatten();
		if !drained.is_empty() {
			self.refill(drained);
		}
		if let Some(entry) = &entry {
			self.len -= 1;
			if entry.live() {
				self.limited.record(&entry.identity, &entry.prefix, self.len);
			}
			if !entry.exact.is_whole() {
				self.limited.remove(&entry.identity);
			}
			self.undemote(&entry.prefix, &entry.identity);
		}
		entry
	}

	/// Count a cursor rooted at the absolute `root`, ranking the routes above it for its root
	/// row when it is the first there.
	fn add_root(&mut self, root: &Path) {
		let ranked = match self.root.find(root.parts()).is_some_and(|node| node.rooted.is_some()) {
			true => None,
			false => Some(Rooted::rank(self, root, 0)),
		};
		let node = self.root.reach(root.parts(), Below::ROOT);
		if let Some(ranked) = ranked {
			node.rooted = Some(Box::new(ranked));
		}
		if let Some(rooted) = node.rooted.as_mut() {
			rooted.cursors += 1;
		}
	}

	/// Undo one [`Self::add_root`] of `root`.
	fn remove_root(&mut self, root: &Path) {
		self.root.edit(root.parts(), Below::ROOT, |node| {
			if let Some(rooted) = node.rooted.as_mut() {
				rooted.cursors -= 1;
				if rooted.cursors == 0 {
					node.rooted = None;
				}
			}
		});
	}

	/// Hang a cursor at one of its heads, counting it down the walk.
	fn add_cursor(&mut self, head: &Path, id: ConsumerId) {
		self.root.reach(head.parts(), Below::CURSOR).cursors.push(id);
	}

	/// Take a cursor off one of its heads, pruning the nodes it leaves empty. Only
	/// ever called for a head the cursor was added at, or the counts drift.
	fn remove_cursor(&mut self, head: &Path, id: ConsumerId) {
		self.root.edit(head.parts(), Below::CURSOR, |node| {
			node.cursors.retain(|cursor| *cursor != id)
		});
	}

	/// Register a watch on the routes covering `path`; see [`Watch`].
	fn add_watch(&mut self, path: &Path, id: u64) -> kio::Consumer<Watched> {
		let producer = kio::Producer::<Watched>::default();
		let consumer = producer.consume();
		self.root
			.reach(path.parts(), Below::WATCH)
			.watches
			.push((id, WatchProducer::Changes(producer)));
		consumer
	}

	/// Take a watch off its path, pruning the nodes it leaves empty. Only ever
	/// called for a path the watch was added at, or the counts drift.
	fn remove_watch(&mut self, path: &Path, id: u64) {
		self.root.edit(path.parts(), Below::WATCH, |node| {
			node.watches.retain(|(watch, _)| *watch != id)
		});
	}

	/// Whether an interest strictly above `path` covers it.
	fn interest_above(&self, path: &Path) -> bool {
		let mut node = &self.root;
		for part in path.parts() {
			if node.interests > 0 {
				return true;
			}
			match node.children.get(part) {
				Some(child) => node = child,
				None => return false,
			}
		}
		false
	}

	/// The interests at `path` or, failing that, the broadest beneath it: what a
	/// session joining now asks about under `path`.
	fn interests_from(&self, path: &Path) -> Vec<Path> {
		let Some(node) = self.root.find(path.parts()) else {
			return Vec::new();
		};
		if node.interests > 0 {
			return vec![path.clone()];
		}
		let mut out = Vec::new();
		node.collect_interests(path, &mut out);
		out
	}

	/// Wake the watches of every path a route at `prefix` covers.
	fn poke_below(&self, prefix: &Path) {
		if let (_, Some(node)) = self.split(prefix) {
			node.poke_below(self);
		}
	}

	/// Wake every watch: the origin is tearing down.
	fn poke_all(&self) {
		self.root.walk(&mut |node| node.poke(None));
	}

	/// The cursors a route at `prefix` can present on: a cursor sees a route
	/// only when one of its heads is on the walk down to the prefix or somewhere
	/// beneath it, so those are the only cursors visited.
	fn cursors_touching(&self, prefix: &Path) -> Vec<ConsumerId> {
		let (above, at) = self.split(prefix);
		let mut cursors: Vec<ConsumerId> = above.iter().flat_map(|node| node.cursors.iter().copied()).collect();
		if let Some(node) = at {
			node.collect_cursors(&mut cursors);
		}
		// A cursor with several heads can be reached more than once.
		cursors.sort_unstable();
		cursors.dedup();
		cursors
	}
}

/// What changed at a prefix for [`OriginState::sync_changed`].
enum Changed<'a> {
	/// Anything: every cursor looks again.
	Any,
	/// Only the route with this id arrived.
	Added(u64),
	/// Only this route left.
	Removed(&'a RouteEntry),
}

#[cfg(feature = "async")]
#[derive(Clone, Copy, PartialEq, Eq)]
pub(crate) struct OriginId(u64);

/// The origin's shared state: the route table, the announce cursors observing
/// it, and the remotely-served fronts.
///
/// Carried in a [`kio::Shared`], so producers, consumers, and handlers work
/// under one lock. Broadcasts published here are route table entries like the
/// routes announced from elsewhere; this holds everything that serves a path.
struct OriginState {
	#[cfg(feature = "async")]
	id: OriginId,
	resolver: Option<Resolver>,
	// See [`Config::update_hold`]. No `Default`: every origin takes it from its
	// config, so no path silently disables the hold.
	update_hold: Duration,

	// The announced routes, keyed by prefix. The table holds one entry per live
	// advertisement, not one per broadcast consumer.
	routes: RouteTable,
	#[cfg(feature = "_relay")]
	changes: Option<stats::Changes>,
	// RouteInfo ids.
	next_route: u64,
	next_watch: u64,
	next_snapshot: u64,

	// The registered announce cursors, each with its own coalescing buffer. Each
	// also hangs in the route table at its heads, which is how an announcement
	// finds the cursors it can present on.
	cursors: HashMap<ConsumerId, TableCursor>,

	// The remotely-served fronts; see [`FrontKey`]. Each is a broadcast whose
	// watcher task materializes it from the best covering route and switches it
	// between routes, so a route change is invisible to subscribers. Weak, so a
	// front dies with its watcher and a later request re-creates it.
	fronts: WeakCache<FrontKey, RemoteFront>,

	// Peers that withdrew a prefix while routes there still passed through them,
	// which are stale. See [`Claim::withdrawn`].
	withdrawn: HashMap<Path, HashSet<Hop>>,

	// Set when the origin's driver dropped: new requests fail with `Closed`
	// immediately and handlers observe the end instead of parking forever.
	closed: bool,

	// The sessions asking their peer about only what readers here want
	// discovered; see [`Interests`].
	listeners: Vec<Listener>,
	next_listener: u64,

	// The route layer node this origin's lite-07 sessions share, and the feeder the
	// driver owns; see [`Consumer::route_node`]. Weak, since the feeder's cursors hold
	// this state.
	route_node: Option<(crate::route::Node, std::sync::Weak<std::sync::Mutex<OwnClaims>>)>,

	// Whether each front's read payload tracks keep a standby; see [`Config::standby`].
	standby: bool,

	// The judge of each identity at each path, which the fronts serving it share while any
	// lives; see [`super::rival`]. Weak, so the judge ends with the last of them.
	judges: HashMap<(Path, Identity), kio::Weak<Probes>>,
}

impl OriginState {
	fn new(update_hold: Duration, standby: bool) -> Self {
		#[cfg(feature = "async")]
		static NEXT: AtomicU64 = AtomicU64::new(0);
		Self {
			#[cfg(feature = "async")]
			id: OriginId(NEXT.fetch_add(1, Ordering::Relaxed)),
			standby,
			resolver: None,
			update_hold,
			routes: RouteTable::default(),
			#[cfg(feature = "_relay")]
			changes: None,
			next_route: 0,
			next_watch: 0,
			next_snapshot: 0,
			cursors: HashMap::new(),
			fronts: WeakCache::default(),
			withdrawn: HashMap::new(),
			closed: false,
			listeners: Vec::new(),
			next_listener: 0,
			route_node: None,
			judges: HashMap::new(),
		}
	}

	/// Whether a peer in `hops` withdrew `prefix`.
	fn withdrawn_through(&self, prefix: &Path, hops: &Hops) -> bool {
		if self.withdrawn.is_empty() {
			return false;
		}
		self.withdrawn
			.get(prefix)
			.is_some_and(|peers| hops.iter().any(|hop| peers.contains(hop)))
	}

	/// Retire every other copy at its prefix of the claim `entry` follows: the same
	/// identity and showing ([`Lane::lifecycle`]), whichever forwarding node claims it and at
	/// any epoch, since a copy another claimant announced again, or one whose session has yet
	/// to take a newer epoch, would otherwise be left as the fallback. See [`Claim::retire`].
	///
	/// Returns whether it retired any copy (one not retired already, live or not).
	fn retire_copies(&mut self, entry: &RouteEntry) -> bool {
		if entry.node.is_none() {
			return false;
		}
		let Some(entries) = self.routes.node(&entry.prefix) else {
			return false;
		};
		let copies: Vec<u64> = (entries.of(&entry.identity))
			.filter(|other| other.node.is_some() && other.lane.lifecycle == entry.lane.lifecycle && !other.retired)
			.map(|other| other.id)
			.collect();
		for id in &copies {
			self.routes.edit(&entry.prefix, *id, |other| other.retired = true);
		}
		!copies.is_empty()
	}

	/// Recompute which entries at `prefix` are stale after the withdrawal through `peer`
	/// began or ended: only the routes whose chain passes through it can change.
	fn restale(&mut self, prefix: &Path, peer: Hop) {
		let peers = self.withdrawn.get(prefix);
		let Some(entries) = self.routes.node(prefix) else {
			return;
		};
		let mut changed = false;
		for id in entries.through(&peer) {
			let next_route = &mut self.next_route;
			self.routes.edit(prefix, id, |entry| {
				let stale = peers.is_some_and(|peers| entry.hops.iter().any(|hop| peers.contains(hop)));
				if entry.stale != stale {
					entry.stale = stale;
					changed = true;
					// Back in contention, it ranks as newly arrived.
					if entry.live() {
						entry.since = *next_route;
						*next_route += 1;
					}
				}
			});
		}
		if changed {
			self.sync_route(prefix, Gone::End);
		}
	}

	/// A route at `prefix` was announced or restarted with `hops`. When its sender,
	/// the chain's last hop, had withdrawn the prefix, routes through it are live
	/// once more.
	fn reannounced(&mut self, prefix: &Path, hops: &Hops) {
		if let Some(sender) = hops.iter().last()
			&& self.withdrawn.get_mut(prefix).is_some_and(|peers| peers.remove(sender))
		{
			self.restale(prefix, *sender);
			self.prune_withdrawn(prefix);
		}
	}

	/// Forget the withdrawals at `prefix` that no longer hide a route.
	fn prune_withdrawn(&mut self, prefix: &Path) {
		if self.withdrawn.is_empty() {
			return;
		}
		let Some(peers) = self.withdrawn.get_mut(prefix) else {
			return;
		};
		let entries = self.routes.node(prefix);
		peers.retain(|peer| entries.is_some_and(|entries| entries.hops.contains_key(peer)));
		if peers.is_empty() {
			self.withdrawn.remove(prefix);
		}
	}

	/// Re-deliver the best route at every presented prefix `prefix` maps to, on
	/// every cursor it can present on. Called after an entry covering `prefix`
	/// was added, updated, or removed.
	fn sync_route(&mut self, prefix: &Path, gone: Gone) {
		self.sync_changed(prefix, gone, Changed::Any);
	}

	/// [`Self::sync_route`] after `changed`, when given, was the only route at `prefix` to
	/// arrive or leave: a cursor that cannot see it ranks nothing differently, since a route
	/// it cannot see neither wins nor supersedes, so it is skipped. A peer stacking claims
	/// at a path its own session's cursors never show then costs those cursors nothing.
	fn sync_changed(&mut self, prefix: &Path, gone: Gone, changed: Changed<'_>) {
		#[cfg(feature = "_relay")]
		if let Some(changes) = &self.changes {
			changes.notify();
		}
		let reconciled = std::mem::take(&mut self.routes.reconciled);
		// Split borrows: the recompute reads `routes` while mutating a cursor.
		let routes = &self.routes;
		let (changed_entry, added, left) = match changed {
			Changed::Any => (None, false, None),
			Changed::Added(id) => (routes.entry(prefix, id), true, None),
			Changed::Removed(entry) => (Some(entry), false, Some(entry.id)),
		};
		let dominance_changed = changed_entry.is_some_and(|entry| {
			entry.node.is_some()
				&& routes
					.node(prefix)
					.is_some_and(|entries| entries.dominance_affected_by(entry, added))
		});
		// A verdict falls back past a live identity a cursor cannot see to one it can, so a route it
		// cannot see may still move what it lists at the verdict's path, as may one lifting the
		// last. A verdict binds routes filed at its path itself, so only a change there can.
		let demoted_here = reconciled || routes.demoted.contains_key(prefix);
		for id in routes.cursors_touching(prefix) {
			let Some(cursor) = self.cursors.get_mut(&id) else {
				continue;
			};
			let unseen = !(dominance_changed && cursor.horizon.node == NodeFilter::Own)
				&& !demoted_here
				&& changed_entry.is_some_and(|changed| !cursor.visible(changed));
			// The entry that left is asked about once more just above, and never again.
			if let Some(left) = left {
				let shared = cursor
					.shared
					.get_mut()
					.unwrap_or_else(std::sync::PoisonError::into_inner);
				shared.remove(&(left, false));
				shared.remove(&(left, true));
			}
			if unseen {
				continue;
			}
			if let Some(presented) = cursor.presented(prefix) {
				// A cursor root can collapse several covering prefixes into one; any other
				// presentation is of this exact prefix, whose ranking the table keeps.
				Self::sync_cursor(routes, cursor, &presented, gone);
			}
		}
		// The fronts and requesters under the prefix re-select from the table.
		routes.poke_below(prefix);
	}

	/// Demote `silent` at `path`, which a front proved delivers nothing there while `live`
	/// advances: an unpinned request and every cursor but those feeding this node's own claims
	/// rank it behind every other identity at the path for as long as `live` has an available
	/// route announced at the path itself, so a follower moves to `live` as it would to any other
	/// winner. Proof that `live` went silent in turn lifts it, as does either's last route at the
	/// path itself leaving, or `silent` announcing a newer epoch there, its publisher restarted;
	/// nothing else does, readers leaving included, so it never takes the path back while `live`
	/// delivers. `live` is demoted no more.
	fn demote(&mut self, path: &Path, silent: Identity, live: Identity) {
		// A verdict binds the two identities' routes at the path itself, which a judge serves and
		// watches; one that left since proves nothing.
		if !self.routes.exact(path, &silent, false) || !self.routes.exact(path, &live, false) {
			return;
		}
		let depth = path.parts().count();
		let epoch = (self.routes.node(path).into_iter().flat_map(Entries::iter))
			.filter(|entry| entry.identity == silent && entry.live() && entry.specificity() == depth)
			.map(|entry| entry.epoch)
			.max()
			.unwrap_or(0);
		let demotions = self.routes.demoted.entry(path.clone()).or_default();
		demotions.retain(|demotion| demotion.silent != live && demotion.silent != silent);
		demotions.push(Demotion { silent, live, epoch });
		self.sync_route(path, Gone::End);
	}

	/// Start a [`Snapshot`] at the absolute `prefix` for the routes arriving on `link`.
	fn snapshot(
		&mut self,
		shared: &kio::Shared<SendCell<OriginState>>,
		prefix: Path,
		link: Link,
		landing: &Landing,
	) -> Snapshot {
		// A prefix past the depth limit can carry no route, so nothing waits on it.
		if crate::path::wire_depth(&prefix) > Path::MAX_PARTS || self.closed {
			return Snapshot::landed();
		}
		landing.add();
		let id = self.next_snapshot;
		self.next_snapshot += 1;
		self.add_snapshot(
			&prefix,
			SnapshotEntry {
				id,
				link,
				prefix: prefix.clone(),
			},
		);
		Snapshot {
			shared: Some(shared.clone()),
			prefix,
			id,
			landing: landing.clone(),
		}
	}

	/// Count the absolute `head` as a prefix readers want discovered, telling the
	/// listeners when that changes the covering set.
	fn add_interest(&mut self, shared: &kio::Shared<SendCell<OriginState>>, head: &Path) {
		let node = self.routes.root.reach(head.parts(), Below::INTEREST);
		node.interests += 1;
		if node.interests > 1 || self.listeners.is_empty() {
			return;
		}
		let mut narrower = Vec::new();
		node.collect_interests(head, &mut narrower);
		if self.routes.interest_above(head) {
			return;
		}
		// Asked for before the narrower ones it covers are let go, so nothing retracts.
		self.emit(shared, head, true);
		for prefix in narrower {
			self.emit(shared, &prefix, false);
		}
	}

	/// Undo one [`Self::add_interest`] of `head`.
	fn remove_interest(&mut self, shared: &kio::Shared<SendCell<OriginState>>, head: &Path) {
		let listening = !self.listeners.is_empty();
		let narrower = self.routes.root.edit(head.parts(), Below::INTEREST, |node| {
			node.interests -= 1;
			(node.interests == 0 && listening).then(|| {
				let mut narrower = Vec::new();
				node.collect_interests(head, &mut narrower);
				narrower
			})
		});
		let Some(Some(narrower)) = narrower else {
			return;
		};
		if self.routes.interest_above(head) {
			return;
		}
		for prefix in narrower {
			self.emit(shared, &prefix, true);
		}
		self.emit(shared, head, false);
	}

	/// Tell every listener the covering set of interests gained or lost the
	/// absolute `prefix`.
	fn emit(&mut self, shared: &kio::Shared<SendCell<OriginState>>, prefix: &Path, wanted: bool) {
		let mut changes = Vec::new();
		for listener in &self.listeners {
			for relative in listener.asks(prefix) {
				// A head too long to root covers no path, so nothing reads it.
				let Ok(absolute) = listener.root.join(&relative) else {
					continue;
				};
				changes.push((
					listener.queue.clone(),
					absolute,
					relative,
					listener.link,
					listener.landing.clone(),
				));
			}
		}
		for (queue, absolute, prefix, link, landing) in changes {
			let snapshot = wanted.then(|| self.snapshot(shared, absolute, link, &landing));
			// A listener still registered has an open queue, except after the teardown,
			// whose snapshots are landed: dropping a refused one never takes this lock.
			let _ = queue.try_push(InterestChange {
				prefix,
				wanted,
				snapshot,
			});
		}
	}

	/// Register a [`Watch`] on the routes covering `path`.
	fn watch(&mut self, shared: &kio::Shared<SendCell<OriginState>>, path: &Path) -> Watch {
		let id = self.next_watch;
		self.next_watch += 1;
		let signal = self.routes.add_watch(path, id);
		Watch {
			shared: shared.clone(),
			path: path.clone(),
			id,
			signal,
		}
	}

	/// Recompute the best visible route presenting at `presented` (relative) for
	/// one cursor and deliver the change, if any.
	fn sync_cursor(routes: &RouteTable, cursor: &mut TableCursor, presented: &Path, gone: Gone) {
		// The entries presenting here are the ones announced at the absolute
		// prefix, or, for the cursor's own root, at the root and every prefix
		// above it (all of which present as the empty path). Among them, the most
		// specific claim wins outright, its tier ranked wherever each claim is filed,
		// so the metadata a cursor advertises matches what a request through it resolves.
		let own = cursor.horizon.node == NodeFilter::Own;
		let absolute = match presented.is_empty() {
			true => cursor.root.clone(),
			false => cursor.root.rejoin(presented),
		};
		let best = match presented.is_empty() {
			// Resolved as a request resolves it, demotions included.
			true if cursor.lookup => {
				let visible = |entry: &RouteEntry| cursor.visible(entry);
				routes.best_route(&cursor.root, cursor.horizon, &HashSet::new(), visible)
			}
			root => {
				let ranks_above = root && cursor.ranks_above();
				let best = |admit: &dyn Fn(&Identity) -> bool| {
					let visible = |entries: &Entries, entry: &RouteEntry| {
						cursor.visible(entry)
							&& entry.permits(&absolute)
							&& !(own && entries.has_legacy_transit() && entries.dominated(entry))
							&& admit(&entry.identity)
					};
					match ranks_above {
						true => routes.best_at_root(&absolute, own, visible),
						false => (routes.node(&absolute))
							.and_then(|entries| entries.best(own, |entry| visible(entries, entry))),
					}
				};
				RouteTable::demoting(&routes.demoted_at(&absolute, cursor.horizon.node), best)
			}
		};

		// A scope can file distinct announcements at the same prefix. Losing that overlap
		// doesn't withdraw the broader claim. A restart at the same announced prefix still
		// ends the old run so its readers can drain it.
		let displaced_current = own
			&& cursor.current.get(presented).is_some_and(|last| {
				best.is_none_or(|winner| winner.identity != last.identity)
					&& routes.node(&last.prefix).is_some_and(|entries| {
						entries.of(&last.identity).any(|entry| {
							cursor.visible(entry)
								&& entry.permits(&absolute)
								&& (entries.dominated(entry) || best.is_some_and(|winner| winner.below != entry.below))
						})
					})
			});
		let gone = if displaced_current { Gone::Offline } else { gone };

		cursor.update(presented, best, gone);
	}

	/// Register a cursor and replay the current best route per presented prefix.
	fn register_cursor(
		&mut self,
		shared: &kio::Shared<SendCell<OriginState>>,
		id: ConsumerId,
		mut cursor: TableCursor,
	) {
		// First, so the snapshots a session takes for these interests hold the cursor
		// unsynced from the start, through the scan below.
		if cursor.interested {
			for head in &cursor.heads {
				self.add_interest(shared, head);
			}
		}

		// Before the replay, which ranks the cursor's root row from it.
		if cursor.ranks_above() {
			self.routes.add_root(&cursor.root);
		}

		// The routes a cursor can see sit on the walk down to one of its heads or
		// somewhere beneath it, so only those subtrees are replayed.
		let mut presented: BTreeSet<Path> = BTreeSet::new();
		for head in &cursor.heads {
			let (above, at) = self.routes.split(head);
			let mut nodes = above;
			if let Some(node) = at {
				node.walk(&mut |node| nodes.push(node));
			}
			for entry in nodes.into_iter().flat_map(|node| node.entries.iter()) {
				if let Some(p) = cursor.presented(&entry.prefix) {
					presented.insert(p);
				}
			}
		}
		for p in &presented {
			Self::sync_cursor(&self.routes, &mut cursor, p, Gone::End);
		}
		for head in &cursor.heads {
			self.routes.add_cursor(head, id);
		}

		// The snapshots in flight it can see sit where its routes would, each counted once.
		let mut snapshots = Vec::new();
		for head in &cursor.heads {
			let (above, at) = self.routes.split(head);
			snapshots.extend(above.into_iter().flat_map(|node| node.snapshots.iter()));
			if let Some(node) = at {
				node.collect_snapshots(&mut snapshots);
			}
		}
		snapshots.retain(|snapshot| cursor.awaits(snapshot));
		snapshots.sort_unstable_by_key(|snapshot| snapshot.id);
		snapshots.dedup_by_key(|snapshot| snapshot.id);
		if !snapshots.is_empty() {
			cursor
				.state
				.read()
				.waiting
				.fetch_add(snapshots.len(), Ordering::Relaxed);
		}

		self.cursors.insert(id, cursor);
	}

	/// Hold every cursor `snapshot` can present on unsynced until it lands.
	fn add_snapshot(&mut self, prefix: &Path, snapshot: SnapshotEntry) {
		for id in self.routes.cursors_touching(prefix) {
			if let Some(cursor) = self.cursors.get(&id)
				&& cursor.awaits(&snapshot)
			{
				cursor.state.read().waiting.fetch_add(1, Ordering::Relaxed);
			}
		}
		self.routes
			.root
			.reach(prefix.parts(), Below::SNAPSHOT)
			.snapshots
			.push(snapshot);
	}

	/// The snapshot `id` at `prefix` landed: release the cursors it held.
	fn remove_snapshot(&mut self, prefix: &Path, id: u64) {
		let removed = self.routes.root.edit(prefix.parts(), Below::SNAPSHOT, |node| {
			let index = node.snapshots.iter().position(|snapshot| snapshot.id == id)?;
			Some(node.snapshots.swap_remove(index))
		});
		let Some(Some(snapshot)) = removed else {
			return;
		};
		for id in self.routes.cursors_touching(prefix) {
			let Some(cursor) = self.cursors.get(&id).filter(|cursor| cursor.awaits(&snapshot)) else {
				continue;
			};
			// Only the last landing changes what a synced waiter sees, so only it takes the
			// write guard and wakes. It zeroes the count and owes the queue in one critical
			// section, so no poll sees nothing waiting before the owed set is in. The table
			// lock keeps the count from moving between the two guards.
			{
				let state = cursor.state.read();
				if state.waiting.load(Ordering::Relaxed) > 1 {
					state.waiting.fetch_sub(1, Ordering::Relaxed);
					continue;
				}
			}
			match cursor.state.write() {
				Ok(mut state) => {
					state.waiting.store(0, Ordering::Relaxed);
					state.owe();
				}
				Err(state) => state.waiting.store(0, Ordering::Relaxed),
			}
		}
	}

	/// The best served route covering `path` (absolute) for a requester seeing
	/// `horizon`, skipping the `excluded` entry ids.
	///
	/// The most specific claim wins outright, so a narrow advertise-only
	/// announcement shadows a broad served one: requests under it resolve
	/// unroutable instead of being routed around it. A claim's specificity is its own
	/// prefix, wherever it is filed (see [`RouteEntry::specificity`]), and the claims of
	/// the winning tier rank together: the best served one by [`route_order`].
	///
	/// Only announced routes are candidates: an unannounced broadcast serves
	/// nobody, and does not shadow anything either. Routes `excluded` for the
	/// front's path are skipped. The hash tie-break is keyed on `path`, so
	/// equal-cost advertisers of one prefix share its paths. A broadcast
	/// published on this origin competes on cost like any other route and wins a
	/// tie. Only entries passing `only` are candidates at all, so the rest neither
	/// win nor shadow.
	fn best_route(
		&self,
		path: &Path,
		horizon: Horizon,
		excluded: &HashSet<u64>,
		only: impl Fn(&RouteEntry) -> bool,
	) -> Option<&RouteEntry> {
		self.routes.best_route(path, horizon, excluded, only)
	}

	/// Whether `identity` still serves `path` as a request would resolve it now: the winning
	/// route carries it, or, for a request `pinned` to it, a route of its own remains. The
	/// rule [`Consumer::lookup`] resolves by.
	fn still_serves(&self, path: &Path, horizon: Horizon, identity: &Identity, pinned: bool) -> bool {
		let Some(best) = self.best_route(path, horizon, &HashSet::new(), |_| true) else {
			return false;
		};
		if best.identity == *identity {
			return true;
		}
		pinned
			&& (self.routes)
				.best_of(path, horizon, &HashSet::new(), identity)
				.is_some()
	}
}

/// One-shot result of a dynamic broadcast request.
///
/// Stays `None` until a handler [`serve`](Request::serve)s (yielding the served
/// broadcast) or [`reject`](Request::reject)s (yielding an error). The producer is
/// dropped right after writing, closing the channel; kio checks the value before the closed
/// flag, so an awaiting requester still observes the final result.
#[derive(Default)]
struct PendingBroadcast {
	resolved: Option<Result<broadcast::Consumer, Error>>,
}

/// A front's verdict, which its requesters wait on: the identity it resolved, or the
/// error that ended it unresolved. A request joins the front only while that identity
/// still wins at the epoch the front serves, or before then, while the identity it
/// selected does. Each requester holds the front's broadcast from the moment it joins, so
/// this carries no handle that would keep the front held.
enum PendingFront {
	Resolving,
	/// Selected under the table lock so a requester never joins a beaten route.
	Selected(Incarnation),
	Serving(Incarnation),
	/// Serving a resolver answer, joinable only while the table still misses.
	Fallback(Incarnation),
	/// Existing requesters still get the last answer, but nobody can join between sources.
	Detached(Incarnation),
	Failed {
		error: Error,
		refused: bool,
	},
}

impl Claim {
	/// Stop keeping the origin's driver running: what a closed session left behind is no
	/// owner, and goes with the origin.
	#[cfg_attr(not(feature = "async"), expect(dead_code, reason = "async-only"))]
	pub(crate) fn disown(&self) {
		let keepalive = self
			.state
			.keepalive
			.lock()
			.unwrap_or_else(|err| err.into_inner())
			.take();
		drop(keepalive);
	}

	#[cfg_attr(not(any(feature = "async", test)), expect(dead_code, reason = "async-only"))]
	pub(super) fn request_validity(&self, path: &Path) -> Option<Selection> {
		let shared = &self.state.announcement.shared;
		let server = &self.server;
		let mut table = shared.lock();
		if table.closed {
			return None;
		}
		let entry = table.best_route(path, Horizon::default(), &HashSet::new(), |entry| {
			entry.server.as_ref().is_some_and(|entry| entry.is_clone(server))
		})?;
		let via = entry.via;
		let identity = entry.identity.clone();
		let active = table
			.best_route(path, Horizon::default(), &HashSet::new(), |entry| entry.via == via)
			.is_some_and(|entry| entry.identity == identity);
		let producer = kio::Producer::new(Selected {
			path: path.clone(),
			via,
			identity,
			current: active.then(kio::Producer::default),
			answering: active.then(kio::Producer::default),
		});
		let signal = producer.consume();
		let id = table.next_watch;
		table.next_watch += 1;
		table
			.routes
			.root
			.reach(path.parts(), Below::WATCH)
			.watches
			.push((id, WatchProducer::Selection(producer)));
		Some(Selection {
			shared: shared.clone(),
			path: path.clone(),
			id,
			signal,
		})
	}
}

impl ServeState {
	/// Resolve a pending request: cache an accepted broadcast for repeat
	/// requests, remove the queue entry, and wake the requesters.
	///
	/// Resolved while the queue's lock is held, so this linearizes with the
	/// teardown: either the teardown ran first (the `closed` check returns, its
	/// rejection stands) or this write lands first and the teardown finds the
	/// entry already gone. The queue lock is released before the channel guard
	/// drops, so the requester wakes outside it: an inline executor re-entering
	/// `request` from the wake must not find the non-reentrant lock
	/// still held.
	fn resolve(
		shared: &kio::Shared<Self>,
		path: &Path,
		producer: &kio::Producer<PendingBroadcast>,
		result: Result<broadcast::Consumer, Error>,
	) -> bool {
		let mut state = shared.lock();
		let Some(resolved) = state.answer(path, producer, result) else {
			return false;
		};
		if let Ok(mut pending) = producer.write() {
			pending.resolved.get_or_insert(resolved);
			drop(state);
		}
		true
	}

	/// Take the request off the queue and cache an accepted broadcast, returning what
	/// its requesters resolve with, or `None` once it is no longer ours to answer.
	fn answer(
		&mut self,
		path: &Path,
		producer: &kio::Producer<PendingBroadcast>,
		result: Result<broadcast::Consumer, Error>,
	) -> Option<Result<broadcast::Consumer, Error>> {
		self.take(path, producer)?;
		let state = self;
		let resolved = match result {
			Ok(broadcast) => {
				// If a live broadcast was already served for this path while we were
				// fetching upstream, dedup onto it and drop ours rather than replace
				// a good entry with a duplicate subscription. One its session retired
				// as this minted is closed, so ours takes the slot after all.
				match state
					.served
					.insert(path.clone(), broadcast.weak())
					.map(|weak| weak.consume())
				{
					Some(existing) if !existing.is_closed() => Ok(existing),
					Some(_) => {
						state.served.insert(path.clone(), broadcast.weak());
						Ok(broadcast)
					}
					None => Ok(broadcast),
				}
			}
			Err(err) => Err(err),
		};
		Some(resolved)
	}

	/// Admit an answer only while its request still belongs to this route identity.
	fn take(&mut self, path: &Path, producer: &kio::Producer<PendingBroadcast>) -> Option<()> {
		if self.closed {
			return None;
		}
		self.requests.remove_if(path, |p| p.is_clone(producer))?;
		Some(())
	}

	/// Release every request, queued or handed to a handler, and forget the answers served,
	/// because the route now names another identity. Returns the released
	/// requests for the caller to refuse once it holds no lock, since the refusal wakes
	/// their fronts. Those ask again under the new identity; the handler's answer to a
	/// released request is dropped.
	#[must_use = "the released requests must be refused"]
	fn renew(&mut self) -> Vec<kio::Producer<PendingBroadcast>> {
		// Counted before any release wakes a front, which reads the count without the lock.
		self.renewals.fetch_add(1, Ordering::Release);
		self.served = WeakCache::default();
		self.requests.drain_all()
	}

	/// Drop the still-pending entry, if it is still ours.
	fn forget(shared: &kio::Shared<Self>, path: &Path, producer: &kio::Producer<PendingBroadcast>) {
		shared.lock().requests.remove_if(path, |p| p.is_clone(producer));
	}
}

/// The viewer of an individual request. A shared, announced claim instead
/// aggregates readers and has no single requester.
pub struct Requester {
	identity: Option<Identity>,
	root: Path,
	scope: OriginScope,
	auth: crate::auth::Link,
}

impl Requester {
	/// The identity the viewer pinned, if any.
	pub fn identity(&self) -> Option<&Identity> {
		self.identity.as_ref()
	}

	/// Whether this viewer can currently read an absolute, pre-mount path.
	/// The session checks this independently for the lifetime of the answer.
	pub fn permits(&self, source: &Path) -> bool {
		self.scope.permits(source)
			&& source.strip_prefix(&self.root).is_some_and(|relative| {
				self.auth
					.within_limit(crate::auth::Direction::Publish, relative.as_str())
			})
	}
}

/// A local selection. Clone the same selection for repeated requests and create
/// a fresh one when replacing its contents. Existing reads retain their selection.
/// Overlapping requests for the same path on a session share one selection
/// until the last request ends or the broadcast closes.
#[derive(Clone)]
#[cfg_attr(not(feature = "async"), expect(dead_code, reason = "session answers are async-only"))]
pub struct Unlisted {
	identity: Identity,
	source: Path,
	broadcast: broadcast::Consumer,
}

impl Unlisted {
	/// Bind a fresh identity to a held broadcast and the absolute path authorizing it.
	pub fn new(source: Path, broadcast: impl Consume<broadcast::Consumer>) -> Self {
		Self {
			identity: Identity::random(),
			source,
			broadcast: broadcast.consume(),
		}
	}

	/// The identity a pinned request must name to read this selection.
	pub fn identity(&self) -> &Identity {
		&self.identity
	}
}

type Handler = dyn Fn(Request<UnlistedClaim>) + Send + Sync + RefUnwindSafe;
type Reply = Option<Result<Unlisted, Error>>;

/// An individual viewer's claim on a table miss. Only an authorized
/// selection can answer it. Dropping the request refuses it.
pub struct UnlistedClaim {
	path: Path,
	requester: Arc<Requester>,
	producer: kio::Producer<Reply>,
}

/// A pending request for a broadcast to be served on demand.
///
/// For an [unlisted claim](Consumer::with_unlisted), inspect the requester
/// and answer with `serve_unlisted` or `reject` on `Request<UnlistedClaim>`.
///
/// For a listed claim, yielded by [`Claim::poll_requested`]. The requester is awaiting inside
/// [`Consumer::request`]. Answer it one of three ways: [`serve`](Self::serve) a
/// broadcast already held, under the prefix route's identity; create the path's own
/// exact route with [`route`](Self::route), a stream of its own; or
/// [`reject`](Self::reject) it with an error. Dropping it rejects it.
///
/// Serve a held broadcast without announcing an exact route:
///
/// ```
/// fn answer(request: moq_net::origin::Request, broadcast: moq_net::broadcast::Consumer) {
///     request.serve(broadcast);
/// }
/// ```
pub struct Request<C = ListedClaim>(C);

/// A listed claim shared by all readers waiting on the same path.
pub struct ListedClaim {
	// Absolute path that was requested.
	path: Path,

	// Result channel back to the awaiting requester(s). Writing `resolved` and dropping
	// this wakes them with the outcome.
	producer: kio::Producer<PendingBroadcast>,

	// The queue this request came from, so `serve` can cache the served
	// broadcast for repeat requests.
	home: kio::Shared<ServeState>,

	// Applications can create routes in this origin; a session-forwarded request
	// can only serve its peer's already-routed broadcast.
	publisher: Option<Arc<Producer>>,
}

impl Request<UnlistedClaim> {
	/// The absolute path that was requested.
	pub fn path(&self) -> &Path {
		&self.0.path
	}

	/// The viewer whose grant will govern this selection.
	pub fn requester(&self) -> &Requester {
		&self.0.requester
	}

	/// Serve an unlisted selection under its source grant.
	pub fn serve_unlisted(self, selection: Unlisted) {
		if self.requester().identity().is_some_and(|id| id != selection.identity()) {
			self.reject(Error::Stream(crate::StreamError::Unroutable));
		} else {
			self.answer(Ok(selection));
		}
	}

	/// Refuse this viewer's request.
	pub fn reject(self, err: Error) {
		self.answer(Err(err));
	}

	fn answer(self, answer: Result<Unlisted, Error>) {
		if let Ok(mut pending) = self.0.producer.write() {
			*pending = Some(answer);
		}
	}

	/// Ready once the viewer no longer waits for the answer.
	#[cfg_attr(feature = "async", kio::wrapper)]
	pub fn poll_unwanted(&self, waiter: &kio::Waiter) -> Poll<()> {
		self.0.producer.poll_wanted_changed(waiter, true).map(|_| ())
	}
}

impl Request {
	/// The absolute path that was requested.
	pub fn path(&self) -> &Path {
		&self.0.path
	}

	/// Answer with the path's own exact route, owning a new broadcast.
	///
	/// The route mints its own identity unless `options` names one, as [`Producer::route`]
	/// does: the job is its own stream, so a job that ends and restarts beneath the same
	/// prefix is a new stream at its path, and the prefix route keeps its identity and
	/// keeps answering later requests. A reader that resolved the path through the prefix
	/// route moves to the job's identity as a new stream: a follower is handed the job's
	/// broadcast, and a request pinned to the prefix route's identity is refused. Created
	/// visible, the route announces now and releases the requesters waiting on its path,
	/// which resolve it afresh. Created [`RouteOptions::hidden`], they wait until
	/// [`Route::announce`], so the job can fill its catalog first; dropping the route
	/// before then refuses them.
	///
	/// At the prefix route's own path, the job may cost no more than the prefix route: both
	/// rank in one tier, where cost comes first, so a pricier job would lose its path to the
	/// prefix route, which would ask for another job. Neither may be re-priced past the other
	/// while both are visible.
	///
	/// Fails with [`StreamError::Unroutable`](crate::StreamError::Unroutable) on a request a session forwarded, which can only
	/// [`serve`](Self::serve) its peer's broadcast, when `options` price the job above its
	/// prefix route at that route's own path, refusing the requesters, and, announcing
	/// nothing, once the request was released or its prefix route retracted. Otherwise it
	/// fails as [`Producer::route`] does.
	pub fn route(self, options: RouteOptions) -> Result<Route, Error> {
		let claim = self.0;
		let publisher = claim
			.publisher
			.clone()
			.ok_or(Error::Stream(crate::StreamError::Unroutable))?;
		let path = claim.path.clone();
		publisher.exact(path, options, Some(claim))
	}

	/// Serve a held broadcast under this prefix route without announcing an exact route.
	///
	/// The answer belongs to the prefix route's identity at this path: every answer for
	/// that path must continue the same key space and bytes. Start a new prefix
	/// route to serve different content there. For a job that may restart independently,
	/// use [`Self::route`], whose route carries its own identity.
	pub fn serve(self, broadcast: impl Consume<broadcast::Consumer>) {
		let claim = self.0;
		let _ = ServeState::resolve(&claim.home, &claim.path, &claim.producer, Ok(broadcast.consume()));
	}

	/// Reject the request, resolving every awaiting requester with `err`.
	pub fn reject(self, err: Error) {
		let claim = self.0;
		let _ = ServeState::resolve(&claim.home, &claim.path, &claim.producer, Err(err));
	}

	/// Ready once no requester waits on the answer any more: each left, or the relay
	/// moved it to another route. Final: a later requester gets a new request.
	#[cfg_attr(feature = "async", kio::wrapper)]
	pub fn poll_unwanted(&self, waiter: &kio::Waiter) -> Poll<()> {
		// A front adds a requester only through `kio::Producer::join`, which never takes
		// the count from zero, so once unwanted it stays so.
		self.0.producer.poll_wanted_changed(waiter, true).map(|_| ())
	}
}

impl Drop for ListedClaim {
	fn drop(&mut self) {
		// Handed off but neither accepted nor rejected: drop the still-pending entry so its
		// producer clone (plus this one) closes the channel, resolving coalesced requesters to
		// `Unroutable` rather than hanging.
		//
		// The identity guard matters: `serve`/`reject` already removed our entry and released
		// the lock before we run, so a concurrent request for the same path may have registered
		// a *new* one here. Removing unconditionally would clobber it, stranding its requesters.
		ServeState::forget(&self.home, &self.path, &self.producer);
	}
}

/// The immediate table lookup serving a peer without initiating application discovery.
// private: capability gap
pub(crate) struct Lookup {
	inner: RequestState,
	// The path the requester asked for, relative to its cursor's root. Stamped on the
	// resolved broadcast (see [`broadcast::Info::path`]) because a handler is free to
	// serve a broadcast created somewhere else entirely, or at no path at all.
	path: Path,
	// Egress scope applied to the resolved broadcast, so its reads are attributed.
	// Empty (no-op) for an untagged consumer.
	stats: stats::Scope,
	// The identity the requester named, if any: the front may resolve on another one
	// when the route changes while the request is in flight.
	identity: Option<Identity>,
}

enum RequestState {
	// Unroutable at request time: resolves immediately with this error. Baked in so
	// `request` itself stays infallible.
	Failed(Error),
	// The selected claim refused at request time: resolves immediately with
	// [`StreamError::Unroutable`], final as a front's refusal is.
	Refused,
	// Joined a front: resolves with the front's broadcast once its verdict is in, held
	// from the moment of joining so the front cannot retire under the requester.
	Pending {
		front: kio::Consumer<PendingFront>,
		broadcast: broadcast::Consumer,
	},
}

impl Lookup {
	fn failed(error: Error) -> Self {
		Self::new(RequestState::Failed(error))
	}

	fn refused() -> Self {
		Self::new(RequestState::Refused)
	}

	fn queued(front: kio::Consumer<PendingFront>, broadcast: broadcast::Consumer) -> Self {
		Self::new(RequestState::Pending { front, broadcast })
	}

	fn new(inner: RequestState) -> Self {
		Self {
			inner,
			path: Path::default(),
			stats: stats::Scope::default(),
			identity: None,
		}
	}

	/// Refuse a resolution on any identity but `identity`.
	fn with_identity(mut self, identity: Option<Identity>) -> Self {
		self.identity = identity;
		self
	}

	fn with_path(mut self, path: Path) -> Self {
		self.path = path;
		self
	}

	/// The egress scope the resolved broadcast's reads are attributed to.
	fn with_stats(mut self, scope: stats::Scope) -> Self {
		self.stats = scope;
		self
	}

	/// Stamp a resolved broadcast with the path this cursor asked for, its egress scope,
	/// and the identity of the route it resolved through.
	fn hand_out(&self, broadcast: broadcast::Consumer, incarnation: Incarnation) -> broadcast::Consumer {
		broadcast
			.with_path(self.path.clone())
			.with_incarnation(incarnation, self.stats.clone())
	}

	/// Poll for the requested broadcast without blocking.
	pub fn poll_ok(&self, waiter: &kio::Waiter) -> Poll<Result<broadcast::Consumer, Error>> {
		match &self.inner {
			RequestState::Failed(error) => Poll::Ready(Err(error.clone())),
			RequestState::Refused => Poll::Ready(Err(Error::Stream(crate::StreamError::Unroutable))),
			RequestState::Pending { front, broadcast } => Poll::Ready(
				match ready!(front.poll(waiter, |state| match &**state {
					PendingFront::Resolving | PendingFront::Selected(_) => Poll::Pending,
					PendingFront::Serving(token) | PendingFront::Fallback(token) | PendingFront::Detached(token) =>
						Poll::Ready(Ok(token.clone())),
					PendingFront::Failed { error, .. } => Poll::Ready(Err(error.clone())),
				})) {
					// Another identity than the one named: never hand it out.
					Ok(Ok(incarnation)) if self.identity.as_ref().is_some_and(|named| *named != incarnation.0) => {
						Err(Error::Stream(crate::StreamError::Unroutable))
					}
					Ok(Ok(incarnation)) => Ok(self.hand_out(broadcast.clone(), incarnation)),
					Ok(Err(err)) => Err(err),
					// The front's driver went away without a verdict: nobody could route it.
					Err(_closed) => Err(Error::Stream(crate::StreamError::Unroutable)),
				},
			),
		}
	}
}

impl kio::Task for Lookup {
	type Output = Result<broadcast::Consumer, Error>;

	fn poll(&mut self, waiter: &kio::Waiter) -> Poll<Self::Output> {
		self.poll_ok(waiter)
	}
}

/// An owned broadcast resolution, driven by polling or awaiting it.
pub struct Requesting {
	consumer: Consumer,
	path: Path,
	// Asks sessions to discover the path for as long as this waits on it.
	interest: Option<Interest>,
	// The covering routes, watched since the generation the last ask saw.
	watch: Option<(Watch, u64)>,
	// The ask in flight, dropped once it fails `Unroutable` until the routes move.
	request: Option<Lookup>,
	// The identity every ask is pinned to, if any.
	identity: Option<Identity>,
	// A finite request owns discovery and can conclude absence once its initial set lands.
	discovery: Option<Follow>,
	routed: bool,
}

impl Requesting {
	/// A lookup is awaiting an answer, as opposed to watching for a route to appear.
	pub(super) fn awaiting_answer(&self) -> bool {
		self.request.is_some()
	}

	/// Poll for the requested identity, retrying only after its covering routes change.
	pub fn poll_ok(&mut self, waiter: &kio::Waiter) -> Poll<Result<broadcast::Consumer, Error>> {
		loop {
			if let Some(discovery) = &mut self.discovery {
				// Sync is an event, not a deadline: sessions hold it from the moment the
				// interest is created until the initial announcement set is delivered. Read it
				// before draining the routes, so a session delivering its set and syncing
				// between the two reads never leaves that set unseen.
				let synced = discovery.poll_synced(waiter).is_ready();
				loop {
					match discovery.poll_next(waiter) {
						Poll::Ready(Some(RouteEvent {
							kind: RouteKind::End | RouteKind::Offline,
							..
						})) => self.routed = false,
						Poll::Ready(Some(RouteEvent {
							kind: RouteKind::Start | RouteKind::Restart | RouteKind::Update,
							..
						})) => self.routed = true,
						Poll::Ready(None) => return Poll::Ready(Err(Error::Closed)),
						Poll::Pending => break,
					}
				}
				// The winner says nothing of a pinned identity, which follows its own routes: a pinned
				// request concludes only from a lookup the routes have not moved since.
				let absent = self.identity.is_none() && !self.routed && !self.consumer.has_resolver();
				if self.request.is_none()
					&& synced && (absent || self.watch.as_ref().is_some_and(|(watch, seen)| watch.seen() == *seen))
				{
					return Poll::Ready(Err(Error::Stream(crate::StreamError::Unroutable)));
				}
			}

			match (&self.watch, &self.request) {
				(_, Some(request)) => match ready!(request.poll_ok(waiter)) {
					Ok(broadcast) => return Poll::Ready(Ok(broadcast)),
					Err(Error::Stream(crate::StreamError::Unroutable)) => {
						// The front already distinguishes a selected handler's refusal
						// from route churn; retain that verdict rather than infer it from
						// unrelated changes a prepared answer makes to the table.
						let refused = match &request.inner {
							RequestState::Pending { front, .. } => {
								matches!(*front.read(), PendingFront::Failed { refused: true, .. })
							}
							RequestState::Refused => true,
							RequestState::Failed(_) => false,
						};
						if refused {
							return Poll::Ready(Err(Error::Stream(crate::StreamError::Unroutable)));
						}
						self.request = None;
					}
					Err(err) => return Poll::Ready(Err(err)),
				},
				(Some((watch, seen)), None) => {
					ready!(watch.poll_changed(waiter, *seen));
					self.watch = None;
				}
				(None, None) => {
					// Ask only once every session feeding the path has delivered its initial set,
					// so the lookup ranks the routes its peers announced alongside this origin's
					// own: a costly or full local claim must not answer, or refuse, for a path a
					// cheaper peer route is about to cover.
					if let (None, Some(discovery)) = (&self.identity, &self.discovery) {
						ready!(discovery.poll_sources_synced(waiter));
					}
					// `Unroutable` is a verdict of the routes covering the path as they
					// stood when the request was made. Re-asking the same routes would
					// spin, so watch them before asking and wait for them to move (a
					// route arriving or retracting, an identical standby swapping in, a
					// local broadcast announcing at the path), then try again. A change
					// between the ask and the wait bumps the watch first, so that retry
					// is immediate; the teardown pokes every watch, so a closed origin
					// is observed on the next pass.
					let mut table = self.consumer.shared.lock();
					if table.closed {
						return Poll::Ready(Err(Error::Closed));
					}
					let named = match self.consumer.root.join(&self.path) {
						Ok(named) => named,
						Err(err) => return Poll::Ready(Err(err.into())),
					};
					let Some(resolved) = self.consumer.scope.resolve(&named) else {
						return Poll::Ready(Err(BoundsExceeded.into()));
					};
					let watch = table.watch(&self.consumer.shared, &resolved);
					let seen = watch.seen();
					if self.interest.is_none() && self.discovery.is_none() && self.consumer.interested {
						let resolved = resolved.clone();
						self.interest = Some(Interest::new(&mut table, &self.consumer.shared, resolved));
					}
					drop(table);
					self.watch = Some((watch, seen));
					self.request = Some(
						self.consumer
							.lookup_inner(self.path.clone(), self.identity.as_ref(), false)
							.into_inner(),
					);
				}
			}
		}
	}
}

impl kio::Task for Requesting {
	type Output = Result<broadcast::Consumer, Error>;

	fn poll(&mut self, waiter: &kio::Waiter) -> Poll<Self::Output> {
		self.poll_ok(waiter)
	}
}

/// Waits for an identity to stop serving a path, watching the routes covering it. Unlike
/// the broadcast a request resolved, which also closes once its last holder lets it go, this
/// ends only when the routes move to another identity or away. Created by [`Consumer::moved`].
pub(super) struct Moved {
	consumer: Consumer,
	path: Path,
	identity: Identity,
	pinned: bool,
	// The covering routes, watched since the generation the last check saw.
	watch: Option<(Watch, u64)>,
}

impl Moved {
	/// Ready once `identity` no longer serves the path, or the origin closed.
	pub(super) fn poll(&mut self, waiter: &kio::Waiter) -> Poll<()> {
		loop {
			if let Some((watch, seen)) = &self.watch {
				ready!(watch.poll_changed(waiter, *seen));
			}
			let named = match self.consumer.root.join(&self.path) {
				Ok(named) if self.consumer.scope.permits(&named) => named,
				_ => return Poll::Ready(()),
			};
			let Some(absolute) = self.consumer.scope.resolve(&named) else {
				return Poll::Ready(());
			};
			let mut state = self.consumer.shared.lock();
			if state.closed {
				return Poll::Ready(());
			}
			// Read the generation under the lock that decides, so a change after it bumps
			// the watch and the next pass checks again. Filling an empty slot drops no watch,
			// whose drop takes this lock.
			match &mut self.watch {
				Some((watch, seen)) => *seen = watch.seen(),
				None => {
					let watch = state.watch(&self.consumer.shared, &absolute);
					let seen = watch.seen();
					self.watch = Some((watch, seen));
				}
			}
			let horizon = self.consumer.horizon.effective(&state.routes, &absolute);
			let serves = state.still_serves(&absolute, horizon, &self.identity, self.pinned);
			drop(state);
			if !serves {
				return Poll::Ready(());
			}
		}
	}
}

/// Derive a read view from a handle.
///
/// Lets APIs accept either a producer or a consumer (e.g.
/// `Client::with_publisher`). The blanket `&T` impl means you can
/// pass by value (`foo(x)`) to hand off ownership, or by reference (`foo(&x)`)
/// to keep it, without spelling out `.consume()`.
pub trait Consume<T> {
	/// Derive a read view (a consumer) from this handle.
	fn consume(&self) -> T;
}

impl<T, U: Consume<T>> Consume<T> for &U {
	fn consume(&self) -> T {
		(**self).consume()
	}
}

impl Consume<Consumer> for Producer {
	fn consume(&self) -> Consumer {
		// Mirrors the inherent `Producer::consume`; inlined to avoid the
		// inherent-vs-trait `consume` ambiguity. Untagged: egress is tagged
		// separately from ingress.
		Consumer::from_producer(self, stats::Session::default())
	}
}

impl Consume<Consumer> for Consumer {
	fn consume(&self) -> Consumer {
		self.clone()
	}
}

impl Consume<broadcast::Consumer> for broadcast::Producer {
	fn consume(&self) -> broadcast::Consumer {
		// The inherent `consume` shadows this trait method, so this delegates.
		self.consume()
	}
}

impl Consume<broadcast::Consumer> for broadcast::Consumer {
	fn consume(&self) -> broadcast::Consumer {
		self.clone()
	}
}

impl Consume<track::Consumer> for track::Producer {
	fn consume(&self) -> track::Consumer {
		self.consume()
	}
}

impl Consume<track::Consumer> for track::Consumer {
	fn consume(&self) -> track::Consumer {
		self.clone()
	}
}

/// Cheap read handle over an origin's route table.
///
/// Clones share the underlying state without allocating any per-cursor
/// resources. To receive route announcements, call [`Self::announced`]; to
/// resolve a path into a broadcast, call [`Self::request`].
#[derive(Clone)]
pub struct Consumer {
	unlisted: Option<Arc<Handler>>,
	// Identity of the origin this consumer was derived from.
	node: NonZeroU64,
	max_hops: NonZeroUsize,
	scope: OriginScope,

	// A prefix that is automatically stripped from all paths.
	root: Path,

	// The origin's shared state: the route table, announce cursors, and the
	// remotely-served fronts.
	shared: kio::Shared<SendCell<OriginState>>,

	// Egress stats context. Broadcasts handed out through this consumer (and any
	// handle derived from them) are attributed to it (reads counted on the
	// publisher/egress side). Empty (no-op) unless a session tagged this handle.
	stats: stats::Session,

	// Split horizon: routes whose hop chain or announcing session (`via`) is the
	// excluded peer are invisible to `announced` and skipped by
	// `request`, so a peer is never served (or advertised) its own
	// content back. A local view (`Self::local`) hides peer routes the same way,
	// and a view taken from an upstream handle hides upstream routes.
	horizon: Horizon,

	// Which routes beneath a hidden (`.`-prefixed) segment `announced` reports.
	hidden: Hidden,

	// Whether `announced` also reports routes whose subtree only overlaps the scope.
	covering: bool,

	// Whether this handle's announcement streams and routed requests count as
	// interests, so a session fed into the origin asks its peer about them. Off
	// for a session serving its peer (see `Self::serving`).
	interested: bool,

	// Whether this origin forwards; see [`Config::proxy`].
	proxy: bool,

	// The link of the producer this consumer was taken from; see [`Producer::with_link`].
	link: Link,

	// The cache policy remote fronts inherit, mirroring what
	// `route` gives a local front.
	pool: cache::Pool,
	cache_duration: Option<Duration>,

	// Non-owning submission handle to the origin's [`Driver`], for the front
	// watcher a routed `request` spawns. Non-owning so a lingering
	// read handle never keeps the driver from finishing.
	tasks: TasksWeak,

	// The driver's clock and timers, threaded into fronts for the track idle
	// linger.
	timers: Deadlines,
}

/// Each session indexes its own in-flight and active selections. Only the
/// requests hold them alive, including a FETCH that outlasts its SUBSCRIBE.
#[derive(Default)]
pub(crate) struct Bindings(std::sync::Mutex<HashMap<Path, std::sync::Weak<Binding>>>);

#[cfg_attr(not(feature = "async"), expect(dead_code, reason = "session answers are async-only"))]
pub(crate) struct Binding {
	session: crate::auth::Link,
	path: Path,
	identity: Option<Identity>,
	answer: kio::Consumer<Reply>,
}

#[cfg(feature = "async")]
impl Binding {
	fn acquire(requester: &Requester, path: &Path) -> (Arc<Self>, Option<kio::Producer<Reply>>) {
		let session = &requester.auth;
		let mut bindings = session.bindings().0.lock().unwrap();
		let previous = bindings.get(path).and_then(std::sync::Weak::upgrade);
		if let Some(binding) = &previous {
			let answer = binding.answer.read();
			let live = match &*answer {
				None => !answer.is_closed(),
				Some(Ok(selection)) => !selection.broadcast.is_closed(),
				Some(Err(_)) => false,
			};
			if live {
				return (binding.clone(), None);
			}
		}
		let ask = kio::Producer::default();
		let binding = Arc::new(Self {
			session: session.clone(),
			path: path.clone(),
			answer: ask.consume(),
			identity: requester.identity.clone(),
		});
		bindings.insert(path.clone(), Arc::downgrade(&binding));
		// Retiring a closed selection can run its destructor, which takes this lock.
		drop(bindings);
		(binding, Some(ask))
	}
}

impl Drop for Binding {
	fn drop(&mut self) {
		let mut bindings = self
			.session
			.bindings()
			.0
			.lock()
			.unwrap_or_else(std::sync::PoisonError::into_inner);
		if bindings
			.get(&self.path)
			.is_some_and(|entry| std::ptr::eq(entry.as_ptr(), self))
		{
			bindings.remove(&self.path);
		}
	}
}

#[cfg(feature = "async")]
struct Miss {
	path: Path,
	binding: Option<Arc<Binding>>,
	handler: Arc<Handler>,
	name: Path,
	requester: Arc<Requester>,
	stats: stats::Scope,
}

#[cfg(feature = "async")]
enum Source {
	Table,
	Miss(Box<Miss>),
	Selected(Box<broadcast::Consumer>),
}

/// A session request retains its own authority, never shared with other
/// requests for the same path. A joining FETCH inherits the source gate and binding.
#[cfg(feature = "async")]
pub(crate) struct Admission {
	pub auth: crate::auth::Gate,
	source: Source,
}

#[cfg(feature = "async")]
impl Admission {
	pub fn table(gate: crate::auth::Gate) -> Self {
		Self {
			auth: gate,
			source: Source::Table,
		}
	}

	pub fn pending(&self) -> bool {
		matches!(self.source, Source::Miss(_))
	}

	pub fn selected(&self) -> Option<&broadcast::Consumer> {
		match &self.source {
			Source::Selected(broadcast) => Some(broadcast),
			_ => None,
		}
	}

	/// Run the handler only after request credentials have joined the session.
	pub fn poll_select(&mut self, waiter: &kio::Waiter) -> Poll<Result<(), Error>> {
		let Source::Miss(miss) = &mut self.source else {
			return Poll::Ready(Ok(()));
		};
		let (binding, answer) = loop {
			let binding = miss.binding.get_or_insert_with(|| {
				let (binding, ask) = Binding::acquire(&miss.requester, &miss.path);
				if let Some(producer) = ask {
					(miss.handler)(Request(UnlistedClaim {
						path: miss.name.clone(),
						requester: miss.requester.clone(),
						producer,
					}));
				}
				binding
			});
			let reply = ready!(binding.answer.poll(waiter, |state| match &**state {
				Some(answer) => Poll::Ready(answer.clone()),
				None => Poll::Pending,
			}))
			.unwrap_or_else(|_| Err(Error::Stream(crate::StreamError::Unroutable)));
			match reply {
				Ok(answer) => break (binding, answer),
				// A refusal can be specific to the identity that prompted the lookup.
				// Let a different pin (or an unpinned reader) make its own claim.
				Err(_) if binding.identity != miss.requester.identity => miss.binding = None,
				Err(err) => return Poll::Ready(Err(err)),
			}
		};
		if miss.requester.identity().is_some_and(|id| id != answer.identity()) {
			return Poll::Ready(Err(Error::Stream(crate::StreamError::Unroutable)));
		}
		let Some(source) = answer
			.source
			.strip_prefix(&miss.requester.root)
			.filter(|_| miss.requester.scope.permits(&answer.source))
		else {
			return Poll::Ready(Err(Error::Stream(crate::StreamError::Unauthorized)));
		};
		self.auth.select(source, binding.clone());
		self.source = Source::Selected(Box::new(
			answer
				.broadcast
				.with_path(miss.path.clone())
				.with_incarnation(Incarnation(answer.identity, 0), miss.stats.clone()),
		));
		Poll::Ready(Ok(()))
	}
}

impl Consumer {
	pub(super) fn resolver_watch(&self, path: &Path) -> Option<(Watch, u64)> {
		let mut table = self.shared.lock();
		table.resolver.as_ref()?;
		let watch = table.watch(&self.shared, &self.resolve(path)?);
		let seen = watch.signal.read().reroute;
		Some((watch, seen))
	}

	fn has_resolver(&self) -> bool {
		self.shared.read().resolver.is_some()
	}

	#[cfg(feature = "async")]
	pub(crate) fn local_publish(&self) -> Option<OriginId> {
		(self.link == Link::Local).then(|| self.shared.read().id)
	}

	#[cfg(feature = "async")]
	pub(crate) fn ingress(mut self, peer: crate::NodeId) -> Self {
		if self.has_resolver() {
			self.horizon.ingress = Some(peer);
		}
		self
	}

	#[cfg(feature = "async")]
	pub(crate) fn pin_node(mut self, node: crate::route::NodeName) -> Option<Self> {
		if !self.has_resolver() {
			return None;
		}
		self.horizon.pin = Some(node);
		Some(self.with_node(NodeFilter::Route { node }))
	}

	/// Handle session requests on a table miss without creating any advertisement.
	/// The consumer's static scope must cover both names. The live session
	/// subscribe limit must cover the selected source. The peer must allow
	/// publication at the requested name.
	///
	/// The first requester supplies the lookup identity. A refusal applies to
	/// waiters with that same identity. Concurrent and later requests reuse the selection
	/// while any read is active and the broadcast is open. Each request still
	/// checks its own identity and live grant. Explicit routes take precedence.
	///
	/// The handler receives an owned [`Request<UnlistedClaim>`](Request) outside the table lock. It can
	/// hand the request to another task for asynchronous resolution. Do not
	/// block the driver. Dropping the request refuses it.
	pub fn with_unlisted(
		mut self,
		handler: impl Fn(Request<UnlistedClaim>) + Send + Sync + RefUnwindSafe + 'static,
	) -> Self {
		self.unlisted = Some(Arc::new(handler));
		self
	}

	#[cfg(feature = "async")]
	pub(crate) fn request_gate(&self, auth: &crate::auth::Link, path: &Path, identity: Option<&Identity>) -> Admission {
		let gate = crate::auth::Gate::new(auth.clone(), path.clone(), crate::auth::Direction::Publish);
		let mut admission = Admission::table(gate);
		let Some(handler) = &self.unlisted else {
			return admission;
		};
		let Ok(named) = self.root.join(path) else {
			return admission;
		};
		if self.link != Link::Local
			|| !self.scope.permits(&named)
			|| !auth.within_grant(crate::auth::Direction::Publish, path.as_str())
		{
			return admission;
		}
		let Some(absolute) = self.scope.resolve(&named) else {
			return admission;
		};
		{
			let state = self.shared.lock();
			let horizon = self.horizon.effective(&state.routes, &absolute);
			if state.closed
				|| state
					.best_route(&absolute, horizon, &HashSet::new(), |_| true)
					.is_some()
			{
				return admission;
			}
		}
		let requester = Arc::new(Requester {
			root: self.root.clone(),
			scope: self.scope.clone(),
			identity: identity.cloned(),
			auth: auth.clone(),
		});
		admission.source = Source::Miss(Box::new(Miss {
			path: path.clone(),
			binding: None,
			handler: handler.clone(),
			name: named.clone(),
			requester,
			stats: self.stats.egress(&named),
		}));
		admission
	}

	fn from_producer(producer: &Producer, stats: stats::Session) -> Self {
		Self {
			unlisted: None,
			node: producer.node,
			max_hops: producer.max_hops,
			scope: producer.scope.clone(),
			root: producer.root.clone(),
			shared: producer.shared.clone(),
			stats,
			horizon: Horizon {
				upstream: producer.link == Link::Upstream,
				..Horizon::default()
			},
			hidden: Hidden::default(),
			covering: false,
			interested: true,
			proxy: producer.proxy,
			link: producer.link,
			pool: producer.pool.clone(),
			cache_duration: producer.cache_duration,
			tasks: producer.tasks.downgrade(),
			timers: producer.timers.clone(),
		}
	}

	/// Returns this origin's Node ID, random for each run.
	pub fn node(&self) -> crate::NodeId {
		self.node.into()
	}

	/// A clone that never serves the given peer its own data: routes whose hop
	/// chain contains `peer`, or whose announcing session is `peer`, are invisible
	/// and never resolved from, matching what the announce loop advertises to them.
	/// Sessions apply this once they learn the peer's origin id. Hop 0 identifies
	/// nobody, so the announcing session's assigned identity is what keeps an
	/// anonymous route from echoing back. Pass [`Hop::UNKNOWN`] for an anonymous
	/// peer.
	#[cfg_attr(not(any(feature = "async", test)), expect(dead_code, reason = "async-only"))]
	pub(crate) fn excluding(mut self, peer: Hop) -> Self {
		self.horizon.exclude = Some(peer);
		self
	}

	/// The Node ID a moq-lite-07 session declares when it answers its peer from this
	/// handle and takes what the peer publishes into `subscribe`: this origin's, when it
	/// forwards, the application linked the session to a cluster peer, and neither handle
	/// confines the peer to part of the tree, nor this one to the local view. `None` for
	/// every other session, which exchanges claims and no routes.
	#[cfg_attr(not(any(feature = "async", test)), expect(dead_code, reason = "async-only"))]
	pub(crate) fn node_id(&self, subscribe: &Producer) -> Option<crate::route::NodeName> {
		let whole = |root: &Path, scope: &OriginScope| {
			root.is_empty()
				&& scope.allowed.matches("")
				&& scope.excluded.is_empty()
				&& scope.hidden.is_empty()
				&& scope.mounts.is_empty()
				&& scope.exact.is_whole()
		};
		let routing = self.proxy
			&& !self.horizon.local
			&& subscribe.link() != Link::Local
			&& self.shared.is_clone(&subscribe.shared)
			&& whole(&self.root, &self.scope)
			&& whole(subscribe.root(), &subscribe.scope);
		routing.then(|| self.route_node().me())
	}

	/// The route layer node every lite-07 session on this origin shares, created on
	/// first use along with the task that feeds it the routes this node serves
	/// itself: everything in the table the route layer did not select. It is caught up
	/// with the table on every call, so a stream registered next presents what the
	/// table holds now, not what the driver last fed it.
	#[cfg_attr(not(any(feature = "async", test)), expect(dead_code, reason = "async-only"))]
	pub(crate) fn route_node(&self) -> crate::route::Node {
		let existing = self.shared.lock().route_node.clone();
		let (node, own) = existing.unwrap_or_else(|| self.create_route_node());
		if let Some(own) = own.upgrade() {
			// Catching up wakes the node's streams and the feeder's own cursors. Those wakes
			// wait for the feeder's lock: a waker may poll a session inline, which calls back here.
			let _hold = kio::hold();
			lock_own(&own).catch_up();
		}
		node
	}

	fn create_route_node(&self) -> (crate::route::Node, std::sync::Weak<std::sync::Mutex<OwnClaims>>) {
		// The whole table, counted against no session: only origin-wide state, so the node
		// is the same whichever handle creates it. No `..self` here, so a new per-handle
		// field cannot leak in.
		let own = |upstream, local| Self {
			unlisted: None,
			node: self.node,
			max_hops: self.max_hops,
			scope: OriginScope::default(),
			root: Path::default(),
			shared: self.shared.clone(),
			stats: stats::Session::default(),
			horizon: Horizon {
				node: NodeFilter::Own,
				upstream,
				local,
				..Horizon::default()
			},
			hidden: Hidden {
				include: true,
				from: None,
			},
			// Feeding the node is no reason to ask any peer about anything, as when serving.
			covering: true,
			interested: false,
			proxy: false,
			link: Link::Local,
			pool: self.pool.clone(),
			cache_duration: self.cache_duration,
			tasks: self.tasks.clone(),
			timers: self.timers.clone(),
		};
		// Built before taking the lock, since opening a cursor takes it.
		// Whether the origin forwards is fixed in its config, so every handle agrees here.
		let node = crate::route::Node::origin(self.node.into(), self.proxy, self.timers.clone());
		let claims = OwnClaims {
			routes: own(false, false).routes(),
			downstream: own(true, false).routes(),
			here: own(false, true).routes(),
			best: HashMap::new(),
			unmarked: HashMap::new(),
			entered: HashMap::new(),
			gone: BTreeMap::new(),
			proxy: self.proxy,
			node: node.clone(),
		};
		let mut shared = self.shared.lock();
		// A concurrent first call won the race: use its node, and close these cursors
		// only once the lock is released, since closing one takes it.
		if let Some(existing) = shared.route_node.clone() {
			drop(shared);
			return existing;
		}
		let claims = Arc::new(std::sync::Mutex::new(claims));
		let created = (node, Arc::downgrade(&claims));
		// A torn-down origin keeps no node: nothing would let go of it again.
		if !shared.closed {
			shared.route_node = Some(created.clone());
		}
		drop(shared);
		self.tasks.push(FeedOwnClaims {
			claims,
			origin: self.tasks.clone(),
		});
		self.tasks.push(RouteTimer {
			node: created.0.clone(),
			deadline: crate::clock::Deadline::new(&self.timers),
			origin: self.tasks.clone(),
		});
		created
	}

	/// Whether this origin carries its peer's traffic to other origins; see
	/// [`Config::proxy`].
	#[cfg_attr(not(feature = "async"), expect(dead_code, reason = "async-only"))]
	pub(crate) fn proxy(&self) -> bool {
		self.proxy
	}

	/// Whether this handle sees only the local view; see [`Self::local`].
	#[cfg_attr(not(feature = "async"), expect(dead_code, reason = "async-only"))]
	pub(crate) fn local_view(&self) -> bool {
		self.horizon.local
	}

	/// The link the producer this handle was taken from is given to; see
	/// [`Producer::with_link`].
	#[cfg_attr(not(feature = "async"), expect(dead_code, reason = "async-only"))]
	pub(crate) fn link(&self) -> Link {
		self.link
	}

	/// Whether the reader of this handle is an upstream peer, which is never sent a
	/// route learned from another upstream.
	#[cfg_attr(not(feature = "async"), expect(dead_code, reason = "async-only"))]
	pub(crate) fn upstream(&self) -> bool {
		self.horizon.upstream
	}

	/// Whether this handle reaches a claim at the absolute `path` as it names it: a
	/// path at or beneath it may be in its scope, as a covering reader sees, it is
	/// not in an excluded subtree, and it covers an exact path the handle is limited to.
	/// Beneath a mount, `path` names the target's claim there, never one the origin holds
	/// at `path` itself (see [`Self::mounted`]).
	#[cfg_attr(not(any(feature = "async", test)), expect(dead_code, reason = "async-only"))]
	pub(crate) fn reaches(&self, path: &Path) -> bool {
		self.scope.allowed.overlaps(path.as_str())
			&& !self.scope.excluded.iter().any(|excluded| path.has_prefix(excluded))
			&& self.scope.exact.reaches(path)
			&& self.scope.mount(path).is_none_or(|mount| mount.resolve(path).is_some())
	}

	/// Whether the absolute `path` lies beneath one of this handle's mounts, where the
	/// origin's own claims at that path are hidden from it.
	#[cfg_attr(not(feature = "async"), expect(dead_code, reason = "async-only"))]
	pub(crate) fn shadows(&self, path: &Path) -> bool {
		self.scope.mount(path).is_some()
	}

	/// The mounts a reader of the absolute `prefix` sees through this handle: each one
	/// at or beneath it, or the one it lies beneath, unless excluded.
	#[cfg_attr(not(any(feature = "async", test)), expect(dead_code, reason = "async-only"))]
	pub(crate) fn mounted(&self, prefix: &Path) -> Vec<Mounted> {
		(self.scope.mounts.iter())
			.filter(|mount| self.scope.through(mount).is_some())
			.filter_map(|mount| {
				Some(Mounted {
					interest: mount.translate_head(prefix)?,
					mount: mount.clone(),
				})
			})
			.collect()
	}

	/// Whether this handle reaches every path at or beneath the absolute `prefix`.
	#[cfg_attr(not(any(feature = "async", test)), expect(dead_code, reason = "async-only"))]
	pub(crate) fn covers(&self, prefix: &Path) -> bool {
		let overlaps = |other: &Path| other.has_prefix(prefix) || prefix.has_prefix(other);
		self.scope.allowed.matches(prefix.as_str())
			&& !self.scope.excluded.iter().any(overlaps)
			&& self.scope.exact.is_whole()
			&& !self.scope.mounts.iter().any(|mount| overlaps(&mount.at))
	}

	/// Whether a claim of `identity` the route node shows at the absolute `path` serves a path at
	/// or beneath it that this handle may ask for, as a covering listing judges each route it
	/// shows: only one through a handle limited to exact paths
	/// ([`Producer::scope_exact`]) may serve none, such as a filing that serves only its own path,
	/// shown beneath it. Read `through` a mount, `path` is where the origin holds it, judged as the
	/// listing through that mount judges it. `None` when the origin holds no route of it there, as
	/// before a claim told reaches the origin or once it left. [`Self::limited`] tells when the
	/// answer may change.
	///
	/// Reads only that identity's routes at each node covering `path`, however many others share
	/// them.
	#[cfg_attr(not(feature = "async"), expect(dead_code, reason = "async-only"))]
	pub(crate) fn serves(&self, path: &Path, identity: &Identity, through: Option<&Mounted>) -> Option<bool> {
		let mounted;
		let (allowed, exact, holes) = match through {
			Some(mount) => {
				let Some(Through { allowed, holes, exact }) = self.scope.through(&mount.mount) else {
					return Some(false);
				};
				mounted = (allowed, exact);
				(&mounted.0, &mounted.1, holes)
			}
			None => {
				let holes = (self.scope.excluded.iter().cloned())
					.chain(self.scope.mounts.iter().map(|mount| mount.at.clone()))
					.collect();
				(&self.scope.allowed, &self.scope.exact, holes)
			}
		};
		let state = self.shared.lock();
		let mut held = false;
		for entry in state.routes.nodes(path).flat_map(|entries| entries.of(identity)) {
			if !entry.live() {
				continue;
			}
			if serves_from(entry, path, allowed, exact, &holes) {
				return Some(true);
			}
			held = true;
		}
		held.then_some(false)
	}

	/// Whether the origin still holds the claim of `identity` made `above` segments above `path`,
	/// where the origin holds it, wherever it is filed: not once its publisher ended it, which the
	/// route node tells only later.
	#[cfg(feature = "async")]
	pub(crate) fn holds(&self, path: &Path, identity: &Identity, above: u64) -> bool {
		let depth = path.parts().count() as u64;
		let state = self.shared.lock();
		(state.routes.nodes(path).flat_map(|entries| entries.of(identity)))
			.any(|entry| entry.live() && entry.specificity() as u64 + above == depth)
	}

	/// The changes from here on to what [`Self::serves`] answers: each moves only claims of its
	/// identity at or beneath its prefix.
	#[cfg(feature = "async")]
	pub(crate) fn limited(&self) -> Limited {
		self.shared.lock().routes.limited.subscribe()
	}

	/// Where `path`, relative to this handle's root, lies on the origin: past its mount,
	/// if any. `None` when it does not fit the wire limits there.
	pub(crate) fn resolve(&self, path: &Path) -> Option<Path> {
		self.scope.resolve(&self.root.join(path).ok()?)
	}

	/// A clone that sees only the routes `node` admits: a request naming an origin
	/// node resolves only through that node's routes, and the route layer's own
	/// claims are the routes this node serves itself.
	#[cfg_attr(not(any(feature = "async", test)), expect(dead_code, reason = "async-only"))]
	pub(crate) fn with_node(mut self, node: NodeFilter) -> Self {
		self.horizon.node = node;
		self
	}

	/// A clone whose announcements skip the routes this origin cannot forward: a
	/// chain already at [`Config::max_hops`] has no room for our hop. Sessions whose
	/// wire carries the hop path apply this to the routes they advertise.
	#[cfg_attr(not(any(feature = "async", test)), expect(dead_code, reason = "async-only"))]
	pub(crate) fn forwardable(mut self) -> Self {
		self.horizon.max_hops = Some(self.max_hops);
		self
	}

	/// A view of the routes that entered here: every route a handle marked
	/// [`Link::Peer`] or [`Link::Upstream`] announced is hidden from [`Self::announced`]
	/// and never resolved by [`Self::request`].
	///
	/// On a relay, this is what the relay ingests itself, from clients and
	/// in-process producers, as opposed to what its cluster peers forward. An embedder
	/// that records, republishes, or meters each broadcast once, on the node that
	/// ingests it, reads this view.
	///
	/// A session answering its peer from this view shows it only part of the tree, so it
	/// exchanges claims with the peer and never routes, even between cluster peers.
	pub fn local(mut self) -> Self {
		self.horizon.local = true;
		self
	}

	/// A clone for a session serving its peer: its reads are the peer's, not a
	/// local reader's, so they never make a session ask its own peer about them.
	/// It is [`covering`](Self::covering), since the peer routes requests through
	/// what we announce.
	#[cfg_attr(not(feature = "async"), expect(dead_code, reason = "async-only"))]
	pub(crate) fn serving(mut self) -> Self {
		self.interested = false;
		self.covering = true;
		self
	}

	/// A clone whose [`announced`](Self::announced) also reports hidden routes:
	/// those with a segment starting with `.` below the requested prefix.
	/// Hidden routes are left out by default, so a platform can add `.`-named
	/// broadcasts without them turning up in apps that list everything.
	pub fn with_hidden(mut self, hidden: bool) -> Self {
		self.hidden.include = hidden;
		self
	}

	/// A clone whose [`announced`](Self::announced) also reports every route that could
	/// serve a path in scope, not just those whose literal name matches it.
	///
	/// A route is a prefix that serves every path beneath it, so a route at `room` can
	/// serve `room/lobby/chat` under a `room/lobby` scope, and one above the root covers
	/// all of it. Code that routes requests or forwards announcements needs those
	/// routes; a session serving its peer always uses this view. Listing broadcasts does
	/// not. Requests resolve through covering routes either way.
	pub fn covering(mut self) -> Self {
		self.covering = true;
		self
	}

	/// A clone that never reaches the subtree at `prefix`, relative to this root:
	/// [`announced`](Self::announced) leaves out the routes at or beneath it and a
	/// request for a path there fails with `Error::Stream(StreamError::Unauthorized)`. A route
	/// announced above `prefix` is still reported. [`allowed`](Self::allowed) is unchanged.
	pub fn exclude(&self, prefix: impl TryInto<Path, Error: Into<Error>>) -> Result<Self, Error> {
		let prefix = self.root.join(&path::convert(prefix)?)?;
		let mut consumer = self.clone();
		consumer.scope.excluded = self.scope.excluded.iter().cloned().chain([prefix]).collect();
		Ok(consumer)
	}

	/// Set wire discovery visibility relative to this consumer's requested root.
	#[cfg_attr(not(feature = "async"), expect(dead_code, reason = "async-only"))]
	pub(crate) fn discovery(mut self, hidden: bool) -> Self {
		self.hidden.include = hidden;
		self.hidden.from = Some(self.root.clone());
		self
	}

	/// Whether [`announced`](Self::announced) reports hidden routes too.
	#[cfg_attr(not(feature = "async"), expect(dead_code, reason = "async-only"))]
	pub(crate) fn includes_hidden(&self) -> bool {
		self.hidden.include
	}

	/// The egress context set by [`Self::with_stats`], for registering a gateway's wire counters.
	pub fn stats(&self) -> &stats::Session {
		&self.stats
	}

	/// Attach an egress stats context: broadcasts handed out through this handle (and
	/// any handle derived from it) are attributed to `session` on the publisher
	/// (egress) side. Pass [`stats::Session::default`] to opt out.
	pub fn with_stats(mut self, session: stats::Session) -> Self {
		self.stats = session;
		self
	}

	/// A clone of this consumer with its stats context cleared, so an internal
	/// lookup stream (e.g. [`Self::routes`]) doesn't drive the egress
	/// announce guards; the caller re-attributes the result itself.
	pub(crate) fn untagged(&self) -> Self {
		Self {
			stats: stats::Session::default(),
			..self.clone()
		}
	}

	/// A view with this consumer's identity and root but no scope:
	/// [`announced`](Self::announced) yields nothing. Used to answer a peer's
	/// announce-interest for a prefix outside our scope by announcing nothing,
	/// rather than tearing the stream down.
	#[cfg_attr(not(feature = "async"), expect(dead_code, reason = "async-only"))]
	pub(crate) fn empty(&self) -> Self {
		Self {
			scope: OriginScope::empty(),
			..self.clone()
		}
	}

	/// List the paths announced in this consumer's scope, each present or absent.
	///
	/// A path stays present while any route covers it, whichever identity serves it:
	/// hold a [`follow`](Self::follow) to see the broadcast change. Scope, hiding and
	/// sync behave as for [`routes`](Self::routes). Drop the returned
	/// [`announce::Consumer`](crate::announce::Consumer) to unregister.
	pub fn announced(&self) -> AnnounceConsumer {
		AnnounceConsumer::new(self.routes())
	}

	/// Every change to the routes announced in this consumer's scope, for relays and
	/// stats: route metadata and identity replacements included.
	///
	/// Allocates a per-cursor coalescing buffer and replays the currently
	/// announced routes as initial updates. Routes stay prefixes and are named
	/// relative to this consumer's root; its scope only decides visibility. Only routes
	/// the scope covers are reported, unless [`covering`](Self::covering) asks for every
	/// route that could serve them. Routes with a segment starting with `.` below a
	/// prefix of the scope are hidden unless [`with_hidden`](Self::with_hidden) opted in.
	/// The stream also watches its scope: a client session fed by this origin asks
	/// its peer about the scope while any stream watches it.
	/// Drop the returned [`Routes`] to unregister.
	pub fn routes(&self) -> Routes {
		self.listing(false)
	}

	/// [`Self::routes`], for a path lookup when `lookup`; see [`TableCursor::lookup`].
	fn listing(&self, lookup: bool) -> Routes {
		let state = kio::Producer::<OriginConsumerState>::default();
		let cursor = |root: Path,
		              allowed: Prefixes,
		              hidden: Hidden,
		              mount: Option<&Mount>,
		              under: Path,
		              holes: Vec<Path>,
		              exact: Exact| {
			TableCursor {
				heads: match lookup {
					true => vec![root.clone()],
					false => heads(&allowed),
				},
				root,
				allowed,
				horizon: self.horizon,
				hidden,
				covering: self.covering,
				state: state.clone(),
				under,
				holes,
				exact,
				shared: Default::default(),
				mount: mount.cloned(),
				interested: self.interested,
				current: HashMap::new(),
				ranked: self.horizon.node == NodeFilter::Own,
				lookup,
			}
		};

		// A root at or beneath a mount reads only the mount: one cursor, re-rooted
		// onto the target.
		if let Some(mount) = self.scope.mount(&self.root) {
			// A root the mount resolves past the depth limit, or an excluded one, has
			// nothing to announce.
			let (Some(root), Some(through)) = (mount.resolve(&self.root), self.scope.through(mount)) else {
				return Routes::new(
					self.root.clone(),
					Vec::new(),
					state,
					self.stats.clone(),
					&self.shared,
					self.timers.clone(),
				);
			};
			let cursors = vec![cursor(
				root,
				through.allowed,
				self.hidden.translate(mount),
				Some(mount),
				Path::default(),
				through.holes,
				through.exact,
			)];
			return Routes::new(
				self.root.clone(),
				cursors,
				state,
				self.stats.clone(),
				&self.shared,
				self.timers.clone(),
			);
		}

		// Otherwise the consumer's own cursor, minus the mounted and excluded subtrees,
		// plus one cursor per mount beneath the root it may discover, presenting under it.
		// A lookup reads only what covers its root, which no mount beneath it does.
		let heads = heads(&self.scope.allowed);
		let mut holes = self.scope.holes(None).unwrap_or_default();
		let mut cursors = Vec::new();
		for mount in self.scope.mounts.iter().filter(|_| !lookup) {
			let Some(under) = mount.at.strip_prefix(&self.root) else {
				continue;
			};
			holes.push(mount.at.clone());
			let Some(through) = self.scope.through(mount) else {
				continue;
			};
			let allowed = through.allowed;
			// Hidden at the mount point means hidden throughout: the dot segment is above
			// everything the mount holds. A top-up feed's rule moves onto the target.
			if allowed.is_empty()
				|| !(self.hidden.include
					|| !hides(
						self.hidden.from.as_ref().map(std::slice::from_ref).unwrap_or(&heads),
						&mount.at,
					)) {
				continue;
			}
			cursors.push(cursor(
				mount.target.clone(),
				allowed,
				self.hidden.translate(mount),
				Some(mount),
				under.clone(),
				through.holes,
				through.exact,
			));
		}
		cursors.insert(
			0,
			cursor(
				self.root.clone(),
				self.scope.allowed.clone(),
				self.hidden.clone(),
				None,
				Path::default(),
				holes,
				self.scope.exact.clone(),
			),
		);
		Routes::new(
			self.root.clone(),
			cursors,
			state,
			self.stats.clone(),
			&self.shared,
			self.timers.clone(),
		)
	}

	/// Returns a cheap duplicate of this read handle.
	pub fn consume(&self) -> Self {
		self.clone()
	}

	/// The newest broadcast published on this origin at exactly `path`, if any.
	/// Test-only: a request goes through the table like any other.
	#[cfg(test)]
	pub(crate) fn get_broadcast(&self, path: impl TryInto<Path, Error: Into<Error>>) -> Option<broadcast::Consumer> {
		let full = self.root.join(&path::convert::<Error>(path).ok()?).ok()?;
		if !self.scope.permits(&full) {
			return None;
		}
		let full = self.scope.resolve(&full)?;
		let table = self.shared.lock();
		(table.routes.node(&full).into_iter())
			.flat_map(|entries| entries.iter())
			.filter(|entry| entry.local)
			.min_by_key(|entry| (entry.lane.above, route_order(&entry.prefix, entry)))
			.and_then(|entry| entry.source.clone())
	}

	/// Follow the announcements of the routes covering `path`, reduced to the one serving it.
	///
	/// [`Self::follow`] resolves each identity this reports, and [`Self::request`] concludes
	/// absence from its sync. Fails with `Error::Stream(StreamError::Unauthorized)` when this consumer's scope can
	/// never cover the path.
	pub(crate) fn path_routes(&self, path: impl TryInto<Path, Error: Into<Error>>) -> Result<Follow, Error> {
		let path = path::convert(path)?;

		// On a consumer limited to `foo/specific`, no route can ever cover `foo`.
		let root = self.root.join(&path)?;
		nameable(&root)?;
		// The join is bounded in bytes only, and the interest it registers must encode.
		if crate::path::wire_depth(&root) > Path::MAX_PARTS {
			return Err(BoundsExceeded.into());
		}
		if !self.scope.permits(&root) {
			return Err(Error::Stream(crate::StreamError::Unauthorized));
		}

		// Rooted at the path, so every claim covering it presents at the root, ranked as one
		// answer the way a request ranks them, wherever each claim is filed. The lookup sees
		// only those claims (see `TableCursor::lookup`): the rest of the origin never wakes
		// it, and a route claiming only paths beneath it (a scoped dynamic at the same
		// prefix) never masks the one that serves it, just as a request skips it.
		let consumer = Consumer { root, ..self.clone() };

		// Untagged: this is a lookup, not egress announce forwarding, so it must not drive
		// the announce guards. Hiding narrows discovery, not lookup, so a hidden path
		// follows like any other.
		let announced = consumer.untagged().with_hidden(true).covering().listing(true);
		Ok(Follow::new(announced))
	}

	/// A resolution that already failed with `err`.
	fn failed(&self, err: Error) -> Requesting {
		let mut request = self.routing(Path::empty(), None);
		request.request = Some(Lookup::failed(err));
		request
	}

	/// Wait for `identity` to stop serving `path`, as a request `pinned` to it or not would
	/// resolve it; see [`Moved`].
	pub(super) fn moved(&self, path: Path, identity: Identity, pinned: bool) -> Moved {
		Moved {
			consumer: self.clone(),
			path,
			identity,
			pinned,
			watch: None,
		}
	}

	/// Resolve a routed identity, returning a selected handler's refusal directly.
	pub(super) fn routing(&self, path: Path, identity: Option<Identity>) -> Requesting {
		// The scope keeps narrower permissions intact: if the whole path is not
		// reachable, no route can ever cover it, so bail rather than loop forever.
		let request = match self.root.join(&path) {
			Ok(named) if self.scope.permits(&named) => None,
			Ok(_) => Some(Lookup::failed(Error::Stream(crate::StreamError::Unauthorized))),
			Err(err) => Some(Lookup::failed(err.into())),
		};
		Requesting {
			consumer: self.clone(),
			path,
			interest: None,
			watch: None,
			request,
			identity,
			discovery: None,
			routed: false,
		}
	}

	/// Follow the broadcast at `path` across the identities that serve it.
	///
	/// The first [`poll_available`](Following::poll_available) resolves the identity serving the path
	/// once one is announced and, unless pinned, covering sessions have delivered their initial
	/// announcements. It retries route churn but returns a selected handler's refusal;
	/// the call after a refusal waits for the serving route to change. Each later call returns
	/// another identity taking over, or `None` once the path goes offline, then whatever serves
	/// it next, even the same identity. Drop what was read from the previous broadcast then:
	/// its tracks end with an error once its routes go. Another route of the same identity,
	/// or another epoch of it, is not a change.
	///
	/// With a [Resolver], an unpinned follower looks up a replacement after an
	/// end even without an announcement. A resolver refusal reaches the next call
	/// as an error, then the follower waits for a route change or [Producer::reroute].
	///
	/// Pass an owned [`Identity`] to follow only that stream: another one taking over ends
	/// it, and the identity is handed out again when it serves the path again. Fails with
	/// `Error::Stream(StreamError::Unauthorized)` when this consumer's scope can never cover the path, and with
	/// [`path::Error::Wildcard`] when it holds a `*`.
	pub fn follow(
		&self,
		path: impl TryInto<Path, Error: Into<Error>>,
		identity: impl Into<Option<Identity>>,
	) -> Result<Following, Error> {
		let path = path::convert(path)?;
		let routes = self.path_routes(&path)?;
		Ok(Following::new(self.clone(), path, identity.into(), routes))
	}

	/// Returns a consumer rooted at `root` and restricted to `prefixes`, each covering
	/// its whole subtree.
	///
	/// `root` is relative to this consumer's root, and `prefixes` are relative to
	/// the new root. Returns `Error::Stream(StreamError::Unauthorized)` when the requested scope has
	/// no overlap with this consumer's scope, or [`Error::BoundsExceeded`] when
	/// rooting the prefixes would exceed the path limit or the root holds a `*`.
	pub fn scope(&self, root: impl TryInto<Path, Error: Into<Error>>, prefixes: &Prefixes) -> Result<Consumer, Error> {
		let root = self.root.join(&path::convert(root)?)?;
		let rooted = prefixes.rooted(root.as_str()).map_err(|_| BoundsExceeded)?;
		let scope = self
			.scope
			.narrow(&rooted)
			.ok_or(Error::Stream(crate::StreamError::Unauthorized))?;
		Ok(Consumer {
			scope,
			root,
			..self.clone()
		})
	}

	/// Returns a consumer rooted at `root` and restricted to exactly `paths`: each one
	/// itself, but nothing beneath it unless that is in `paths` too.
	///
	/// As [`scope`](Self::scope), but a broadcast at `paths[i]/rest` is neither listed by
	/// [`announced`](Self::announced) nor resolved by [`request`](Self::request) or
	/// [`follow`](Self::follow), which fail with `Error::Stream(StreamError::Unauthorized)`.
	/// A route covering a path, such as a claim above it, still serves it. Only local
	/// filtering: [`allowed`](Self::allowed) reports each path as a prefix, and so does what a
	/// session asks its peer about. Returns `Error::Stream(StreamError::Unauthorized)` when this
	/// consumer reaches none of `paths`, [`Error::BoundsExceeded`] when a rooted path exceeds the
	/// path limit, and [`path::Error::Wildcard`] when `root` or a path holds a `*`.
	pub fn scope_exact(&self, root: impl TryInto<Path, Error: Into<Error>>, paths: &[Path]) -> Result<Consumer, Error> {
		let (root, scope) = scope_exact(&self.root, &self.scope, root, paths)?;
		Ok(Consumer {
			scope,
			root,
			..self.clone()
		})
	}

	/// Resolve a broadcast by exact path, optionally pinning its [`Identity`].
	///
	/// Returns a [`kio::Pending`] future, mirroring
	/// [`track::Consumer::fetch_group`](track::Consumer::fetch_group). Every
	/// path resolves through a front the origin's [`Driver`] runs: the request
	/// mints one or joins the one already serving the path, and the front picks
	/// one identity's route covering it and materializes it, from the broadcast itself
	/// or from the peer that announced the route. The order is the most specific prefix,
	/// then, within one identity, only its highest epoch is eligible, cheaper or not.
	/// Among identities it is the preferred link ([`Producer::with_priority`]), then
	/// the cheapest, then a broadcast published on this origin, then the shortest hop
	/// chain, then a hash of the identity and the path, which every relay agrees on and
	/// which spreads a pool's paths over its hosts. An origin with [`Config::standby`] on
	/// passes over an identity it found silent at the path for the one it found live there:
	/// an unpinned request resolves the live one, while the claims this origin forwards keep
	/// the order above.
	///
	/// When its serving source dies or a better route of the same identity appears,
	/// including a higher epoch, the front switches to it, invisibly to subscribers: the
	/// identity promises one continuous key space. Its routes retracting with no
	/// replacement ends the broadcast, and the next request re-serves the path;
	/// tracks already in flight carry on to their own end. The broadcast also ends
	/// once no handle holds it and none of its tracks has been read for a linger,
	/// and the next request re-serves the path then too.
	///
	/// Another identity winning the path leaves the broadcast to its readers until its
	/// routes go, while the next request resolves the winner on a fresh broadcast.
	/// [`Consumer::routes`] reports that as [`RouteKind::Restart`], and
	/// [`Self::follow`] yields the next broadcast.
	///
	/// A job's exact route ([`Request::route`]) carries its own identity. On this origin, a
	/// request waiting on the job's claim resolves onto the job once its route announces.
	/// Through a peer's claim, the request resolves the claim's broadcast instead, which is
	/// reset once the job's route announces: read an on-demand job across a session with
	/// [`Self::follow`].
	///
	/// Pass an owned [`Identity`] to refuse a different stream, both when requesting
	/// and when an asynchronous answer resolves. `None` leaves lookup unpinned.
	///
	/// The request owns discovery for its path and retries when its covering routes change.
	/// Before each lookup, an unpinned request waits for every session covering the path
	/// to deliver its initial announcements (see [`Routes::poll_synced`]). This lets cheaper
	/// peer routes compete before a local claim can accept or refuse. On a cold path this
	/// can cost a round trip even for a local broadcast. A pinned request or one with no
	/// pending announcements asks at once. Sessions answering a peer report what they hold.
	///
	/// It reports [`StreamError::Unroutable`](crate::StreamError::Unroutable) once discovery has synced without a covering route
	/// for the requested identity. A selected handler's explicit refusal is returned as-is.
	/// A broadcast resolved through a discovered route keeps
	/// its path watched until dropped; no separate announcement watcher is needed.
	/// A route claims capability, not inventory: resolving a covered path
	/// succeeds optimistically, and a path that names nothing surfaces as
	/// `Error::Stream(StreamError::NotFound)` on its tracks instead.
	pub fn request(
		&self,
		path: impl TryInto<Path, Error: Into<Error>>,
		identity: impl Into<Option<Identity>>,
	) -> kio::Pending<Requesting> {
		let path = match path::convert(path) {
			Ok(path) => path,
			Err(err) => return kio::Pending::new(self.failed(err)),
		};
		let mut routing = self.routing(path.clone(), identity.into());
		match self.path_routes(&path) {
			// Ask at creation unless an unpinned request still needs the initial routes.
			Ok(discovery) if routing.identity.is_some() || discovery.sources_synced() => {
				routing.discovery = Some(discovery);
				if let Some(resolved) = self.root.join(&path).ok().and_then(|named| self.scope.resolve(&named)) {
					let mut table = self.shared.lock();
					let watch = table.watch(&self.shared, &resolved);
					let seen = watch.seen();
					drop(table);
					routing.watch = Some((watch, seen));
				}
				routing.request = Some(self.lookup_inner(path, routing.identity.as_ref(), false).into_inner());
			}
			Ok(discovery) => routing.discovery = Some(discovery),
			Err(err) => routing.request = Some(Lookup::failed(err)),
		}
		kio::Pending::new(routing)
	}

	/// The routes as they stand now, without discovery or retry: what a session answers a
	/// peer's request with. Even on a wire without identities, the peer associates
	/// the answer with the claim. A job's bytes must never race its announcement
	/// onto that subscription.
	#[cfg(any(test, feature = "async"))]
	pub(crate) fn lookup(&self, path: Path, identity: Option<&Identity>) -> kio::Pending<Lookup> {
		self.lookup_inner(path, identity, true)
	}

	#[expect(deprecated, reason = "Preserve the legacy cache duration ceiling until removal")]
	fn lookup_inner(&self, path: Path, identity: Option<&Identity>, pin_selected: bool) -> kio::Pending<Lookup> {
		// The path as this handle names it, absolute: what its scope authorizes and
		// what its egress is counted under, so a read through a mount bills where
		// the reader asked.
		let named = match self.root.join(&path) {
			Ok(named) => named,
			Err(err) => return kio::Pending::new(Lookup::failed(err.into())),
		};
		// Nothing can be published under such a name, so a request for one never reaches a claim,
		// whose handler could only fail to answer it.
		if publish_path(&named).is_err() {
			return kio::Pending::new(Lookup::failed(Error::Stream(crate::StreamError::Unroutable)));
		}
		let scope = self.stats.egress(&named);
		// The resolved handle is named by what *this* cursor asked for, not by the absolute
		// path: a rooted cursor cannot name anything above its own root, so that is what a
		// catalog it reads may reference.
		let requested = path;

		// Routes only cover paths within this consumer's scope.
		if !self.scope.permits(&named) {
			return kio::Pending::new(Lookup::failed(Error::Stream(crate::StreamError::Unauthorized)));
		}

		// Key requests by the absolute path on the origin, past any mount, so scoped,
		// rooted, and mounted consumers and handlers agree on the same entry and front.
		let Some(absolute) = self.scope.resolve(&named) else {
			return kio::Pending::new(Lookup::failed(BoundsExceeded.into()));
		};

		let mut state = self.shared.lock();

		// The origin's driver dropped: nothing will ever serve this.
		if state.closed {
			return kio::Pending::new(Lookup::failed(Error::Closed));
		}

		let fallback = state.resolver.is_some() && (self.horizon.node == NodeFilter::Any || self.horizon.pin.is_some());
		// A relay's front outlives the routes it was minted under, and may later switch to one
		// through that relay or to a resolver target, so it keeps the exclusion from the start.
		// Ordinary viewers still share a front.
		let horizon = match self.link {
			Link::Local => Horizon {
				ingress: None,
				..self.horizon.effective(&state.routes, &absolute)
			},
			Link::Peer | Link::Upstream => Horizon {
				max_hops: None,
				ingress: self.horizon.ingress.filter(|_| fallback),
				exclude: self.horizon.exclude.filter(|peer| *peer != Hop::UNKNOWN),
				..self.horizon
			},
		};

		// Nothing serves the path: no announced broadcast and no served route.
		// Checked before joining a front, so a front still draining after its
		// route retracted takes no newcomers.
		let winner = state
			.best_route(&absolute, horizon, &HashSet::new(), |_| true)
			.map(|best| (best.identity.clone(), best.epoch));
		let (pin, selection) = if let Some((winner, winning)) = winner {
			// A request naming another identity than the winner follows that identity's own
			// routes: every hop resolves the identity the first one chose.
			let pin = identity.filter(|identity| **identity != winner).cloned();
			let (best, epoch) = match &pin {
				None => (winner, winning),
				Some(pin) => match state.routes.best_of(&absolute, horizon, &HashSet::new(), pin) {
					// An application claim refuses a pin to it while a broadcast this origin publishes
					// wins the path origin-wide, whatever this consumer's horizon shows (see
					// [`Claim::poll_requested`]), so the request joins no front still holding an answer
					// the claim gave before. That refusal is the claim's verdict, not a route miss.
					Some(entry)
						if entry.server.as_ref().is_some_and(|server| server.lock().publishing)
							&& publishes(&state, &absolute, pin) =>
					{
						return kio::Pending::new(Lookup::refused());
					}
					Some(entry) => (pin.clone(), entry.epoch),
					None => return kio::Pending::new(Lookup::failed(Error::Stream(crate::StreamError::Unroutable))),
				},
			};

			(pin, Some(Incarnation(best, epoch)))
		} else if fallback {
			(identity.cloned(), None)
		} else {
			return kio::Pending::new(Lookup::failed(Error::Stream(crate::StreamError::Unroutable)));
		};

		// Pin the answer, not the shared front: a local requester on the same
		// front can still follow a claim onto its job.
		let answer = if pin_selected || identity.is_some() {
			selection
				.as_ref()
				.map(|selected| selected.0.clone())
				.or_else(|| identity.cloned())
		} else {
			None
		};

		// Join the live front for this path and horizon, if any: its watcher
		// resolves (or already resolved) the request channel with its verdict, so
		// repeat requests share one upstream subscription. A front resolved on
		// another identity stays only for the subscriptions already on it, so a new
		// request mints a fresh front for the winner rather than join the old one. So
		// does a front still resolving one the table has since beaten: it may already
		// hold that identity's source, and hand this request an identity it saw lose. So
		// does a front serving an older epoch of the winner: it moves its readers onto the
		// newer one, but an older epoch never stands in for a newer one that has yet to
		// answer. Nor does a front still resolving an older epoch: that epoch's answer may
		// already have passed its check and be on its way to resolving it.
		let key = (absolute.clone(), horizon, pin.clone());
		if let Some(front) = state.fronts.get(&key) {
			let current = match &*front.request.read() {
				PendingFront::Resolving | PendingFront::Fallback(_) => selection.is_none(),
				PendingFront::Selected(token) | PendingFront::Serving(token) => selection.as_ref() == Some(token),
				PendingFront::Detached(_) | PendingFront::Failed { .. } => false,
			};
			// Held from here on, so the front cannot retire under this requester. A
			// retiring front closes atomically with this mint: found closed, it is
			// ending, and the request mints a fresh one instead.
			let held = current
				.then(|| front.broadcast.consume())
				.filter(|held| !held.is_closed());
			if let Some(held) = held {
				let pending = Lookup::queued(front.request.consume(), held)
					.with_path(requested)
					.with_stats(scope)
					.with_identity(answer);
				return kio::Pending::new(pending);
			}
			state.fronts.remove(&key);
		}

		// A route covers the path: mint the front and hand its watcher the
		// request. The watcher materializes the path from the best covering
		// route, resolves the channel, and switches the front between routes for
		// as long as one serves.
		let broadcast = broadcast::Producer::front(broadcast::Info {
			pool: self.pool.clone(),
			cache_duration: self.cache_duration,
			path: absolute.clone(),
			identity: None,
			// A front reads its routes' copies, so it writes no frames of its own.
			frames: Default::default(),
			edges: Default::default(),
		});
		let request = kio::Producer::new(selection.map_or(PendingFront::Resolving, PendingFront::Selected));
		let consumer = request.consume();
		// The front starts held by this request; see [`Front::new`].
		let held = broadcast.consume();
		let watch = state.watch(&self.shared, &absolute);
		state.fronts.insert(
			key,
			RemoteFront {
				request: request.clone(),
				broadcast: held.weak(),
			},
		);
		// Released before the push: a set whose handles are gone drops the task,
		// and the `Watch` it carries unregisters under this same lock.
		drop(state);
		self.tasks.push(FrontServeRun::new(
			FrontTask {
				fallback,
				shared: self.shared.clone(),
				broadcast,
				path: absolute,
				horizon,
				pin,
				watch,
				request,
				timers: self.timers.clone(),
			},
			self.tasks.clone(),
		));
		kio::Pending::new(
			Lookup::queued(consumer, held)
				.with_path(requested)
				.with_stats(scope)
				.with_identity(answer),
		)
	}

	/// Returns the prefix that is automatically stripped from all paths.
	pub fn root(&self) -> &Path {
		&self.root
	}

	/// The prefixes this consumer may reach, relative to its root. With exact paths (see
	/// [`scope_exact`](Self::scope_exact)), these are the prefixes naming them, and only the paths
	/// themselves are reachable.
	pub fn allowed(&self) -> Prefixes {
		self.scope.relative(&self.root)
	}

	/// Converts a relative path to an absolute path.
	pub fn absolute(&self, path: impl TryInto<Path, Error: Into<Error>>) -> Result<Path, Error> {
		Ok(self.root.join(&path::convert(path)?)?)
	}
}

/// Receives every route change for a scope, for relays and stats.
///
/// Created by [`Consumer::routes`].
/// Drop to unregister.
pub struct Routes {
	// One registration per table cursor feeding `state`: more than one when the
	// consumer reads through a mount.
	ids: Vec<ConsumerId>,
	shared: kio::Shared<SendCell<OriginState>>,
	root: Path,

	// Pending updates queued for this cursor. Coalesced so a slow consumer
	// can't accumulate redundant announce/retract pairs.
	state: kio::Producer<OriginConsumerState>,

	// Egress stats context (empty for an untagged stream). Announce events drive the
	// per-prefix announce guards below.
	stats: stats::Session,

	// Live egress announce guards, keyed by absolute prefix. An announce
	// opens one (bumping `announces_started` + `announced_bytes`); the matching retraction
	// drops it (bumping `announces_ended` + `announced_bytes`).
	guards: HashMap<Path, stats::Announce>,

	// Holds the waiter a `Stream` poll registered; disjoint from `state` so the
	// borrow never collides with the body's.
	#[cfg(feature = "async")]
	park: kio::Park,

	// Held updates (see [`Config::update_hold`]): the hold, the clock it counts
	// on, and the timer that wakes the next.
	update_hold: Duration,
	// Quarantines by prefix, and their retractions in clock order: first waiting
	// for a fresh reading (by the stale one), then quarantined (by when each ends).
	retracted: HashMap<Path, Quarantine>,
	anchoring: VecDeque<(Instant, Path)>,
	expiring: VecDeque<(Instant, Path)>,
	timers: Deadlines,
	hold: crate::clock::Deadline,
}

impl Routes {
	#[cfg(test)]
	async fn expect_next(&mut self) -> RouteEvent {
		#[cfg(feature = "async")]
		{
			return kio::wait(|waiter| self.poll_next(waiter)).await.expect("no next");
		}
		#[cfg(not(feature = "async"))]
		{
			kio::wait(|waiter| self.poll_next(waiter))
				.now_or_never()
				.expect("next should not block")
				.expect("no next")
		}
	}

	#[cfg(test)]
	pub(crate) async fn expect_next_active(
		&mut self,
		expected: impl TryInto<Path, Error: std::fmt::Debug>,
	) -> RouteInfo {
		let event = self.expect_next().await;
		Self::active(event, &expected.try_into().expect("expected path"))
	}

	#[cfg(test)]
	pub(crate) async fn expect_next_restarted(
		&mut self,
		expected: impl TryInto<Path, Error: std::fmt::Debug>,
	) -> RouteInfo {
		match self.expect_next().await {
			RouteEvent {
				kind: RouteKind::Restart,
				announce,
			} => {
				assert_eq!(
					announce.prefix,
					expected.try_into().expect("expected path"),
					"wrong prefix"
				);
				announce.route
			}
			other => panic!("should be a restart: got {other:?}"),
		}
	}

	#[cfg(test)]
	pub(crate) async fn expect_next_ended(&mut self, expected: impl TryInto<Path, Error: std::fmt::Debug>) {
		match self.expect_next().await {
			RouteEvent {
				kind: RouteKind::End,
				announce,
			} => assert_eq!(
				announce.prefix,
				expected.try_into().expect("expected path"),
				"wrong prefix"
			),
			other => panic!("should be a retraction: got {other:?}"),
		}
	}

	#[cfg(test)]
	pub(crate) async fn expect_next_offline(&mut self, expected: impl TryInto<Path, Error: std::fmt::Debug>) {
		match self.expect_next().await {
			RouteEvent {
				kind: RouteKind::Offline,
				announce,
			} => assert_eq!(
				announce.prefix,
				expected.try_into().expect("expected path"),
				"wrong prefix"
			),
			other => panic!("should go offline: got {other:?}"),
		}
	}

	fn new(
		root: Path,
		cursors: Vec<TableCursor>,
		state: kio::Producer<OriginConsumerState>,
		stats: stats::Session,
		shared: &kio::Shared<SendCell<OriginState>>,
		timers: Deadlines,
	) -> Self {
		let mut ids = Vec::with_capacity(cursors.len());
		let update_hold;
		{
			let mut table = shared.lock();
			update_hold = table.update_hold;
			if table.closed {
				// A cursor on a dead origin is born ended.
				if let Ok(mut state) = state.write() {
					state.ended = true;
				}
			} else {
				for cursor in cursors {
					let id = ConsumerId::new();
					table.register_cursor(shared, id, cursor);
					ids.push(id);
				}
			}
			// Under the table lock, so no snapshot lands between the count and this.
			if let Ok(mut state) = state.write()
				&& state.waiting.load(Ordering::Relaxed) == 0
			{
				state.owe();
			}
		}

		Self {
			ids,
			shared: shared.clone(),
			root,
			state,
			stats,
			guards: HashMap::new(),
			#[cfg(feature = "async")]
			park: kio::Park::default(),
			update_hold,
			retracted: HashMap::new(),
			anchoring: VecDeque::new(),
			expiring: VecDeque::new(),
			hold: crate::clock::Deadline::new(&timers),
			timers,
		}
	}

	/// Start a retraction's quarantine, a [`lite06_churn`] mitigation. A delivered
	/// announcement leaves it to expire: later ones for the prefix are updates, which it
	/// never holds.
	fn quarantine(&mut self, event: &RouteEvent, now: Instant) {
		let RouteEvent {
			kind: RouteKind::End | RouteKind::Offline,
			announce: update,
		} = event
		else {
			return;
		};
		if self.update_hold.is_zero() || !lite06_churn::hunts(&update.route.hops, update.route.node) {
			return;
		}
		// An anonymous route names no publisher, so its quarantine holds nothing.
		let publisher = lite06_churn::publisher(&update.route.hops);
		// The reading may be stale; [`Self::settle`] starts the quarantine on a fresh one.
		let quarantine = Quarantine {
			held: Held::Anchoring(now),
			publisher,
			identity: (
				update
					.route
					.identity
					.clone()
					.expect("a delivered route has an identity"),
				update.route.epoch,
			),
			rank: (update.route.cost, update.route.hops.len()),
		};
		let replaced = self.retracted.insert(update.prefix.clone(), quarantine);
		// Lite-06 churn (see [`lite06_churn`]): a prefix retracted again at the same
		// reading is already queued, so churn between clock readings can't grow the queue
		// past one entry per prefix.
		if !replaced.is_some_and(|q| q.held == Held::Anchoring(now)) {
			self.anchoring.push_back((now, update.prefix.clone()));
		}
	}

	/// Start the quarantines of retractions the clock has since moved past, and
	/// forget ended ones. Returns when to wake to read the clock again, if any remain.
	fn settle(&mut self, now: Instant) -> Option<Instant> {
		// Both queues are in clock order, so only their fronts can be due. An entry
		// whose prefix was since announced or retracted again no longer matches.
		while let Some((seen, prefix)) = self.anchoring.front() {
			if *seen >= now {
				break;
			}
			if let Some(quarantine) = self.retracted.get_mut(prefix)
				&& quarantine.held == Held::Anchoring(*seen)
			{
				quarantine.held = Held::Until(now.saturating_add(RETRACT_QUARANTINE));
				self.expiring
					.push_back((now.saturating_add(RETRACT_QUARANTINE), prefix.clone()));
			}
			self.anchoring.pop_front();
		}
		while let Some((until, prefix)) = self.expiring.front() {
			if *until > now {
				break;
			}
			if self
				.retracted
				.get(prefix)
				.is_some_and(|q| q.held == Held::Until(*until))
			{
				self.retracted.remove(prefix);
			}
			self.expiring.pop_front();
		}
		let anchoring = self
			.anchoring
			.front()
			.map(|(seen, _)| seen.saturating_add(Duration::from_nanos(1)));
		earliest(anchoring, self.expiring.front().map(|(until, _)| *until))
	}

	/// Drive the egress announce guards for one update.
	fn hand_out(&mut self, event: RouteEvent) -> RouteEvent {
		match &event {
			RouteEvent {
				kind: RouteKind::Start | RouteKind::Update | RouteKind::Restart,
				announce,
			} => {
				let scope = self.stats.egress(self.root.rejoin(&announce.prefix));
				self.guards
					.entry(announce.prefix.clone())
					.or_insert_with(|| scope.announce());
			}
			RouteEvent {
				kind: RouteKind::End | RouteKind::Offline,
				announce,
			} => {
				self.guards.remove(&announce.prefix);
			}
		}
		event
	}

	/// The next route announcement, update, or retraction, its prefix relative to
	/// this cursor's root, or `None` once the cursor is closed.
	///
	/// A retraction is only delivered for a previously announced prefix, and a
	/// repeated announcement for the same prefix is a metadata update. With the
	/// `async` feature, the consumer is also a `futures::Stream` of the same events.
	#[cfg_attr(feature = "async", kio::wrapper)]
	pub fn poll_next(&mut self, waiter: &kio::Waiter) -> Poll<Option<RouteEvent>> {
		self.poll_next_with_lost(waiter).map(|opt| opt.map(|(event, _)| event))
	}

	/// [`Self::poll_next`], also reporting whether a `Restart` replaced an offline identity.
	fn poll_next_with_lost(&mut self, waiter: &kio::Waiter) -> Poll<Option<(RouteEvent, bool)>> {
		loop {
			let now = self.timers.now();
			let settling = self.settle(now);
			let mut wake = None;
			// Decided without touching the queue: parking what it holds back is a write,
			// which would wake whoever waits on it, this poll included.
			let mut state = match self.state.poll(waiter, |state| match state.due(now) {
				true => Poll::Ready(()),
				false => {
					wake = state.wake();
					Poll::Pending
				}
			}) {
				Poll::Ready(Ok(state)) => state,
				// Closed: discard the Ref so its MutexGuard doesn't escape this call.
				Poll::Ready(Err(_)) => return Poll::Ready(None),
				Poll::Pending => {
					self.hold.set(earliest(wake, settling));
					ready!(self.hold.poll(waiter));
					continue;
				}
			};
			if state.pending.is_empty() {
				// Ended by the origin's teardown, pending updates already drained; close
				// the channel so every closure signal agrees.
				state.close();
				return Poll::Ready(None);
			}
			// Whatever was due may all be held, parked until a later poll.
			let Ok(prefix) = state.scan(&self.retracted, now, self.update_hold) else {
				continue;
			};
			let (event, lost) = state.take_prefix(prefix);
			drop(state);
			self.quarantine(&event, now);
			return Poll::Ready(Some((self.hand_out(event), lost)));
		}
	}

	/// [`Self::try_next`], also reporting whether a `Restart` replaced an offline identity.
	fn try_next_with_lost(&mut self) -> Option<(RouteEvent, bool)> {
		let now = self.timers.now();
		let settling = self.settle(now);
		// Read first, so a call with nothing due writes nothing; see `poll_next`.
		let idle = {
			let state = self.state.read();
			(!state.due(now) || state.pending.is_empty()).then(|| state.wake())
		};
		let scanned = match idle {
			Some(wake) => Err(wake),
			None => {
				let mut state = self.state.write().ok()?;
				state
					.scan(&self.retracted, now, self.update_hold)
					.map(|prefix| state.take_prefix(prefix))
			}
		};
		let (event, lost) = match scanned {
			Ok(taken) => taken,
			Err(wake) => {
				// Arm the hold even though nothing polls it: the armed timer wakes the
				// driver, so its clock reaches the deadline for a later call to see.
				self.hold.set(earliest(wake, settling));
				return None;
			}
		};
		self.quarantine(&event, now);
		Some((self.hand_out(event), lost))
	}

	/// Returns the next event without blocking.
	///
	/// Returns None if there is no event available; NOT because the cursor is closed.
	/// Use [`Self::is_closed`] to check if the cursor is closed.
	pub fn try_next(&mut self) -> Option<RouteEvent> {
		self.try_next_with_lost().map(|(event, _)| event)
	}

	/// Returns true if the cursor is closed (no more updates will arrive).
	pub fn is_closed(&self) -> bool {
		let state = self.state.read();
		state.is_closed() || state.ended
	}

	/// Whether this consumer has synced; see [`Self::poll_synced`].
	#[cfg(test)]
	pub(crate) fn is_synced(&self) -> bool {
		let state = self.state.read();
		state.is_closed() || state.synced()
	}

	/// Wait until this consumer has synced with what its sources announced.
	///
	/// Synced means every session feeding this scope has delivered its peer's
	/// announcements as of when it answered, and this consumer has read every event
	/// queued before then. A prefix not announced by then is not announced, rather
	/// than not heard yet. A session joining the scope later, such as a reconnect,
	/// takes this back until it syncs too; routes published on this origin
	/// itself never wait. On moq-lite-07 a session syncs only once this origin
	/// shows every claim its peer sent.
	///
	/// Synced is relative to the session's peer, never global: a relay answers with
	/// what it holds without waiting on its own upstreams. Versions that cannot mark
	/// the boundary (moq-lite-03/04, and moq-transport without MoQ Active Count) catch
	/// up once the peer accepts the request, or once it is sent when nothing answers.
	///
	/// Level-triggered: ready whenever synced, and once the cursor is closed.
	pub fn poll_synced(&self, waiter: &kio::Waiter) -> Poll<()> {
		self.state
			.poll(waiter, |state| match state.synced() {
				true => Poll::Ready(()),
				false => Poll::Pending,
			})
			.map(|_| ())
	}

	/// Whether every source feeding this consumer has delivered its initial set to the
	/// origin, whether or not this consumer has read it yet: the table then ranks every
	/// route those sources announced. See [`Self::poll_synced`].
	pub(crate) fn sources_synced(&self) -> bool {
		self.state.read().sources_synced()
	}

	/// Poll until [`Self::sources_synced`], registering `waiter` until then.
	pub(crate) fn poll_sources_synced(&self, waiter: &kio::Waiter) -> Poll<()> {
		self.state
			.poll(waiter, |state| match state.sources_synced() {
				true => Poll::Ready(()),
				false => Poll::Pending,
			})
			.map(|_| ())
	}

	// The wire sender uses this only to bound its initial replay.
	#[cfg(feature = "async")]
	pub(crate) fn pending_len(&self) -> usize {
		self.state.read().pending.len()
	}

	// A wider wire grant must reuse pending slots, rather than bypass the initial queue.
	#[cfg(feature = "async")]
	pub(crate) fn replay<'a>(&mut self, advertised: impl IntoIterator<Item = &'a Path>, revoked: &HashSet<Path>) {
		let advertised: HashSet<_> = advertised.into_iter().collect();
		let table = self.shared.lock();
		let Ok(mut state) = self.state.write() else {
			return;
		};
		for id in &self.ids {
			let Some(cursor) = table.cursors.get(id) else {
				continue;
			};
			for (presented, CursorRoute { meta, .. }) in &cursor.current {
				let prefix = cursor.under.rejoin(presented);
				if revoked.contains(&prefix) {
					state.apply_unannounce(prefix, meta.clone(), Gone::End);
					continue;
				}
				if advertised.contains(&prefix) {
					if state.pending.get(&prefix).is_some_and(|pending| {
						matches!(
							pending.update,
							Some(PendingUpdate::Unannounce(..) | PendingUpdate::UnannounceAnnounce { .. })
						)
					}) {
						state.apply_announce(prefix, meta.clone());
					}
					continue;
				}
				// The wire never sent this route, so it is a fresh start without a hold.
				state.delivered.remove(&prefix);
				self.retracted.remove(&prefix);
				state.put(prefix, PendingUpdate::Announce(meta.clone()));
			}
		}
	}

	/// Returns the root that is automatically stripped from emitted prefixes.
	pub fn root(&self) -> &Path {
		&self.root
	}

	/// Converts an emitted prefix back to one rooted at the origin.
	pub fn absolute(&self, prefix: impl TryInto<Path, Error: Into<Error>>) -> Result<Path, Error> {
		Ok(self.root.join(&path::convert(prefix)?)?)
	}
}

#[cfg(feature = "async")]
impl futures::Stream for Routes {
	type Item = RouteEvent;

	fn poll_next(self: std::pin::Pin<&mut Self>, cx: &mut std::task::Context<'_>) -> Poll<Option<Self::Item>> {
		let this = self.get_mut();
		let mut park = std::mem::take(&mut this.park);
		let result = park.poll(cx, |waiter| this.poll_next(waiter));
		this.park = park;
		result
	}
}

impl Drop for Routes {
	fn drop(&mut self) {
		let mut state = self.shared.lock();
		for id in &self.ids {
			if let Some(cursor) = state.cursors.remove(id) {
				for head in &cursor.heads {
					state.routes.remove_cursor(head, *id);
					if cursor.interested {
						state.remove_interest(&self.shared, head);
					}
				}
				if cursor.ranks_above() {
					state.routes.remove_root(&cursor.root);
				}
			}
		}
	}
}

#[cfg(test)]
use futures::FutureExt;

#[cfg(test)]
#[expect(missing_docs, reason = "test-only assertion helpers")]
impl Routes {
	/// The route of an active event at `expected`.
	fn active(event: RouteEvent, expected: &Path) -> RouteInfo {
		match event {
			RouteEvent {
				kind: RouteKind::Start | RouteKind::Update | RouteKind::Restart,
				announce,
			} => {
				assert_eq!(announce.prefix, *expected, "wrong prefix");
				announce.route
			}
			other => panic!("should be an active route: got {other:?}"),
		}
	}

	/// The next update must be an active route at `expected`; returns it.
	pub fn assert_next_active(&mut self, expected: impl TryInto<Path, Error: std::fmt::Debug>) -> RouteInfo {
		let event = kio::wait(|waiter| self.poll_next(waiter))
			.now_or_never()
			.expect("next blocked")
			.expect("no next");
		Self::active(event, &expected.try_into().expect("expected path"))
	}

	pub fn assert_next_wait(&mut self) {
		if let Some(event) = kio::wait(|waiter| self.poll_next(waiter)).now_or_never() {
			panic!("next should block: got {event:?}");
		}
	}
}

/// Test-only construction shorthand: build the producer and spawn its driver on
/// the test executor, mirroring what `moq_tokio::origin::spawn` does for
/// applications.
#[cfg(test)]
pub(crate) trait ProduceTest {
	fn produce(self) -> Producer;
}

#[cfg(test)]
impl ProduceTest for Config {
	fn produce(self) -> Producer {
		#[cfg(not(feature = "async"))]
		let self_ = Self {
			update_hold: Duration::ZERO,
			..self
		};
		#[cfg(feature = "async")]
		let self_ = self;
		let (producer, driver) = Producer::new(self_);
		#[cfg(feature = "async")]
		if kio::clock::sim::is_running() {
			kio::clock::sim::spawn(crate::clock::run(driver));
			return producer;
		}
		{
			// A sync test: nothing polls the driver, and dropping it would tear
			// the origin down, so leak it and rely on the synchronous half.
			std::mem::forget(driver);
		}
		producer
	}
}

#[cfg(test)]
impl ProduceTest for Hop {
	fn produce(self) -> Producer {
		Config::from(self).produce()
	}
}

/// Test-only: an origin's config for a local hop.
#[cfg(test)]
impl From<Hop> for Config {
	fn from(hop: Hop) -> Self {
		Self::new(NonZeroU64::new(hop.id).expect("a local hop is non-zero"))
	}
}

/// Test-only: one peer's route selected for `room/a`, which a test withdraws or
/// replaces to drive the [`broadcast::RequestValidity`](crate::model::broadcast::RequestValidity)
/// it hands out.
#[cfg(all(test, feature = "async"))]
pub(crate) struct TestSelection {
	origin: Producer,
	route: Option<Claim>,
	replacement: Option<Claim>,
}

#[cfg(all(test, feature = "async"))]
impl TestSelection {
	const PEER: u64 = 2;

	pub(crate) fn new() -> Self {
		let origin = Hop::new(1).unwrap().produce();
		let route = origin
			.forward("room", RouteInfo::new().with_via(Hop::new(Self::PEER).unwrap()))
			.unwrap();
		Self {
			origin,
			route: Some(route),
			replacement: None,
		}
	}

	/// What a request for `room/a` through the selected route must still hold.
	pub(crate) fn validity(&self) -> crate::model::broadcast::RequestValidity {
		crate::model::broadcast::RequestValidity::for_source(self.route.as_ref().unwrap(), &Path::from_static("room/a"))
	}

	/// The peer withdraws the route.
	pub(crate) fn withdraw(&mut self) {
		self.route = None;
	}

	/// Another identity of the peer takes the path.
	pub(crate) fn replace(&mut self) {
		let route = RouteInfo::new().with_via(Hop::new(Self::PEER).unwrap());
		self.replacement = Some(self.origin.forward("room/a", route).unwrap());
	}
}

/// A judge's view of one path stacked with other identities' routes, for the `rivals` bench.
#[cfg(all(feature = "async", any(test, feature = "_fuzz")))]
pub(crate) struct RivalBench {
	origin: Producer,
	_driver: Driver,
	_routes: Vec<Route>,
	path: Path,
	serving: Identity,
	/// The rival in turn: its identity and route.
	rival: (Identity, u64),
	horizons: Vec<Horizon>,
}

#[cfg(all(feature = "async", any(test, feature = "_fuzz")))]
impl RivalBench {
	/// The judged identity winning `live`, with `identities` other identities announced there
	/// behind it, the best of them the rival in turn.
	pub(crate) fn new(identities: usize) -> Self {
		let (origin, driver) = Producer::new(Config::default());
		let path = Path::new("live").expect("a valid path");
		let announce = |cost: u64| {
			let options = RouteOptions::hidden()
				.with_cost(cost)
				.with_identity(Identity::random(), 0);
			let route = origin.route(path.clone(), options).expect("in scope");
			route.announce().expect("announced");
			route
		};
		let routes: Vec<Route> = (0..=identities as u64).map(announce).collect();
		let serving = routes[0].identity();
		let horizons = vec![Horizon::default()];
		let identity = routes[1].identity();
		let route = {
			let table = origin.shared.read();
			(table.routes)
				.rival(&path, &horizons, &serving, &identity)
				.expect("a rival")
				.route
		};
		Self {
			origin,
			_driver: driver,
			_routes: routes,
			path,
			serving,
			rival: (identity, route),
			horizons,
		}
	}

	/// One more identity announcing at the path and leaving it, the judge looking again after each,
	/// as on every change at the path: what a stacked claim costs a judge that holds its rival.
	pub(crate) fn churn(&mut self) {
		let options = RouteOptions::hidden()
			.with_cost(u64::from(u32::MAX))
			.with_identity(Identity::random(), 0);
		let route = self.origin.route(self.path.clone(), options).expect("in scope");
		route.announce().expect("announced");
		self.look();
		drop(route);
		self.look();
	}

	/// A pass beginning: one walk of the path's ranking for every identity that takes a turn in it.
	pub(crate) fn pass(&self) -> usize {
		let table = self.origin.shared.read();
		(table.routes)
			.rival_identities(&self.path, &self.horizons, &self.serving)
			.len()
	}

	/// What [`JudgeTask::select`] does on a change: the winner, then the rival in turn kept.
	fn look(&self) {
		let table = self.origin.shared.read();
		let winner = (table.routes).best_route(&self.path, Horizon::default(), &HashSet::new(), |_| true);
		assert!(winner.is_some_and(|winner| winner.identity == self.serving));
		let (identity, route) = &self.rival;
		let rival = (table.routes).rival_at(&self.path, &self.horizons, &self.serving, *route);
		assert!(
			rival.is_some_and(|rival| rival.identity == *identity),
			"the rival in turn stays"
		);
	}
}

/// An origin holding a verdict at each of many paths, for the `rivals` bench's `verdicts`.
#[cfg(all(feature = "async", any(test, feature = "_fuzz")))]
pub(crate) struct VerdictBench {
	origin: Producer,
	_driver: Driver,
	_routes: Vec<Route>,
	/// A path no verdict holds at.
	path: Path,
}

#[cfg(all(feature = "async", any(test, feature = "_fuzz")))]
impl VerdictBench {
	/// `verdicts` paths, each with a silent identity demoted for a live one.
	pub(crate) fn new(verdicts: usize) -> Self {
		let (origin, driver) = Producer::new(Config::default());
		let mut routes = Vec::with_capacity(2 * verdicts);
		for index in 0..verdicts {
			let path = Path::new(&format!("live/{index}")).expect("a valid path");
			let announce = |cost: u64| {
				let options = RouteOptions::hidden()
					.with_cost(cost)
					.with_identity(Identity::random(), 0);
				let route = origin.route(path.clone(), options).expect("in scope");
				route.announce().expect("announced");
				route
			};
			let (silent, live) = (announce(0), announce(1));
			origin.shared.lock().demote(&path, silent.identity(), live.identity());
			routes.extend([silent, live]);
		}
		assert_eq!(origin.shared.read().routes.demoted.len(), verdicts);
		Self {
			origin,
			_driver: driver,
			_routes: routes,
			path: Path::new("other").expect("a valid path"),
		}
	}

	/// A route announcing at a path no verdict holds at, and leaving it.
	pub(crate) fn churn(&mut self) {
		let options = RouteOptions::hidden().with_identity(Identity::random(), 0);
		let route = self.origin.route(self.path.clone(), options).expect("in scope");
		route.announce().expect("announced");
		drop(route);
	}
}

#[cfg(test)]
#[path = "origin/tests.rs"]
mod tests;
