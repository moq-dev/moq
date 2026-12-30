//! Route entries, ranking, horizon filtering, scopes, mounts, and exact-path rules.

use super::*;

/// The highest epoch each identity reaches among a set of candidates, per claim: an older
/// incarnation of an identity is never eligible, however cheap, since its publisher was
/// replaced. A claim is its own prefix ([`RouteEntry::claimed`]), wherever it is filed, so a
/// broader claim shown at a prefix is another claim than the one made there, and its epoch
/// supersedes nothing of it. Built in one pass, so ranking N candidates stays linear. Only
/// epochs above 0 are kept, since nothing is below 0: the common case, where every identity
/// announces epoch 0, allocates nothing.
pub(super) struct Epochs<'a>(HashMap<(&'a str, &'a Identity), u64>);

impl<'a> Epochs<'a> {
	pub(super) fn of(candidates: impl Iterator<Item = &'a RouteEntry>) -> Self {
		let mut highest = HashMap::new();
		for entry in candidates.filter(|entry| entry.epoch > 0) {
			let epoch = highest.entry((entry.claimed(), &entry.identity)).or_insert(0);
			*epoch = (*epoch).max(entry.epoch);
		}
		Self(highest)
	}

	/// Whether a candidate carries `entry`'s identity at a higher epoch on the same claim.
	pub(super) fn superseded(&self, entry: &RouteEntry) -> bool {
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
/// dearer way and back, which a reader sees as two moves. A primary way older than another
/// candidate's [`Lane::turn`] was replaced, so it holds nothing back: standing alone between
/// one session's demotion and another's promotion, it would be such a detour itself. Once the
/// closest way leaves the candidates, as when its session closes, the others rank as usual.
/// Built in linear time, like [`Epochs`], so ranking stays linear; a set with no other way
/// allocates nothing.
pub(super) struct Closest<'a>(HashMap<(u64, &'a Identity), Newest>);

/// The newest [`Lane::turn`] among a showing's candidates, and whether a primary way is at it.
#[derive(Default)]
struct Newest {
	turn: u64,
	primary: bool,
}

impl<'a> Closest<'a> {
	pub(super) fn of(candidates: impl Iterator<Item = &'a RouteEntry> + Clone) -> Self {
		let mut showings: HashMap<_, Newest> = HashMap::new();
		if candidates
			.clone()
			.any(|entry| entry.node.is_some() && !entry.lane.primary)
		{
			for entry in candidates.filter(|entry| entry.node.is_some()) {
				let newest = showings.entry((entry.lane.lifecycle, &entry.identity)).or_default();
				if entry.lane.turn > newest.turn {
					*newest = Newest {
						turn: entry.lane.turn,
						primary: false,
					};
				}
				newest.primary |= entry.lane.primary && entry.lane.turn == newest.turn;
			}
		}
		Self(showings)
	}

