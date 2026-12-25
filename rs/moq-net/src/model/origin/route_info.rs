//! Value types, origin configuration, hop chains, and wire-encoded route metadata.

use super::*;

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
	pub(super) id: u64,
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
	pub(in super::super) const RETRACT_QUARANTINE: Duration = Duration::from_secs(2);

	/// Whether a route arrived over a hop chain (moq-lite-03 to 06, or moq-transport),
	/// whose withdrawals hunt through stale paths: the only routes these mitigations
	/// hold. A moq-lite-07 route names the node claiming it, whose withdrawal is final,
	/// and one published here crossed no hop.
	pub(in super::super) fn hunts(hops: &super::Hops, node: Option<crate::route::NodeName>) -> bool {
		node.is_none() && !hops.is_empty()
	}

	/// The publisher a hop chain starts at, if it names one.
	pub(in super::super) fn publisher(hops: &super::Hops) -> Option<super::Hop> {
		hops.iter().next().copied().filter(|hop| *hop != super::Hop::UNKNOWN)
	}

	/// Whether `identity` and `other` may be one broadcast that reached here over two
	/// sessions: each session mints its own identity for a hop chain, which carries none.
	pub(in super::super) fn same_stream(identity: &crate::Identity, other: &crate::Identity) -> bool {
		identity == other || (identity.is_minted() && other.is_minted())
	}

	/// Whether a restart onto `meta` may be a fall back from the `delivered` route onto
	/// a worse path to its publisher, which a withdrawal hunts through: the update hold
	/// waits it out as it does an update. A replacement session ranks the same and
	/// another publisher's broadcast names another first hop, so neither waits.
	pub(in super::super) fn falls_back(delivered: &super::Delivered, meta: &super::RouteMeta) -> bool {
		hunts(&meta.0, meta.6)
			&& delivered.publisher.is_some()
			&& delivered.publisher == publisher(&meta.0)
			&& same_stream(&delivered.identity, &meta.3)
			&& (meta.1, meta.0.len()) > delivered.rank
	}
}
pub(super) use lite06_churn::{DEFAULT_UPDATE_HOLD, RETRACT_QUARANTINE};

impl Default for Config {
	/// A node minted per origin, with no byte target and the default idle expiry.
	#[expect(deprecated, reason = "Preserve the legacy cache duration ceiling until removal")]
	fn default() -> Self {
		let pool = cache::Pool::new(cache::Config::default().with_expiry(cache::DEFAULT_EXPIRY));
		Self {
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
pub(super) const MAX_HOP_LIMIT: NonZeroUsize = NonZeroUsize::new(MAX_HOPS).unwrap();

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
pub(super) const MAX_COST: u64 = kixel_net::route::MAX_COST;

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
pub struct Incarnation(pub(in crate::model) Identity, pub(in crate::model) u64);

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
	/// When [`Self::primary`] last changed, 0 if it never did. A primary way older than another
	/// way's turn was replaced, and its session has yet to apply that.
	pub turn: u64,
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
			turn: 0,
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
	pub(super) hidden: bool,
	pub(super) cost: Cost,
	pub(super) auth: Option<crate::auth::Credential>,
	pub(super) identity: Option<(Identity, u64)>,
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
	pub(super) fn info(&self) -> RouteInfo {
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
pub(super) struct ConsumerId(u64);

impl ConsumerId {
	pub(super) fn new() -> Self {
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
pub(super) fn rendezvous(path: &str, identity: &Identity) -> u64 {
	fnv(0xcbf2_9ce4_8422_2325, path, identity.as_str().bytes())
}

/// The hash that spreads a pool's named identities over `path`s: a named identity reads
/// the same on every node, so every relay picks the same one. Its basis is
/// `spreadHash`'s in `js/net`.
pub(super) fn identity_key(path: &str, identity: &Identity) -> u64 {
	fnv(0x420C0DECB00B, path, identity.as_str().bytes())
}
/// The `(hops, cost, peer_node, identity, epoch, auth, node, available, above, standing)`
/// metadata an announce cursor delivers alongside a prefix.
pub(super) type RouteMeta = (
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
pub(super) type Standing = (bool, Option<Priority>);

/// The earlier of two optional deadlines.
pub(super) fn earliest(a: Option<Instant>, b: Option<Instant>) -> Option<Instant> {
	match (a, b) {
		(Some(a), Some(b)) => Some(a.min(b)),
		(a, b) => a.or(b),
	}
}