	/// Whether `entry` is another way to a showing whose closest way is a candidate.
	pub(super) fn standby(&self, entry: &RouteEntry) -> bool {
		!self.0.is_empty()
			&& entry.node.is_some()
			&& !entry.lane.primary
			&& (self.0.get(&(entry.lane.lifecycle, &entry.identity))).is_some_and(|newest| newest.primary)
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
/// then the node claiming it, as every node that knows the claim ranks it. Between the ways to
/// one claimant, the closest or the last that was ([`Lane::turn`]) goes first, so a reader
/// between two changes stays where it is. Any other tie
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
pub(super) fn route_order(path: &Path, entry: &RouteEntry) -> RouteOrder {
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
	let way = (Reverse(entry.lane.turn), !entry.lane.primary);
	(route_rank(entry), tie, way, Reverse(entry.id))
}

/// The key [`route_order`] ranks an entry by: lower wins.
pub(super) type RouteOrder = (RouteRank, (u64, u64), (Reverse<u64>, bool), Reverse<u64>);

/// How good a route is, ties aside: lower wins. First a route that reaches its origin (see
/// [`RouteInfo::available`]), then one that is not draining (see [`RouteInfo::draining`]), so
/// a peer that sent a GOAWAY ranks below every live route yet above one held unavailable,
/// which may serve nothing. Then the higher link [`Priority`], so metrics from different
/// operators are never compared. Then an identified chain (no 0) outranks an anonymous one
/// regardless of cost, then the cheapest cost, then a broadcast published on this origin (it
/// serves what is here, not a claim that has to ask), then the shortest hop chain. The
/// availability, drain, priority and cost tiers are the draft's (Resolution), as the route
/// layer ranks the claims of one filing ([`crate::route::relay::claim_order`]). Its closest way
/// ([`Lane::primary`]) is no part of the rank: it is the best ranked once every session applied
/// the change that chose it, and [`Closest`] holds the others back until then.
pub(super) fn route_rank(entry: &RouteEntry) -> RouteRank {
	// A lite-07 claim ranks as the one hop to its origin node: the rest of its hops are
	// the moq-lite-06 chain it carries only for loop detection and translation.
	let (anonymous, hops) = match entry.node {
		Some(_) => (false, 1),
		None => (entry.is_anonymous(), entry.hops.len()),
	};
	(
		!entry.available,
		entry.draining,
		Reverse(entry.link_priority()),
		anonymous,
		entry.cost,
		!entry.local,
		hops,
	)
}

/// The key [`route_rank`] ranks an entry by: lower wins.
type RouteRank = (bool, bool, Reverse<Priority>, bool, Cost, bool, usize);

/// The first non-anonymous (`id != 0`) hop in `hops`, matching `OwnClaims::apply`'s
/// filtering of `Hop::UNKNOWN` when populating `claim.chain`.
pub(super) fn first_identified_hop(hops: &Hops) -> Option<u64> {
	hops.iter().map(|hop| hop.id()).find(|id| *id != 0)
}

/// How many non-anonymous (`id != 0`) hops precede `claimant` in `hops`.
///
/// Within a single routing domain, a minted lite-07 claim's chain carries its lite-06
/// hops followed by its claiming relay (`subscriber/routed.rs`), so this counts its
/// lite-06 depth. Across a scoped-grant crossing, stamped boundary relays conservatively
/// overcount depth, never suppressing wrongly or oscillating.
pub(super) fn lite06_hops_before(hops: &Hops, claimant: u64) -> usize {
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
pub(super) fn upstream_visible(entry: &RouteEntry) -> bool {
	!entry.marked && entry.link != Link::Upstream && entry.hops.len() + 2 < kixel_net::route::MAX_HOPS
}

/// TEMPORARY MIGRATION (lite-06 -> lite-07), delete once no pre-lite-07 relay joins
/// a mesh: reference specification of whether a live lite-07 route `other` at the same
/// prefix strictly dominates a learned pre-lite-07 transit route `entry`
/// (`Link::Peer` / `Link::Upstream`), so `OwnClaims` need not re-advertise `entry` as a
/// redundant minted claim. Production lookups use the indexed [`Dominators`] structure on
/// [`Entries`]; tests verify the index matches this oracle on every entry.
#[cfg(test)]
pub(super) fn dominated_by(entry: &RouteEntry, other: &RouteEntry) -> bool {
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

/// One announced route in the origin's table, absolute prefix.
pub(super) struct RouteEntry {
	pub(super) id: u64,
	/// When the entry last became [live](Self::live), changed its [`route_rank`], or moved to
	/// another identity or epoch, from the counter [`Self::id`] comes from: of equally ranked
	/// routes, the one held longest keeps winning (see [`route_order`]).
	pub(super) since: u64,
	/// The stream this route serves; see [`RouteInfo::identity`].
	pub(super) identity: Identity,
	/// Which incarnation of the identity; see [`RouteInfo::epoch`].
	pub(super) epoch: u64,
	/// Where the entry is filed: the prefix it was announced at, or one of its producer's
	/// grant prefixes beneath it, so the entry may serve its whole subtree.
	pub(super) prefix: Path,
	/// How many segments [`Self::prefix`] lies beneath the prefix it was announced at,
	/// which [`Lane::above`] already counts: what an update adds to the route it is given.
	pub(super) below: u8,
	/// The absolute subtrees the announcing producer may not serve, even beneath
	/// a covering prefix; see [`OriginScope::unserved`].
	pub(super) unserved: Arc<[Path]>,
	/// The names the announcing producer never serves.
	pub(super) withheld: Arc<Withheld>,
	/// The exact paths the announcing producer is limited to; see [`Producer::scope_exact`].
	pub(super) exact: Exact,
	/// Whether, with exact paths, the claim is spread over every one it covers, as one made here
	/// is, so each filing serves only its own path. Fixed when filed; a filing shown beneath its
	/// claim's prefix serves only its own path too, by its current [`Lane::above`] (see
	/// [`Self::serves_only_its_prefix`]).
	pub(super) alone: bool,
	pub(super) hops: Hops,
	pub(super) cost: Cost,
	/// The auth the request advertising the route carries; see [`RouteInfo::auth`].
	pub(super) auth: Option<crate::auth::Credential>,
	/// The rank of the link the entry arrived on; see [`Producer::with_priority`].
	pub(super) priority: Priority,
	/// The announcing session's declared or assigned identity. Split-horizon
	/// matches this as well as [`Self::hops`], so an anonymous hop 0 still
	/// cannot echo back to the session it came from.
	pub(super) via: Hop,
	/// The id this end assigned the announcing session; see [`RouteInfo::peer_node`].
	pub(super) peer_node: Option<crate::NodeId>,
	/// Unique per inbound connection, even when several links share a pinned peer node.
	#[cfg(feature = "_relay")]
	pub(super) registration: Option<Arc<stats::Observation>>,
	/// Whether this is a broadcast published on this origin, which wins a cost tie and
	/// keeps its own cache.
	pub(super) local: bool,
	/// The link the entry arrived on, from the handle that inserted it.
	pub(super) link: Link,
	/// The route crossed a marked link before it; see [`RouteInfo::marked`].
	pub(super) marked: bool,
	/// The forwarding node whose claim the route follows; see [`RouteInfo::node`].
	pub(super) node: Option<crate::route::NodeName>,
	/// The route layer's route it follows; see [`RouteInfo::lane`].
	pub(super) lane: Lane,
	/// Whether the route ranks below every other available one; see [`RouteInfo::draining`].
	pub(super) draining: bool,
	/// Whether a usable path reaches the route's origin; see [`RouteInfo::available`].
	pub(super) available: bool,
	/// The queue requests under this route are served from, when the announcer
	/// serves content on demand (a [`Claim`]). `None` for an advertise-only
	/// announcement ([`Producer::announce`]) and for a local broadcast.
	pub(super) server: Option<kio::Shared<ServeState>>,
	/// The queue of the claim whose request this exact route answers, when it is a job's
	/// ([`Request::route`]). See [`AnnounceProducer::inverts`].
	pub(super) job: Option<kio::Shared<ServeState>>,
	/// The broadcast published on this origin at exactly `prefix`, when the
	/// entry is one: requests resolve to it directly, and the newest one at a
	/// path wins through [`route_order`].
	pub(super) source: Option<broadcast::Consumer>,
	/// Whether the entry exists for anyone: cursors see it and requests resolve
	/// through it. A broadcast is in the table from creation but serves nobody,
	/// locally or remotely, until it announces.
	pub(super) advertised: bool,
	/// Whether a peer the chain passes through has since withdrawn this prefix.
	/// The route was derived from that peer's advertisement, so it serves nobody
	/// until the peer announces again. See [`Claim::withdrawn`].
	pub(super) stale: bool,
	/// The route layer let go of the claim this entry follows through another of its
	/// copies, whose own retraction is on its way. See [`Claim::retire`].
	pub(super) retired: bool,
}

impl RouteEntry {
	/// How many segments the claim's own prefix has: the entry's, less how far above it the
	/// claim was shown. The most specific claim covering a path wins, however deep the entry
	/// that shows it is filed.
	pub(super) fn specificity(&self) -> usize {
		(self.prefix.parts().count()).saturating_sub(usize::from(self.lane.above))
	}

	/// The lowest priority of a link on the way to the publisher: the link the entry arrived
	/// on, and for a lite-07 route, every link the route layer counted before it.
	pub(super) fn link_priority(&self) -> Priority {
		match self.lane.priority {
			Some(priority) => self.priority.min(Priority::new(priority)),
			None => self.priority,
		}
	}

	/// The claim's own prefix: the entry's, less how far above it the claim was shown. Claims
	/// of one prefix form one tier, whichever prefix each is filed at.
	pub(super) fn claimed(&self) -> &str {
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
	pub(super) fn authorizes(&self, path: &Path) -> bool {
		self.permits(path) && self.exact.admits(path) && (!self.serves_only_its_prefix() || *path == self.prefix)
	}

	/// Whether this filing serves its own path alone (see [`Self::authorizes`]): with exact paths,
	/// a claim spread over them, or one shown beneath the prefix it was made at, which is filed at
	/// every exact path it covers. Read from the current [`Lane::above`], which an update of a
	/// peer's claim may move across zero.
	pub(super) fn serves_only_its_prefix(&self) -> bool {
		self.alone || (!self.exact.is_whole() && self.lane.above > 0)
	}

	/// Whether the absolute `path` is outside what the announcing producer withholds and hides.
	pub(super) fn permits(&self, path: &Path) -> bool {
		!self.unserved.iter().any(|unserved| path.has_prefix(unserved)) && !self.withheld.covers(path)
	}

	/// Whether this entry authorizes both its own prefix and every descendant beneath it:
	/// neither `unserved` nor `withheld` overlaps `self.prefix`, and no exact path limits it.
	pub(super) fn authorizes_subtree(&self) -> bool {
		self.exact.is_whole()
			&& !self
				.unserved
				.iter()
				.any(|unserved| self.prefix.has_prefix(unserved) || unserved.has_prefix(&self.prefix))
			&& !self.withheld.reaches(&self.prefix)
	}

	/// Whether cursors see the entry and requests resolve through it.
	pub(super) fn live(&self) -> bool {
		self.advertised && !self.stale && !self.retired
	}

	/// Whether a metadata probe through the route costs no payload, so a front may watch it as
	/// a rival or serve it while watching one: a broadcast published here, or a route that
	/// carries the identity its publisher named (moq-lite-07). An identity a session minted came
	/// over an older hop, even when a moq-lite-07 relay forwards it since, and that hop would
	/// fetch the payload a probe asks only the headers of.
	pub(super) fn probeable(&self) -> bool {
		self.local || !self.identity.is_minted()
	}

	/// Whether the route is an application's claim ([`Producer::claim`]), whose handler answers a
	/// request by starting a job: a judge never watches one as its rival, since asking it would
	/// start that job while the path's winner may be healthy. The job's own exact route is watched
	/// once it announces.
	pub(super) fn answers_on_demand(&self) -> bool {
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
	pub(super) fn serves(&self, path: &Path) -> bool {
		self.server.is_some() || (self.source.is_some() && self.prefix == *path)
	}

	/// Whether this entry may be observed or served to a requester excluding `peer`.
	///
	/// A non-zero peer is hidden when it is the announcing session (`via`) or
	/// appears in the chain. Hop 0 identifies nobody, so it is never excluded.
	pub(super) fn visible_to(&self, exclude: Option<Hop>) -> bool {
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
pub(super) fn publish_path(path: &Path) -> Result<(), Error> {
	nameable(path)?;
	if path.parts().count() > Path::MAX_PARTS {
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
pub(crate) fn validate_direct_path(path: &Path) -> Result<(), Error> {
	publish_path(path)
}

/// Cache, budget, and stats parameters cloned from an origin for direct single-session
/// broadcast consumption without pinning the origin's driver.
#[derive(Clone)]
pub(crate) struct DirectParams {
	pub pool: cache::Pool,
	pub frames: crate::model::frame::Budget,
	pub edges: crate::model::cache::Edges,
	pub stats: stats::Session,
}

impl DirectParams {
	/// Create a standalone source broadcast with this session's cache, budget, and stats.
	pub(crate) fn create_source(&self, path: &Path) -> broadcast::Producer {
		let ingress = self.stats.ingress(path);
		broadcast::Info {
			pool: self.pool.clone(),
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
// subscribers read as a wildcard, is refused before it is published or watched. So is a path
// 0.22 relays refuse (see `path::sendable`), since the origin's paths reach every session.
pub(super) fn nameable(path: &Path) -> Result<(), Error> {
	if path.as_str().contains('*') {
		return Err(Error::Path(path::Error::Wildcard));
	}
	// TEMPORARY MIGRATION (see `path::sendable`).
	if !path::sendable(path) {
		return Err(BoundsExceeded.into());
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
		.filter_map(path::member)
		.filter(|prefix| prefix.has_prefix(requested) && prefix.parts().count() <= Path::MAX_PARTS && publishes(prefix))
		.map(|prefix| {
			let below = u8::try_from(prefix.parts().count() - segments).expect("a path has at most 32 segments");
			(prefix, below)
		})
		.collect()
}
/// Whether `entry`, filed at or above the absolute `from`, serves a path at or beneath `from` that
/// a reader of `allowed`, limited to `exact` and outside its `holes`, may ask for: always, unless
/// its producer is limited to exact paths. A filing that serves only its own path
/// ([`RouteEntry::authorizes`]) counts only that one.
///
/// Both lists are sorted, so this looks up the shorter run of paths in the longer one, or for a
/// reader without exact paths, the run beneath each of its prefixes: it never walks the claim's
/// paths past the first one the reader may ask for and the producer serves.
pub(super) fn serves_from(entry: &RouteEntry, from: &Path, allowed: &Prefixes, exact: &Exact, holes: &[Path]) -> bool {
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
pub(super) type FrontKey = (Path, Horizon, Option<Identity>);

/// Which routes a reader sees: the split-horizon exclusion and the local-only view.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash)]
pub(super) struct Horizon {
	/// Routes whose hop chain or announcing session (`via`) is this peer are
	/// hidden. `Some(UNKNOWN)` marks an anonymous peer: no hop is excluded, but
	/// local-only broadcasts are not advertised. `None` is a local reader.
	pub(super) exclude: Option<Hop>,
	/// Hide the routes that entered from a cluster peer ([`Consumer::local`]).
	pub(super) local: bool,
	/// Hide the routes learned on an upstream link, because this reader is one
	/// ([`Link::Upstream`]): a relay never transits between two upstreams.
	pub(super) upstream: bool,
	/// Hide the routes with no room for our hop under this cap, because this reader
	/// forwards them ([`Consumer::forwardable`]). Selection then falls back to a
	/// shorter route instead of withdrawing a prefix an in-cap path still reaches.
	pub(super) max_hops: Option<NonZeroUsize>,
	/// Which origin nodes' routes this reader sees ([`Consumer::with_node`]).
	pub(super) node: NodeFilter,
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
	pub(super) fn admits(&self, entry: &RouteEntry) -> bool {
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
	pub(super) fn effective(self, routes: &RouteTable, path: &Path) -> Self {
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
pub(super) struct RemoteFront {
	/// Resolves requesters with the front's verdict. The producer lives here so the
	/// teardown can reject requesters still parked on a front whose watcher was
	/// cancelled.
	pub(super) request: kio::Producer<PendingFront>,
	/// The front's broadcast, weak: dead once the front ends, so a
	/// later request re-creates the front instead of joining a corpse.
	pub(super) broadcast: broadcast::WeakConsumer,
}

/// The last route a cursor observed at a presented prefix.
pub(super) struct CursorRoute {
	/// The stream it serves.
	pub(super) identity: Identity,
	/// What the cursor delivered with it.
	pub(super) meta: RouteMeta,
	/// Whether it serves requests: part of the dedupe key, but never delivered.
	pub(super) served: bool,
	/// The absolute prefix it was announced at.
	pub(super) prefix: Path,
	/// The route entry that won, which a lookup reports a change of.
	pub(super) id: u64,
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
pub(super) struct TableCursor {
	/// The prefix stripped from every delivered path.
	pub(super) root: Path,
	/// The absolute prefixes this cursor is scoped to (its token / scope).
	pub(super) allowed: Prefixes,
	/// Where the cursor hangs in the [`RouteTable`]: the members of `allowed`, or for a
	/// lookup its root. A route the cursor can see sits at or under one of them, or on
	/// the walk down to one.
	pub(super) heads: Vec<Path>,
	/// The routes this cursor may see (control-plane split horizon).
	pub(super) horizon: Horizon,
	/// Which routes beneath a hidden segment are reported.
	pub(super) hidden: Hidden,
	/// Whether a route whose subtree only overlaps the scope is reported too, not just
	/// one whose literal name matches it.
	pub(super) covering: bool,
	/// The delivery buffer, drained by the cursor's `poll_next`. A mounted
	/// consumer's cursors share one.
	pub(super) state: kio::Producer<OriginConsumerState>,
	/// Where this cursor's presented prefixes land in the delivery buffer: empty,
	/// or the mount the cursor reads for, relative to the consumer's root.
	pub(super) under: Path,
	/// The absolute prefixes a mount shadows: routes at or beneath them are not
	/// this cursor's to present.
	pub(super) holes: Vec<Path>,
	/// The exact paths the cursor is limited to, in the space it reads: a route beneath them
	/// is not this cursor's to present unless it is one of them.
	pub(super) exact: Exact,
	/// What [`Self::shares`] found for each route entry with exact paths, by entry id and
	/// whether it serves only its own path: neither the cursor's scope nor an entry's paths,
	/// prefix or exclusions change once made, and an update moving a peer's Above across zero
	/// asks again under the other key, so a route change asks each entry once, however long both
	/// lists are. An entry that leaves is dropped from it; one that leaves unnamed stays until the
	/// map holds [`SHARES_KEPT`] ids, when it is replaced by an empty one. Only reached under the
	/// origin's lock, so its own lock is never contended; it lets [`Self::visible`] stay `&self`
	/// inside ranking closures.
	pub(super) shared: std::sync::Mutex<HashMap<(u64, bool), bool>>,
	/// For a cursor reading through a mount: the mount, which must be able to name what
	/// it presents.
	pub(super) mount: Option<Mount>,
	/// Whether the cursor counts an [`Interest`] at each of its heads.
	pub(super) interested: bool,
	/// The last delivered best route per presented (relative) prefix, for change
	/// detection. Servability is part of the dedupe key but never leaves the model.
	pub(super) current: HashMap<Path, CursorRoute>,
	/// Whether the cursor delivers each route's link priority, and a change to it.
	pub(super) ranked: bool,
	/// Whether the cursor serves a path lookup ([`Consumer::path_routes`]), which reads only
	/// what serves its root: the entry [`RouteTable::best_route`] picks for it, as a request
	/// does. It sees only the routes covering its root, so one claiming only paths beneath it
	/// never masks the one that serves it, and it reports any change of the entry serving the
	/// root, which a refused request asks again.
	pub(super) lookup: bool,
}

impl TableCursor {
	/// A listing's allowed prefixes are rooted at or below its root. Only covering
	/// cursors (including path lookups) can present a strict ancestor there.
	pub(super) fn ranks_above(&self) -> bool {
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
	pub(super) fn presented(&self, prefix: &Path) -> Option<Path> {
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
	pub(super) fn awaits(&self, snapshot: &SnapshotEntry) -> bool {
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
	pub(super) fn visible(&self, entry: &RouteEntry) -> bool {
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
	pub(super) fn update(&mut self, presented: &Path, best: Option<&RouteEntry>, gone: Gone) {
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

/// Names a producer neither publishes nor serves, matched against absolute paths. Reads through
/// a handle holding them are unaffected.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub(super) struct Withheld {
	/// The prefixes beneath which every hidden path is; see [`Producer::exclude_hidden`].
	pub(super) hidden: Vec<Path>,
	/// Every path one of these occurs in; see [`Producer::exclude_nested`].
	pub(super) nested: Vec<Path>,
	/// Every path ending in one of these; see [`Producer::exclude_nested_exact`].
	pub(super) nested_exact: Vec<Path>,
}

impl Withheld {
	/// Whether the absolute `path` is one of them.
	fn covers(&self, path: &Path) -> bool {
		hides(&self.hidden, path)
			|| self.nested.iter().any(|name| occurs(name, path))
			|| self.nested_exact.iter().any(|name| ends(name, path))
	}

	/// Whether any could be at or beneath `prefix`, but for [`Self::nested_exact`]. Those could be
	/// anywhere, and a legacy copy of a claim is no reason to keep serving one.
	fn reaches(&self, prefix: &Path) -> bool {
		!self.nested.is_empty() || (self.hidden.iter()).any(|head| prefix.has_prefix(head) || head.has_prefix(prefix))
	}

	/// Whether a peer may still be told this node's routes and tell it its own: nothing but
	/// [`Self::nested_exact`] is withheld, whose names no peer has a claim to.
	fn plain(&self) -> bool {
		self.hidden.is_empty() && self.nested.is_empty()
	}
}

/// Whether the segments of `name` occur in a row anywhere in `path`.
fn occurs(name: &Path, path: &Path) -> bool {
	(0..)
		.map_while(|depth| path.skip(depth))
		.any(|rest| rest.has_prefix(name))
}

/// Whether the last segments of `path` are `name`.
fn ends(name: &Path, path: &Path) -> bool {
	let above = path.parts().count().checked_sub(name.parts().count());
	above
		.and_then(|depth| path.skip(depth))
		.is_some_and(|last| last == *name)
}

/// A handle's view of an origin: the absolute prefixes it may reach, and the
/// subtrees it reads from elsewhere on the origin.
#[derive(Clone)]
pub(super) struct OriginScope {
	// The paths this handle may reach, absolute, named as the handle sees them:
	// a path under a mount is authorized here, before it is resolved.
	pub(super) allowed: Prefixes,
	// The subtrees that resolve elsewhere; see [`Producer::mount`]. Disjoint.
	pub(super) mounts: Arc<[Mount]>,
	// The subtrees this handle never reaches despite `allowed`, absolute and
	// named as the handle sees them; see [`Consumer::exclude`].
	pub(super) excluded: Arc<[Path]>,
	// The names this handle never publishes nor serves. Reads are unaffected.
	pub(super) withheld: Arc<Withheld>,
	// The exact paths this handle is limited to within `allowed`, absolute and named as the
	// handle sees them; see [`Producer::scope_exact`].
	pub(super) exact: Exact,
}

impl OriginScope {
	/// Whether `allowed` alone confines the handle.
	pub(super) fn plain(&self) -> bool {
		self.excluded.is_empty() && self.withheld.plain() && self.mounts.is_empty() && self.exact.is_whole()
	}
}

/// The exact paths a handle is limited to, absolute: each reaches itself but nothing beneath
/// it, unless that is one of them too.
///
/// Only local filtering: what a handle asks its peer about and its grants stay prefixes, which
/// cover every exact path.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub(super) enum Exact {
	/// No limit.
	#[default]
	Whole,
	/// Only these paths, sorted and without repeats.
	Only(Arc<[Path]>),
}

impl Exact {
	/// The limit to exactly `paths`, sorted for lookup. `None` when there are none.
	pub(super) fn of(mut paths: Vec<Path>) -> Option<Self> {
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
	pub(super) fn paths(&self) -> Option<&[Path]> {
		match self {
			Self::Whole => None,
			Self::Only(paths) => Some(paths),
		}
	}

	/// Whether no exact path limits anything.
	pub(super) fn is_whole(&self) -> bool {
		matches!(self, Self::Whole)
	}

	/// This limit kept to `path` alone, one of the exact paths; still no limit if it was none.
	pub(super) fn only(&self, path: &Path) -> Self {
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
	pub(super) fn admits(&self, path: &Path) -> bool {
		self.paths().is_none_or(|exact| Self::holds(exact, path.as_str()))
	}

	/// Whether a route at the absolute `prefix` covers an exact path: one at or beneath it.
	pub(super) fn reaches(&self, prefix: &Path) -> bool {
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
	pub(super) fn filed(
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
			.filter(|path| covers(path) && path.parts().count() <= Path::MAX_PARTS && publishes(path))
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
	pub(super) fn through(&self, mount: &Mount) -> Option<Self> {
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
pub(super) struct Through {
	pub(super) allowed: Prefixes,
	pub(super) holes: Vec<Path>,
	pub(super) exact: Exact,
}

/// A subtree a handle reads from elsewhere on the origin: `at/rest` resolves at
/// `target/rest`. Both absolute. An exact mount reads only `target` itself, at `at`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(super) struct Mount {
	pub(super) at: Path,
	pub(super) target: Path,
	pub(super) exact: bool,
}

/// A mount as a reader of a prefix sees it through a handle: where the origin holds
/// what it presents, and how the handle names that.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct Mounted {
	pub(super) mount: Mount,
	/// The absolute, origin-side prefix to read: the target, or beneath it for a
	/// reader's prefix beneath the mount point.
	pub interest: Path,
}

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
	pub(super) fn resolve(&self, path: &Path) -> Option<Path> {
		let rest = path.strip_prefix(&self.at)?;
		if self.exact && !rest.is_empty() {
			return None;
		}
		path::reroot(&self.target, &rest).filter(path::sendable)
	}

	/// Where the origin-side absolute `path` shows on the handle, when it is at or
	/// beneath the target and the result fits the wire limits. A route covering the target has
	/// no handle-side name.
	fn name(&self, path: &Path) -> Option<Path> {
		let rest = path.strip_prefix(&self.target)?;
		if self.exact && !rest.is_empty() {
			return None;
		}
		path::reroot(&self.at, &rest).filter(path::sendable)
	}

	/// Whether the origin-side absolute `path` has a handle-side name within the
	/// wire limits, so a reader could ask for it. A route covering the target always does.
	fn names(&self, path: &Path) -> bool {
		path.strip_prefix(&self.target).is_none_or(|rest| {
			if self.exact {
				return rest.is_empty();
			}
			// Both halves are sendable, so only their depth can pass a limit (see `path::sendable`).
			path::wire_depth(&self.at) + path::wire_depth(&rest) <= Path::MAX_PARTS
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
	pub(super) fn translate_head(&self, head: &Path) -> Option<Path> {
		match head.strip_prefix(&self.at) {
			Some(rest) if self.exact && !rest.is_empty() => None,
			Some(rest) => self.target.join(&rest).ok(),
			None => self.at.has_prefix(head).then(|| self.target.clone()),
		}
	}
}

impl OriginScope {
	/// A view that reaches nothing.
	pub(super) fn empty() -> Self {
		Self {
			allowed: Prefixes::new(),
			mounts: Arc::from([]),
			excluded: Arc::from([]),
			withheld: Default::default(),
			exact: Exact::default(),
		}
	}

	/// This view narrowed to the absolute `prefixes`: the paths in both.
	pub(super) fn narrow(&self, prefixes: &Prefixes) -> Option<Self> {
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
	pub(super) fn mount(&self, path: &Path) -> Option<&Mount> {
		self.mounts.iter().find(|mount| path.has_prefix(&mount.at))
	}

	/// Where the absolute `path` resolves on the origin: itself, or its mount
	/// target. `None` when the mount would resolve it past the wire limits.
	pub(super) fn resolve(&self, path: &Path) -> Option<Path> {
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
	pub(super) fn unserved(&self) -> Arc<[Path]> {
		match self.mounts.is_empty() {
			true => self.excluded.clone(),
			false => self.withheld().cloned().collect(),
		}
	}

	/// Whether this view may publish at the absolute `prefix`: nothing is published in a
	/// [withheld](Self::withheld) subtree, nor at a hidden path beneath an
	/// [`exclude_hidden`](Producer::exclude_hidden) prefix, nor where it covers none of the
	/// exact paths.
	pub(super) fn publishes(&self, prefix: &Path) -> bool {
		!self.withheld().any(|withheld| prefix.has_prefix(withheld))
			&& !self.withheld.covers(prefix)
			&& self.exact.reaches(prefix)
	}

	/// Whether this view reaches the absolute `path`: an exact path itself, never what lies
	/// beneath it or beneath an exact mount's point.
	pub(super) fn permits(&self, path: &Path) -> bool {
		self.allowed.matches(path.as_str())
			&& !self.excluded.iter().any(|excluded| path.has_prefix(excluded))
			&& self.exact.admits(path)
			&& self.mount(path).is_none_or(|mount| !mount.exact || *path == mount.at)
	}

	/// The excluded subtrees a cursor must not present, in the space it reads: the
	/// origin's own, or `mount`'s target. `None` when an exclusion covers the whole mount.
	pub(super) fn holes(&self, mount: Option<&Mount>) -> Option<Vec<Path>> {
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
	pub(super) fn through(&self, mount: &Mount) -> Option<Through> {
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
	pub(super) fn relative(&self, root: &Path) -> Prefixes {
		self.allowed.rebase(root.as_str())
	}
}

impl Default for OriginScope {
	fn default() -> Self {
		Self {
			allowed: Prefixes::all(),
			mounts: Arc::from([]),
			excluded: Arc::from([]),
			withheld: Default::default(),
			exact: Exact::default(),
		}
	}
}

/// The root and view a handle rooted at `base` with `scope` narrows to, as
/// [`Producer::scope_exact`] and [`Consumer::scope_exact`] describe.
pub(super) fn scope_exact(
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
		if path.parts().count() > Path::MAX_PARTS {
			return Err(BoundsExceeded.into());
		}
		// Each half may be nameable where the two together are not.
		nameable(&path)?;
		absolute.push(path);
	}
	let scope = (scope.narrow_exact(&absolute)?).ok_or(Error::Stream(crate::StreamError::Unauthorized))?;
	Ok((root, scope))
}

/// Where a cursor listing `allowed` hangs: each member as a path. A member too long for a
/// path, or one no session can ask about, covers none and asks for nothing.
pub(super) fn heads(allowed: &Prefixes) -> Vec<Path> {
	allowed.iter().filter_map(path::member).collect()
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
	pub(super) include: bool,
	/// Measure visibility from the request prefix instead of authorization heads.
	pub(super) from: Option<Path>,
}

impl Hidden {
	/// Whether a cursor hanging at `heads` reports a route at or beneath `prefix`. A hidden
	/// segment hides everything beneath it.
	fn reaches(&self, heads: &[Path], prefix: &Path) -> bool {
		self.include || !hides(self.from.as_ref().map(std::slice::from_ref).unwrap_or(heads), prefix)
	}

	/// This rule for a cursor reading through `mount`, whose heads sit on the target.
	pub(super) fn translate(&self, mount: &Mount) -> Self {
		Self {
			include: self.include,
			from: self.from.as_ref().and_then(|head| mount.translate_head(head)),
		}
	}
}

/// Whether a segment of `prefix` below the head it sits under starts with `.`.
/// A route at or above a head has nothing below it, so it never hides.
pub(super) fn hides(heads: &[Path], prefix: &Path) -> bool {
	heads
		.iter()
		.any(|head| prefix.strip_prefix(head).is_some_and(|below| below.is_hidden()))
}
