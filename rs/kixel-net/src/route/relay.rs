//! The route rule every lite-07 session runs, as one node's state machine.
//!
//! A route leads to a forwarding node that announces claims, never to a publisher: an
//! endpoint's claims belong to the relay it connects to, which announces them under its
//! own [`NodeName`] and revision. A node offers a route to itself once it has announced a
//! claim, and from then on until it restarts. A route carries its path, drain, priority,
//! and cost. A node never uses one whose path names its relay, sends none back over the
//! session it learned it on or to a neighbour already on its path, and never sends one
//! learned over a marked link to another marked link. It ranks routes by drain, then the
//! lowest priority on the path, then the summed cost, each link adding at least 1, so
//! extending a route never improves it. Among equal ranks it takes one with no marked link
//! on its path, which it may send to more neighbours, and then stays on its next hop. A
//! claim a node takes over a marked link, or one told it marked across a scoped grant, it
//! announces under its marked Node ID, the same relay with the Marked bit set,
//! whose route is marked from the start: the mark then keeps the claim off every other
//! marked link, while each copy of a node's claims stays whole. The marked Node ID holds
//! no session, so it files no session floor, and a path names it only as its first hop,
//! followed by the node itself; that hop counts toward [`MAX_HOPS`] like any other.
//!
//! A closed session is named once per neighbour in a fixed-size [`Msg::Dead`], which ends
//! every route its sender offered through it until the sender offers it again or ends
//! it. A node names its own session only if none it numbered lower to the same relay is
//! live when it closes; one that closes while such a session lives is never named, and
//! its routes go as any route change does, so no name covers a live session. Per pair of relays a node keeps the
//! highest session it knows closed (the session floor), and refuses any path naming that
//! pair at or below it: a Relay ID names one run of a relay, whose sessions it numbers in
//! order, and a restarted relay is a new one. A floor only refuses stale routes sooner, so a node
//! keeps every floor of a pair a heard route joins and, of the rest, those heard routes
//! stopped joining last, while they number no more than those pairs: the table is bounded
//! by the heard routes. GOAWAY is about one session, never the node that sent it: what
//! this node learned over that session ranks as draining, and is offered on as draining
//! while nothing better remains. A relay shutting down sends it on every session, so every
//! route through that relay drains. A [`Msg::Drain`] from an older relay is checked and
//! ignored. A node advertises once per burst of input,
//! when the caller drains it. There is no hold, no doubt, and no routing timer: the only
//! clock is the reader's debounce from unavailable to offline, which runs from when the
//! reader first showed the claim unavailable. The route exchange between routing nodes
//! never waits on it. An endpoint or scoped neighbour is told what the reader shows, so
//! it hears a lost claim withdrawn only when the debounce runs out, and a domain past a
//! scoped grant, which showed the claim unavailable from the start, lets it go then too
//! rather than a debounce later.
//!
//! The relay that takes a claim from a client is its announcer, so its chain names that relay
//! first and a session replaced by another continues the claim. What the client says of its
//! chain only refuses loops. A claim held from the relay that announced it stands until that
//! relay lets it go (`Holder::announced`). Where a relay is a client of several others,
//! each announces what it gives as its own, so those claims end one by one, where copies a
//! cluster peer gave leave together, as below.
//!
//! A forwarding node's claims are ordered by its revision and certified by floors: a node
//! keeps each neighbour's copy and the newest floor wins, so no stale copy revives a
//! withdrawal. A claims message carries its floor even with nothing changed, and a
//! withdrawal says whether the publisher ended the claim or its announcer lost it. Across
//! a scoped grant only claims travel: the receiver announces each again under its own
//! identity. A claim's chain names each relay it entered or left a routing domain by, the
//! announcer, then each grant's exporter and adopter, and a node takes no claim whose
//! chain, with it appended, names a relay twice or grows past the longest path: that claim
//! left a relay's domain and came back. Floors order one claimant's claims, not the copies
//! two grants announced again under two claimants, so a node that hears a claim's publisher
//! ended it holds back every copy of it standing then (the same announcer, first in the
//! chain, from the same prefix, at no newer epoch, at whatever path it is presented)
//! until each copy's own end arrives: no copy shows a moment between the two ends. The
//! copies presented below their own prefix are indexed by claim (`Copies`), so an end
//! finds them without walking the claims beneath its path. Where
//! the claimant that ended it still files the same claim deeper, the end spares the copies
//! at that filing's epoch there and below: that filing stands.
//!
//! Each neighbour asks for a set of prefixes edited in place, as under the path rule: a
//! routing neighbour forwards for the whole domain, so it asks for the whole tree, and
//! an endpoint or scoped neighbour is told what this node's reader shows per broadcast
//! within what it asks, a broader claim presented at the prefix it asks for. At that prefix
//! it is the claim a request there takes, wherever its tier is filed; inside it, the claim
//! filed at each path. That is the closest claim while one is reachable, and the claim
//! marked unavailable, never withdrawn, while none is and while a lost claim waits out the
//! debounce. A scoped neighbour that took the claim announces it again unavailable, so its
//! domain sees the claim stay; a run it is first told unavailable, which nothing can serve,
//! it takes only once told it available.
//!
//! What such a neighbour is told costs what it is newly told. The claims covering a prefix rank
//! alike at every prefix below the nearest of them, so each neighbour is shown one resolution per
//! Identity and nearest claim (`Stands`), shared by all its prefixes there, and a change that
//! leaves that resolution as it was visits none of them. A burst of messages is resolved once,
//! when it is next shown ([`Router::drain`]). An edit costs what it carries: the claims it asks
//! for wait (`Backlog`) and are told in order, a bounded step at a time, as the neighbour reads,
//! with a later edit behind them. What changes meanwhile is told at once.
//!
//! A request resolves against one tier of the claims covering its path: each claim the
//! reader shows at the path and above, lowered to it, those of the best precedence. Lowered,
//! a claim's Above counts from the path, so the claims over the longest prefix lead
//! wherever each is filed, a claim exactly at the path ahead of every broader one, and of
//! those only the newest epoch may serve, reachable or not; a route's rank chooses among
//! those alone, as the draft's Resolution and `model::origin` rank them. The request
//! follows the tier's closest claim, at its claimant too, and fails closed while none of
//! the tier is available. It leaves toward another node only through a neighbour whose own
//! copy of that node's claims holds the claim: a route can arrive before the claims behind
//! it, and a neighbour refuses a request for a claim it has not heard. While none does,
//! and the node still routes to that node and knows the claim available, the request
//! waits: the node shows the claim available, so it never answers it unroutable.
//!
//! A claim's revision is its claimant's, so a relay between them can't say on it that the
//! claim has no way from here alone. It says so beside it ([`Msg::Reach`]), to each
//! neighbour that takes that ([`Port::reach`]), whenever a request of that neighbour would
//! leave the route it was offered or go nowhere (`reach.rs`): the neighbour then asks
//! another. One that doesn't take it is refused at once instead. A route
//! whose cost a link would carry past the metric is never used, and a claim's cost
//! saturates there.
//!
//! The rule is the pick of a bake-off (moq-dev/moq#8880). A Relay ID names one run, and
//! the heard routes bound the floors. `tests/failures.rs` runs every failure on every
//! shape of mesh, `tests/multicast_search.rs` searches every delivery order on small meshes, and
//! `tests/multicast_cost.rs` sweeps what one event costs.

use std::{
	cmp::Reverse,
	collections::{BTreeMap, BTreeSet, VecDeque},
	fmt,
	ops::Bound,
	sync::Arc,
	time::Duration,
};

use kio::clock::Instant;

use crate::{Path, few::Few};

use super::prefix::{ancestors, below, heads, reshaped, within_any, within_set};
use super::reader::Reader;
use super::{Error, Event, Id, Item, Key, MAX_COST, MAX_HOPS, Metric, Rev, Shown};

/// How a forwarding node names itself on a path: its Relay ID, which names one run of a
/// relay's process, so a restarted relay is a new node.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct NodeName {
	/// Unique non-zero relay identifier for this run.
	pub relay: Id,
	/// The node's marked identity, which it announces what crossed a marked link under:
	/// the same process, holding no session of its own.
	pub marked: bool,
}

impl NodeName {
	/// The node relay `relay` names itself as.
	pub fn new(relay: Id) -> Self {
		Self { relay, marked: false }
	}
}

/// One node on a route's path, and the session it learned the route on. The forwarding
/// node a route leads to names itself with session 0.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct Hop {
	/// Forwarding node at this hop.
	pub node: NodeName,
	/// Session number on which `node` learned the route (`0` at the origin).
	pub session: u64,
}

/// A route's rank, lower first: draining, then the lowest priority, then the cost.
pub type Rank = (bool, Reverse<i8>, Metric);

/// How claims of one precedence order, as [`claim_order`] keys them.
pub type ClaimOrder = (Rank, bool, usize, NodeName);

/// What a route says.
#[derive(Clone, Debug, PartialEq, Eq)]
#[cfg_attr(test, derive(Hash))]
pub struct Offer {
	/// Every node it crossed, the forwarding node it leads to first and the sender last.
	pub path: Arc<[Hop]>,
	/// It crosses a draining session: it ranks below every route that avoids one.
	pub draining: bool,
	/// The lowest link priority on its path.
	pub priority: i8,
	/// The summed link costs, each at least 1.
	pub cost: Metric,
	/// A marked link is on its path, so it is never sent over another.
	pub marked: bool,
	/// Sum of link minimum RTTs in milliseconds, unknown if any link did not report.
	pub min_rtt: Option<u64>,
}

fn rtt(one: Option<u64>, other: Option<u64>) -> Option<u64> {
	Some(one?.saturating_add(other?).min(MAX_COST))
}

impl Offer {
	/// Physical links in a received route. The receiver is implicit and a marked alias adds no link.
	pub fn hops(&self) -> u8 {
		if self.cost == 0 {
			return 0;
		}
		let alias = self.path.first().is_some_and(|hop| hop.node.marked);
		u8::try_from(self.path.len().saturating_sub(usize::from(alias))).unwrap_or(u8::MAX)
	}

	/// Preference rank of this route offer (lower compares better).
	pub fn rank(&self) -> Rank {
		(self.draining, Reverse(self.priority), self.cost)
	}

	/// The route node `me` offers to its own identity `origin`, itself or its marked one,
	/// over a link it marked when `upstream`. The marked identity's route leads through
	/// `me`, as if learned on a marked link, so it is never sent over another.
	pub fn own(me: NodeName, origin: NodeName, upstream: bool) -> Option<Self> {
		let hop = Hop { node: me, session: 0 };
		let path: Arc<[Hop]> = match origin.marked {
			true => Arc::new([
				Hop {
					node: origin,
					session: 0,
				},
				hop,
			]),
			false => Arc::new([hop]),
		};
		let own = Self {
			path,
			draining: false,
			priority: i8::MAX,
			cost: 0,
			marked: origin.marked,
			min_rtt: Some(0),
		};
		(!(own.marked && upstream)).then_some(own)
	}

	/// This route, as node `me` holds it over its session `session`, sent on to routing
	/// neighbour `to` over a link `me` marked when `upstream`: never to a relay already on
	/// its path, or from one marked link to another.
	pub fn onward(&self, me: NodeName, session: u64, to: NodeName, upstream: bool) -> Option<Self> {
		if names(&self.path, to.relay) || (self.marked && upstream) {
			return None;
		}
		let path: Arc<[Hop]> = self.path.iter().copied().chain([Hop { node: me, session }]).collect();
		Some(Self { path, ..self.clone() })
	}

	/// Whether its path has this node.
	pub fn visits(&self, node: NodeName) -> bool {
		self.path.iter().any(|hop| hop.node == node)
	}
}

/// Everything a node holds that decides whether it uses a route a neighbour offers, and
/// how it ranks it.
pub struct Here<'a> {
	/// Per pair of relays, the highest session known closed.
	pub closed: &'a BTreeMap<(Id, Id), u64>,
	/// Closed sessions a live heard route still names.
	pub dead: &'a BTreeMap<Hop, NodeName>,
	/// Nodes whose every route ranks as draining. The router names none, since a GOAWAY
	/// demotes only its own session.
	pub draining: &'a BTreeSet<NodeName>,
}

impl Here<'_> {
	/// `offer`, heard on `port` from a neighbour that sent GOAWAY or is stale when `draining`, as it
	/// stands here: priced and ranked over the link. `None` for one this node never uses:
	/// at the longest path, through a session known closed, or past the metric.
	pub fn arrive(&self, port: &Port, draining: bool, offer: &Offer) -> Option<Offer> {
		let floored = pairs(&offer.path).any(|(pair, at)| self.closed.get(&pair).is_some_and(|highest| at <= *highest));
		if offer.path.len() >= MAX_HOPS || floored || offer.path.iter().any(|hop| self.dead.contains_key(hop)) {
			return None;
		}
		Some(Offer {
			path: offer.path.clone(),
			draining: offer.draining || draining || offer.path.iter().any(|hop| self.draining.contains(&hop.node)),
			priority: offer.priority.min(port.priority),
			// A route no link could extend is past every other, so it is never used.
			cost: offer.cost.checked_add(port.cost)?,
			min_rtt: rtt(offer.min_rtt, port.min_rtt),
			marked: offer.marked || port.upstream,
		})
	}
}

/// How a candidate route orders, lower first: rank, then one with no marked link on its
/// path, which more neighbours may be sent, the next hop in use (`current`), the shorter
/// path, the neighbour's Node ID, and its session.
pub fn order<N: Key>(best: &Best<N>, current: Option<N>) -> Order<N> {
	let (draining, priority, cost) = best.offer.rank();
	(
		draining,
		priority,
		cost,
		best.offer.marked,
		current != Some(best.via),
		best.offer.path.len(),
		best.offer.path.last().expect("a heard route names its sender").node,
		best.via,
	)
}

/// The Node ID a node announces what it took over a marked link under.
fn marked_id(me: NodeName) -> NodeName {
	NodeName { marked: true, ..me }
}

/// Whether `path` crosses `relay`, either of its identities.
fn names(path: &[Hop], relay: Id) -> bool {
	path.iter().any(|hop| hop.node.relay == relay)
}

/// Whether a path names a marked identity only as the node it leads to, and then next
/// the node itself, unmarked, as its route begins: the identity holds no session.
fn marked_well(path: &[Hop]) -> bool {
	let rest = match path {
		[first, second, rest @ ..] if first.node.marked => {
			let own = Hop {
				node: NodeName {
					marked: false,
					..first.node
				},
				session: 0,
			};
			if *second != own {
				return false;
			}
			rest
		}
		[first, ..] if first.node.marked => return false,
		[_, rest @ ..] => rest,
		[] => path,
	};
	!rest.iter().any(|hop| hop.node.marked)
}

/// The pairs of relays a path joins, each with its session's number: the node that learned
/// the route over a session, the node at its far end, and the first node's number for it.
fn pairs(path: &[Hop]) -> impl Iterator<Item = ((Id, Id), u64)> + '_ {
	path.windows(2).map(|pair| floor_of(pair[1], pair[0].node))
}

/// The pair of relays `hop`'s session joins, as the floor files it, and the session's
/// number.
pub fn floor_of(hop: Hop, far: NodeName) -> ((Id, Id), u64) {
	((hop.node.relay, far.relay), hop.session)
}

/// Every hop of `node`, whatever its session.
fn hops_of(node: NodeName) -> std::ops::RangeInclusive<Hop> {
	Hop { node, session: 0 }..=Hop {
		node,
		session: u64::MAX,
	}
}

/// A claim as a forwarding node announces it.
#[derive(Clone, Debug, PartialEq, Eq)]
#[cfg_attr(test, derive(Hash))]
pub struct Claim<A> {
	/// What the publisher says of it, such as its Epoch.
	pub item: A,
	/// From the announcing node to the publisher: 0 for its own endpoint.
	pub cost: Metric,
	/// Physical links to the publisher, unknown through a legacy peer.
	pub hops: Option<u8>,
	/// Sum of link minimum RTTs in milliseconds, unknown if any link did not report.
	pub min_rtt: Option<u64>,
	/// The lowest link priority between the two.
	pub priority: i8,
	/// The way to the publisher crosses a draining session.
	pub draining: bool,
	/// No way to the publisher reaches it from the node that told it, which keeps it, as
	/// its reader shows it, while the claim may return. Set only on a claim told to an
	/// endpoint or scoped neighbour, and on one a scoped neighbour's adopter announces.
	pub unavailable: bool,
	/// Each relay it entered or left a routing domain by, the first first: the one that
	/// announced it, then each grant's exporter and adopter, a relay that is both named once.
	/// The relay that took it from a client counts as its announcer, ahead of what the client
	/// named.
	pub chain: Vec<Id>,
	/// It crossed a marked link on its way to the node that told it, so it is never told
	/// over another, as a marked route is never sent: set where a node takes a claim over a
	/// marked link, and kept wherever the claim travels from there.
	pub marked: bool,
}

impl<A: Item> Claim<A> {
	fn rank(&self) -> Rank {
		(self.draining, Reverse(self.priority), self.cost)
	}

	/// Return a copy of this claim presented `by` segments below its own prefix.
	pub fn lowered(&self, by: u64) -> Self {
		Self {
			item: self.item.lowered(by),
			..self.clone()
		}
	}

	/// The rank and mark of this claim, announced by another node of this node's routing
	/// domain, joined with `route`, this node's route to that node.
	fn joined(&self, route: &Offer) -> (Rank, bool) {
		let (draining, Reverse(priority), cost) = route.rank();
		let rank = (
			draining || self.draining,
			Reverse(priority.min(self.priority)),
			cost.saturating_add(self.cost).min(MAX_COST),
		);
		(rank, self.marked || route.marked)
	}

	/// This claim, announced by another node of this node's routing domain, as it stands
	/// here over `route`, this node's route to that node.
	pub fn over(&self, route: &Offer) -> Self {
		self.over_path(route, self.hops, self.min_rtt)
	}

	fn over_path(&self, route: &Offer, hops: Option<u8>, min_rtt: Option<u64>) -> Self {
		let ((draining, Reverse(priority), cost), marked) = self.joined(route);
		Self {
			draining,
			priority,
			cost,
			hops: hops.map(|count| count.saturating_add(route.hops())),
			min_rtt: rtt(min_rtt, route.min_rtt),
			marked,
			..self.clone()
		}
	}

	/// This claim, as it stands at relay `me`, told across a grant over a link `me` marked
	/// when `upstream`: the chain names `me` as the claim leaves its routing domain, unless
	/// it does not `forward`. `None` where it is told to no one: one that crossed a marked
	/// link goes over no other, and one that would reach the longest path goes nowhere.
	pub fn exported(&self, me: Id, forwards: bool, upstream: bool) -> Option<Self> {
		if (upstream && self.marked) || !self.fits(me, forwards) {
			return None;
		}
		let mut claim = self.clone();
		stamp(&mut claim.chain, me, forwards);
		Some(claim)
	}

	/// Whether this claim's chain, stamped as it leaves relay `me`, stays short of the
	/// longest path.
	fn fits(&self, me: Id, forwards: bool) -> bool {
		let stamped = forwards && self.chain.last() != Some(&me);
		self.chain.len() + usize::from(stamped) < MAX_HOPS
	}

	// Only in-process filings are free. A network link counts even at zero milliseconds.
	fn can_cross(&self, port: &Port) -> bool {
		port.cost == 0 || self.hops.is_none_or(|count| usize::from(count) < MAX_HOPS)
	}

	/// This claim, given by a neighbour on `port`, as relay `me` takes it: priced over the
	/// link, marked if `port` is, and its chain naming `me` as it enters `me`'s routing
	/// domain. `None` where `me` refuses it: the chain, with `me` appended, names a relay
	/// twice or reaches the longest path.
	pub fn adopted(&self, me: Id, forwards: bool, port: &Port) -> Option<Self> {
		if !takes(&self.chain, me, forwards) || !self.can_cross(port) {
			return None;
		}
		let mut claim = self.clone();
		// Saturating, as `model::origin`'s claim cost does, so a claim's cost never
		// decides whether it can serve.
		claim.cost = claim.cost.saturating_add(port.cost).min(MAX_COST);
		if port.cost != 0 {
			claim.hops = claim.hops.map(|count| count + 1);
			claim.min_rtt = rtt(self.min_rtt, port.min_rtt);
		}
		claim.priority = claim.priority.min(port.priority);
		claim.marked |= port.upstream;
		stamp(&mut claim.chain, me, forwards);
		Some(claim)
	}
}

/// Whether relay `me` takes a claim whose chain is `chain` from a peer it exchanges no
/// routes with. One naming `me`, or any relay twice, left the routing domain of that relay
/// and came back to it, and one `me` would carry to the longest path is never taken, as a
/// route past the metric is never used.
pub fn takes(chain: &[Id], me: Id, forwards: bool) -> bool {
	if chain.len() >= MAX_HOPS - usize::from(forwards) {
		return false;
	}
	// At most 31 relays (`well_built`), so a quadratic scan beats allocating a set.
	(chain.iter().enumerate()).all(|(at, relay)| *relay != me && !chain[..at].contains(relay))
}

/// Name relay `me` at the end of a claim's chain as the claim enters or leaves its routing
/// domain, unless it ends the chain already, as a relay that adopted a claim across one
/// grant and exports it across the next does, or it does not `forward`.
fn stamp(chain: &mut Vec<Id>, me: Id, forwards: bool) {
	if forwards && chain.last() != Some(&me) {
		chain.push(me);
	}
}

/// How claims of one precedence order at a node, lower first: the rank of the claim
/// joined with `route`, the route to its announcer `origin`, or none for the node's own;
/// then one no marked link reached, which more neighbours may be told, as a route is
/// chosen; the fewer relays that took it on its way here; and the claimant. It reads only
/// the route's rank and mark, which `Ways` records, so a route change that moves the
/// closest claim is logged (`Router::relog`).
pub fn claim_order<A: Item>(claim: &Claim<A>, route: Option<&Offer>, origin: NodeName) -> ClaimOrder {
	let (rank, marked) = match route {
		Some(route) => claim.joined(route),
		None => (claim.rank(), claim.marked),
	};
	// Counted as the relays that took the claim on its way here: this node's own claim
	// names it already, and another's lacks the step from here to its announcer.
	let taken = claim.chain.len() + usize::from(route.is_some());
	(rank, marked, taken, origin)
}

/// Which claims of one Identity at one path may serve it, lower first: the one closest to
/// its own path, then the newest epoch. A route's rank chooses only among claims that tie
/// here, so an older run never stands in for a newer one that lost its route.
pub fn precedence<A: Item>(item: &A) -> Precedence {
	(item.above(), Reverse(item.epoch()))
}

/// What a claim of one Identity leads its rank with ([`precedence`]): lower first.
pub type Precedence = (u64, Reverse<u64>);

/// The [`precedence`] of a claim filed `by` segments above the path a request names, as
/// it stands there: its Above counts from that path, so the claims of one prefix tie
/// wherever each is filed and a longer prefix leads.
fn precedence_at<A: Item>(item: &A, by: u64) -> Precedence {
	let (above, epoch) = precedence(item);
	(above.saturating_add(by), epoch)
}

/// The filings of one tier, deepest first, each with the precedence a claim filed there
/// needs to serve ([`Router::tier`]).
type Tier = Vec<(Path, Precedence)>;

/// The announcer of `claim`, which `origin` claims: the first ID its chain names, or
/// `origin`'s relay for a claim that crossed no grant.
fn announcer<A>(claim: &Claim<A>, origin: NodeName) -> Id {
	claim.chain.first().copied().unwrap_or(origin.relay)
}

/// Which claim a copy is of: its [`announcer`], and how far above the broadcast's path
/// the claim sits ([`Item::above`]). One announcer can stand at a path with an exact
/// claim and a broader one presented there, and ending one leaves the other.
type Of = (Id, u64);

/// What `claim`, which `origin` claims, is a copy of.
fn of<A: Item>(claim: &Claim<A>, origin: NodeName) -> Of {
	(announcer(claim, origin), claim.item.above())
}

/// What `claim`, which a neighbour gave, is a copy of: none for one with no chain.
fn given_of<A: Item>(claim: &Claim<A>) -> Option<Of> {
	claim.chain.first().map(|by| (*by, claim.item.above()))
}

/// The copies of an ended claim that stood when its end arrived: past a grant, each was
/// announced again under another claimant, so its end comes later by its own way. Each
/// is held back until its holder ends it; a holder ends its copy before it claims again,
/// as a claimant's floors and a neighbour's stream order them, so a claim announced
/// again is never held back.
#[derive(Clone, Debug, PartialEq, Eq)]
#[cfg_attr(test, derive(Hash))]
struct Ended<N> {
	/// The newest epoch ended.
	epoch: u64,
	/// The claimants whose claim is a copy.
	origins: BTreeSet<NodeName>,
	/// The neighbours whose given claim is a copy.
	peers: BTreeSet<N>,
}

impl<N: Key> Ended<N> {
	fn hold(&mut self, holder: Holder<N>) {
		match holder {
			Holder::Origin(origin) => self.origins.insert(origin),
			Holder::Peer(peer) => self.peers.insert(peer),
		};
	}

	fn release(&mut self, holder: Holder<N>) {
		match holder {
			Holder::Origin(origin) => self.origins.remove(&origin),
			Holder::Peer(peer) => self.peers.remove(&peer),
		};
	}

	fn holds(&self, holder: Holder<N>) -> bool {
		match holder {
			Holder::Origin(origin) => self.origins.contains(&origin),
			Holder::Peer(peer) => self.peers.contains(&peer),
		}
	}
}

/// Who holds a copy of a claim at a node: a claimant it knows through a route, or a
/// neighbour that gave it across a grant.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
#[cfg_attr(test, derive(Hash))]
enum Holder<N> {
	Origin(NodeName),
	Peer(N),
}

impl<N> Holder<N> {
	/// What `claim`, which it holds, is a copy of.
	fn of<A: Item>(self, claim: &Claim<A>) -> Option<Of> {
		match self {
			Self::Origin(origin) => Some(of(claim, origin)),
			Self::Peer(_) => given_of(claim),
		}
	}

	/// Whether `claim`, which it holds, comes from the relay its chain names first, the
	/// announcer: as that relay's own, or as a neighbour gave it to announce here, at relay
	/// `me`. Only the holder ends it, so no end of a copy holds it back.
	fn announced<A>(self, claim: &Claim<A>, me: Id) -> bool {
		let relay = match self {
			Self::Origin(origin) => origin.relay,
			Self::Peer(_) => me,
		};
		claim.chain.first() == Some(&relay)
	}
}

/// The claim presented at a path: its Identity, announcer, and own prefix.
type Presented<I> = (I, Id, Path);

/// The claim that a copy of `of` at `broadcast` presents there, where that lies below the
/// claim's own prefix. None for a claim exactly at its path, found there by the path alone,
/// or one further Above than the path is deep, which is a copy of nothing.
fn presented<I: Clone>((path, identity): &Broadcast<I>, (announcer, above): Of) -> Option<Presented<I>> {
	if above == 0 {
		return None;
	}
	let depth = path.parts().count().checked_sub(usize::try_from(above).ok()?)?;
	Some((identity.clone(), announcer, path.head(depth)?))
}

/// The live copies presented below the prefix of the claim they are of, by that claim and
/// then by path. A copy held back ([`Ended`]) is not here, nor one held from the claim's
/// announcer ([`Holder::announced`]). So an end finds each one it closes, and each it spares
/// because whoever ended the claim still files it there ([`Router::withdraw`]).
#[derive(Clone, Debug, PartialEq, Eq)]
#[cfg_attr(test, derive(Hash))]
struct Copies<N, I>(BTreeMap<Presented<I>, BTreeMap<Path, BTreeSet<Holder<N>>>>);

impl<N: Key, I: Ord + Clone> Copies<N, I> {
	fn insert(&mut self, broadcast: &Broadcast<I>, of: Of, holder: Holder<N>) {
		if let Some(claim) = presented(broadcast, of) {
			let paths = self.0.entry(claim).or_default();
			paths.entry(broadcast.0.clone()).or_default().insert(holder);
		}
	}

	fn remove(&mut self, broadcast: &Broadcast<I>, of: Of, holder: Holder<N>) {
		let Some(claim) = presented(broadcast, of) else {
			return;
		};
		let Some(paths) = self.0.get_mut(&claim) else {
			return;
		};
		if let Some(holders) = paths.get_mut(&broadcast.0) {
			holders.remove(&holder);
			if holders.is_empty() {
				paths.remove(&broadcast.0);
			}
		}
		if paths.is_empty() {
			self.0.remove(&claim);
		}
	}
}

/// The claims one message lost: at each broadcast, what the claim was a copy of and its
/// epoch, and the ones presented below their prefix by claim, as [`Copies`] files them.
struct Lost<I> {
	at: BTreeMap<Broadcast<I>, (Of, u64)>,
	copies: BTreeMap<Presented<I>, BTreeSet<Path>>,
}

impl<I: Ord + Clone> Lost<I> {
	fn new(lost: Vec<(Broadcast<I>, Of, u64)>) -> Self {
		let mut copies: BTreeMap<_, BTreeSet<Path>> = BTreeMap::new();
		for (broadcast, of, _) in &lost {
			if let Some(claim) = presented(broadcast, *of) {
				copies.entry(claim).or_default().insert(broadcast.0.clone());
			}
		}
		let at = lost
			.into_iter()
			.map(|(broadcast, of, epoch)| (broadcast, (of, epoch)))
			.collect();
		Self { at, copies }
	}
}

/// A broadcast: a path, and the Identity a claim there serves.
pub type Broadcast<I> = (Path, I);

/// Claims by broadcast.
pub type Claims<I, A> = BTreeMap<Broadcast<I>, Claim<A>>;

/// A change to one claim.
#[derive(Clone, Debug, PartialEq, Eq)]
#[cfg_attr(test, derive(Hash))]
pub enum Change<A> {
	/// The claim is live with these attributes.
	Live(Claim<A>),
	/// The publisher withdrew it.
	Ended,
	/// Its announcer lost it without the publisher saying so, as when a session closes.
	Lost,
}

/// An edit of the prefixes a node asks a neighbour for: the live ones it removes, then the
/// ones it adds.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
#[cfg_attr(test, derive(Hash))]
pub struct Edit {
	/// Prefixes to stop watching.
	pub remove: Vec<Path>,
	/// Prefixes to start watching.
	pub add: Vec<Path>,
}

impl Edit {
	/// Validate against the unchanged prefixes by lookup, in either direction. A refused
	/// edit leaves the entire set intact, including any earlier edits still awaiting OK.
	fn apply(&self, asks: &mut BTreeSet<Path>, routing: bool) -> Result<(), Error> {
		let mut removing: BTreeSet<&str> = BTreeSet::new();
		for prefix in &self.remove {
			if !asks.contains(prefix) || !removing.insert(prefix.as_str()) {
				return Err(Error::UnknownPrefix);
			}
		}
		let held = |prefix: &str| asks.contains(prefix) && !removing.contains(prefix);
		let mut adding: BTreeSet<Path> = BTreeSet::new();
		for prefix in &self.add {
			let above = heads(prefix).any(|head| held(head) || adding.contains(head));
			let below = within_set(asks, prefix).any(|below| !removing.contains(below.as_str()))
				|| within_set(&adding, prefix).next().is_some();
			if above || below {
				return Err(Error::Nested);
			}
			adding.insert(prefix.clone());
		}
		let count = asks.len() - removing.len() + adding.len();
		if routing && count != 0 && !(count == 1 && (held("") || adding.contains(""))) {
			return Err(Error::Partial);
		}
		for prefix in &self.remove {
			asks.remove(prefix);
		}
		asks.extend(adding);
		Ok(())
	}
}

/// Whether the node that told a claim has a way for a request that follows it there, and
/// which. It says nothing of the claim itself, which other nodes may still reach.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, PartialOrd, Ord)]
#[cfg_attr(test, derive(Hash))]
pub enum Reach {
	/// By the route that it offers, as every claim starts out.
	#[default]
	Open,
	/// By another neighbour, whose own way is [`Reach::Open`], since the route that it offers
	/// has none.
	Detour,
	/// None that the receiver may use.
	Shut,
}

/// A message on the announce stream, either way.
#[derive(Clone, Debug, PartialEq, Eq)]
#[cfg_attr(test, derive(Hash))]
pub enum Msg<I, A> {
	/// A route to forwarding node `origin`, or its end.
	Route {
		/// Forwarding node the route leads to.
		origin: NodeName,
		/// New route offer, or `None` to withdraw it.
		offer: Option<Offer>,
	},
	/// Changes to `origin`'s claims, complete as of its revision `floor`.
	Claims {
		/// Forwarding node owning these claims.
		origin: NodeName,
		/// Claim updates in this batch.
		changes: Vec<(Broadcast<I>, Change<A>)>,
		/// Revision floor certified by this batch. Only path observations can change at the same floor.
		floor: Rev,
	},
	/// Whether the sender has a way to `origin`'s claim of `broadcast` for the receiver, which
	/// holds it from the sender. That stands until the sender says otherwise, and goes with its
	/// copy of the claim. Only for a receiver whose [`Port::reach`] says that it takes this.
	Reach {
		/// Forwarding node owning the claim.
		origin: NodeName,
		/// The claim.
		broadcast: Broadcast<I>,
		/// How a request for it leaves the sender.
		reach: Reach,
	},
	/// The session `hop` names closed, which ends every route its sender offered through
	/// it. `far` is the node at its other end.
	Dead {
		/// Closed hop (node and session number).
		hop: Hop,
		/// Peer node at the far end of the closed session.
		far: NodeName,
	},
	/// `node` sent GOAWAY, as only an older relay says. The router checks it, ignores it,
	/// and never sends it.
	Drain {
		/// Draining node.
		node: NodeName,
	},
	/// Claims with no route: an endpoint's own, or the closest claims across a scoped grant.
	Announce {
		/// Announced claim changes.
		changes: Vec<(Broadcast<I>, Change<A>)>,
	},
	/// ANNOUNCE_REQUEST: an edit of what the sender asks for.
	Ask(Edit),
	/// The sender's oldest unanswered edit takes effect here, for both sides.
	Edited,
	/// The sender sent the initial set of `prefix`, which the receiver added.
	Synced(Path),
}

/// A message [`Router::queued`] has for a neighbour, with what a sender that coalesces
/// it needs to know of the state the messages queued ahead of it leave the neighbour in.
#[derive(Clone, Debug)]
#[cfg_attr(test, derive(Hash, PartialEq, Eq))]
pub(super) struct Queued<I, A> {
	pub msg: Msg<I, A>,
	/// Whether the neighbour held each change's claim before it, for a [`Msg::Claims`]
	/// or [`Msg::Announce`], or the route before it, for a [`Msg::Route`].
	pub existed: Held,
	/// What both sides drop at this edit.
	pub clear: Clear,
}

#[derive(Clone, Debug)]
#[cfg_attr(test, derive(Hash, PartialEq, Eq))]
pub(super) enum Clear {
	None,
	Routes,
	Prefixes(Vec<Path>),
}

impl<I, A> Queued<I, A> {
	fn new(msg: Msg<I, A>) -> Self {
		Self {
			msg,
			existed: Held::Uniform(false),
			clear: Clear::None,
		}
	}
}

/// Keep single edits and fresh snapshots inline. All neighbours getting the
/// same revision share its per-claim flags.
#[derive(Clone, Debug)]
#[cfg_attr(test, derive(Hash, PartialEq, Eq))]
pub(super) enum Held {
	Uniform(bool),
	Each(Arc<[bool]>),
	/// The neighbour holds none, but held each until an edit dropped it. If its publisher
	/// ends it, both the claim and its end go out, however they coalesce: nothing else says
	/// that it ended rather than being lost.
	Dropped,
}

impl Held {
	pub fn at(&self, index: usize) -> bool {
		match self {
			Self::Uniform(held) => *held,
			Self::Each(flags) => flags[index],
			Self::Dropped => false,
		}
	}
}

/// What a neighbour is to this node.
#[derive(Clone, Debug, PartialEq, Eq)]
#[cfg_attr(test, derive(Hash))]
pub enum Role {
	/// A forwarding node trusted with the whole tree, named so: routes are exchanged.
	Routing(NodeName),
	/// A forwarding node across a scoped grant covering these prefixes: claims are
	/// exchanged, with a chain, and it may give claims only within them.
	Scoped(Vec<Path>),
	/// A node that never forwards: its claims are this node's own.
	Endpoint,
}

/// One side's configuration of a link.
#[derive(Clone, Debug)]
#[cfg_attr(test, derive(Hash, PartialEq, Eq))]
pub struct Port {
	/// Strictly positive to a forwarding node, so extending a route never leaves it as
	/// cheap.
	pub cost: Metric,
	/// The application's local priority for the link: a path ranks by the lowest on it,
	/// higher first, before cost.
	pub priority: i8,
	/// The one mark: a route learned here is never sent to another marked neighbour.
	pub upstream: bool,
	/// The link enters the origin here, from a client or an in-process producer rather than
	/// a cluster peer or upstream: what it gives this node is what a `view_local`
	/// neighbour is told.
	pub local: bool,
	/// It reads the origin's local view: told only this node's own claims that a `local`
	/// neighbour gave it, never another node's.
	pub view_local: bool,
	/// The other end can be told that a claim it holds has no way from here: on the claim
	/// itself, or by a [`Msg::Reach`] if routes are exchanged. One that can't is refused at
	/// once instead.
	pub reach: bool,
	/// Neighbour role on this link.
	pub role: Role,
	/// Minimum RTT of this link in milliseconds.
	pub min_rtt: Option<u64>,
}

impl Port {
	/// Whether what the neighbour gives entered here from a client: over its own session, or
	/// filed by the origin for a session that exchanges no claims or an in-process producer.
	fn client(&self) -> bool {
		self.local && !matches!(self.role, Role::Routing(_))
	}
}

/// Where a request for a broadcast goes next.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[non_exhaustive]
pub enum Next<N> {
	/// Toward the forwarding node the request names.
	Via(N),
	/// To the endpoint or scoped neighbour whose claim this node announces.
	Local(N),
}

/// Claims by Identity, each with where it is filed and its claimant.
type Covering<'a, I, A> = BTreeMap<I, Vec<(Path, NodeName, &'a Claim<A>)>>;

/// The most claims one request naming no Identity chooses among: well above how many ends
/// serve one path at once.
const MAX_ANYCAST: usize = 1024;

/// The hop delay the bake-off simulated: one round of deliveries.
pub const HOP: Duration = Duration::from_millis(25);

/// How long a reader shows a claim unavailable before offline: the longest path a route
/// may take, times a hop's delay, since a reroute settles within that.
pub const fn debounce(hop: Duration) -> Duration {
	hop.saturating_mul(MAX_HOPS as u32)
}

#[derive(Clone, Debug)]
#[cfg_attr(test, derive(Hash, PartialEq, Eq))]
struct Peer<I, A> {
	port: Port,
	/// How this node numbers the session in the hops of the routes it learns there.
	session: u64,
	/// The local transport session shared by independent streams. This stays
	/// separate from the sequence number carried on routing hops.
	tag: Option<u64>,
	/// It sent GOAWAY.
	draining: bool,
	/// Its transport reports it stale, until it is live again.
	stale: bool,
	/// This node is leaving the session: every route over it, either way, ranks as draining.
	/// Lasts, unlike `stale`, which the neighbour being heard again clears.
	leaving: bool,
	/// Its first marker arrived: what it sends now answers what this node asked.
	answering: bool,
	/// What it answers of what this node asked it for, each with whether its initial set
	/// arrived.
	asked: BTreeMap<Path, bool>,
	/// The edits of that set it has yet to answer, oldest first.
	asking: VecDeque<Edit>,
	/// What this node asks for after every queued edit, for validating the next one.
	projected: BTreeSet<Path>,
	/// What it asks this node for, none inside another.
	asks: BTreeSet<Path>,
	/// The forwarding nodes it offers a route to.
	offers: BTreeSet<NodeName>,
	/// What it was offered of each forwarding node: `None` once a closed session this node
	/// named ended the route, until its next offer or explicit end.
	sent: BTreeMap<NodeName, Option<Offer>>,
	/// Claims it gave this node, as an endpoint or across a grant.
	given: BTreeMap<Path, BTreeMap<I, Claim<A>>>,
	/// Claims this node announced to it, by path, as an endpoint or across a grant.
	told: BTreeMap<Path, Few<I, Told<A>>>,
	/// How many of them are broader than the prefix they are told at: held once for each such
	/// prefix, however few claims they are ([`Router::presented`]).
	presented: usize,
	/// What it asked for and has yet to be told.
	backlog: Backlog<I>,
	/// Claims it was told until an edit in effect dropped them at both sides, though it asks
	/// for them still, that [`Router::fill`] has yet to tell it again. One that ends first
	/// ends there too ([`Router::part`]).
	owed: BTreeMap<Broadcast<I>, Claim<A>>,
}

/// What a neighbour that exchanges no routes asked for and has yet to be told. It is worked
/// off as the neighbour reads ([`Router::fill`]), so asking costs nothing beyond the edit.
#[derive(Clone, Debug)]
#[cfg_attr(test, derive(Hash, PartialEq, Eq))]
struct Backlog<I> {
	/// What answers the edits in effect, in order.
	fills: VecDeque<Fill<I>>,
	/// The edits behind them, oldest first: each takes effect once everything before it is
	/// told, so its marker follows the SYNCED of the last.
	edits: VecDeque<(Edit, Moves)>,
	/// What it asks for once every one of `edits` takes effect, while there are any.
	projected: BTreeSet<Path>,
}

impl<I> Default for Backlog<I> {
	fn default() -> Self {
		Self {
			fills: VecDeque::new(),
			edits: VecDeque::new(),
			projected: BTreeSet::new(),
		}
	}
}

impl<I> Backlog<I> {
	fn is_empty(&self) -> bool {
		self.fills.is_empty() && self.edits.is_empty()
	}
}

/// What an edit of a neighbour's prefixes leaves told.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[cfg_attr(test, derive(Hash))]
enum Moves {
	/// Both sides drop what the removed prefixes covered ([`Router::edit`]).
	Afresh,
	/// What both sides of the edit show stays told ([`Router::reshape`]).
	InPlace,
}

/// The claims an edit has a neighbour told or no longer told under one of its prefixes,
/// partway through.
#[derive(Clone, Debug)]
#[cfg_attr(test, derive(Hash, PartialEq, Eq))]
struct Fill<I> {
	prefix: Path,
	/// The prefixes on the other side of the edit: what they read alike stays as it was told.
	other: Arc<BTreeSet<Path>>,
	pass: Pass,
	/// The last broadcast of `pass` visited, by where it is filed.
	after: Option<Broadcast<I>>,
	/// A later edit removed the prefix: nothing more is told of it but its SYNCED.
	retired: bool,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[cfg_attr(test, derive(Hash))]
enum Pass {
	/// End what a removed prefix alone showed.
	Shed,
	/// Tell what is filed at or below an added prefix.
	Inside,
	/// Tell what is filed above an added prefix, then its SYNCED.
	Above,
}

/// What a neighbour was told at one path.
#[derive(Clone, Debug, PartialEq, Eq)]
#[cfg_attr(test, derive(Hash))]
enum Told<A> {
	/// The claim filed there.
	Filed(Claim<A>),
	/// At a prefix it asks for, the claim a request there takes, `by` segments above it or
	/// filed at it: one resolution shared by every such prefix it stands at. `shut` where a
	/// request at this one alone has no way.
	Presented { stand: Arc<Stand<A>>, by: u64, shut: bool },
}

/// The claim a neighbour is shown of an Identity at the prefixes one filing is the nearest to.
#[derive(Clone, Debug, PartialEq, Eq)]
#[cfg_attr(test, derive(Hash))]
struct Stand<A> {
	/// As it stands where it is filed.
	claim: Claim<A>,
	/// Where it is filed: the nearest filing, or one above it.
	from: Path,
}

/// What one resolution shows, `None` for nothing.
type Stood<A> = Option<Arc<Stand<A>>>;

/// What a neighbour is shown at the prefixes it asks for, resolved once per filing nearest
/// above them.
#[derive(Clone, Debug)]
struct Stands<I, A> {
	at: BTreeMap<Path, BTreeMap<I, Stood<A>>>,
	/// Where each Identity is resolved.
	filings: BTreeMap<I, BTreeSet<Path>>,
}

impl<I, A> Default for Stands<I, A> {
	fn default() -> Self {
		Self {
			at: BTreeMap::new(),
			filings: BTreeMap::new(),
		}
	}
}

impl<I: Ord + Clone, A> Stands<I, A> {
	fn get(&self, at: &Path, identity: &I) -> Option<&Stood<A>> {
		self.at.get(at)?.get(identity)
	}

	fn insert(&mut self, at: &Path, identity: &I, stand: Stood<A>) {
		(self.at.entry(at.clone()).or_default()).insert(identity.clone(), stand);
		(self.filings.entry(identity.clone()).or_default()).insert(at.clone());
	}

	fn remove(&mut self, at: &Path, identity: &I) {
		if let Some(stands) = self.at.get_mut(at) {
			stands.remove(identity);
			if stands.is_empty() {
				self.at.remove(at);
			}
		}
		self.unfile(at, identity);
	}

	/// Forget every Identity at `at`.
	fn clear(&mut self, at: &Path) {
		for identity in self.at.remove(at).into_iter().flat_map(BTreeMap::into_keys) {
			self.unfile(at, &identity);
		}
	}

	fn unfile(&mut self, at: &Path, identity: &I) {
		if let Some(filings) = self.filings.get_mut(identity) {
			filings.remove(at);
			if filings.is_empty() {
				self.filings.remove(identity);
			}
		}
	}
}

impl<A: Item> Told<A> {
	fn claim(&self) -> Claim<A> {
		match self {
			Self::Filed(claim) => claim.clone(),
			Self::Presented { stand, by, shut } => {
				let mut claim = stand.claim.lowered(*by);
				claim.unavailable |= shut;
				claim
			}
		}
	}

	/// Whether both say the same to the neighbour.
	fn says(&self, other: &Self) -> bool {
		match (self, other) {
			(Self::Filed(one), Self::Filed(other)) => one == other,
			(
				Self::Presented { stand: one, by, shut },
				Self::Presented {
					stand: other,
					by: at,
					shut: is,
				},
			) if Arc::ptr_eq(one, other) => by == at && shut == is,
			_ => self.claim() == other.claim(),
		}
	}

	/// Whether the claim is broader than the prefix it is told at.
	fn broader(&self) -> bool {
		matches!(self, Self::Presented { by, .. } if *by > 0)
	}

	/// Where the claim it stands for is filed, told at `path`.
	fn from<'a>(&'a self, path: &'a Path) -> &'a Path {
		match self {
			Self::Filed(_) => path,
			Self::Presented { stand, .. } => &stand.from,
		}
	}
}

/// The claim a lost broadcast showed, kept while it waits out the debounce so a
/// neighbour that asks meanwhile is told it as one that asked before is.
#[derive(Clone, Debug, PartialEq, Eq)]
#[cfg_attr(test, derive(Hash))]
struct Gone<N, A> {
	claimant: NodeName,
	claim: Claim<A>,
	/// The neighbour that gave this node's own claim, which is never told it back.
	source: Option<Source<N>>,
}

/// The neighbour behind one of this node's own claims.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
struct Source<N> {
	peer: N,
	/// The session survives in a lost claim even after the watch that supplied it closes.
	tag: Option<u64>,
	/// Its port is [`Port::local`], kept past the session so a claim it left behind is
	/// still known for one that entered here.
	local: bool,
}

/// Drop exactly the paths covered by an edit, including the prefix itself.
fn remove_region<'a, V>(map: &'a mut BTreeMap<Path, V>, prefix: &Path) -> impl Iterator<Item = (Path, V)> + 'a {
	let paths: Vec<_> = map
		.get_key_value(prefix)
		.into_iter()
		.chain(below(map, prefix))
		.map(|(path, _)| path.clone())
		.collect();
	paths.into_iter().filter_map(|path| map.remove_entry(&path))
}

impl<I: Ord + Clone, A> Peer<I, A> {
	fn given(&self, (path, id): &Broadcast<I>) -> Option<&Claim<A>> {
		self.given.get(path)?.get(id)
	}

	fn broadcasts(&self) -> impl Iterator<Item = Broadcast<I>> + '_ {
		self.given
			.iter()
			.flat_map(|(path, claims)| claims.keys().map(move |id| (path.clone(), id.clone())))
	}
}

impl<I, A> Peer<I, A> {
	/// Whether what it gives ranks as draining here: it sent GOAWAY, this node is leaving, or it is stale.
	fn demoted(&self) -> bool {
		self.draining || self.stale || self.leaving
	}

	fn routing(&self) -> Option<NodeName> {
		match self.port.role {
			Role::Routing(id) => Some(id),
			Role::Scoped(_) | Role::Endpoint => None,
		}
	}
}

/// What one neighbour offers for one forwarding node, and its copy of that node's claims.
#[derive(Clone, Debug)]
#[cfg_attr(test, derive(Hash, PartialEq, Eq))]
struct Heard<I, A> {
	offer: Offer,
	/// The neighbour named a closed session on this path, which ends the route until it
	/// offers another.
	ended: bool,
	floor: Rev,
	items: Claims<I, A>,
	/// Those of `items` that the neighbour said it has another way to than this route, or
	/// none.
	reach: BTreeMap<Broadcast<I>, Reach>,
}

/// A forwarding node's claims as this node knows them, complete as of `floor`.
#[derive(Clone, Debug)]
#[cfg_attr(test, derive(Hash, PartialEq, Eq))]
struct Known<N, I, A> {
	floor: Rev,
	/// The revision of each remote claim, independent of updates to other broadcasts.
	revisions: BTreeMap<Broadcast<I>, Rev>,
	/// Inverse of revisions. Catching up can cross a snapshot's floor without naming its claims.
	by_revision: BTreeMap<Rev, BTreeSet<Broadcast<I>>>,
	/// Only the live copies that disagree with the observations we forward. Equal
	/// paths can exchange places without walking all of the origin's claims.
	different: BTreeMap<N, BTreeSet<Broadcast<I>>>,
	items: Claims<I, A>,
}

impl<N, I, A> Default for Known<N, I, A> {
	fn default() -> Self {
		Self {
			floor: 0,
			revisions: BTreeMap::new(),
			by_revision: BTreeMap::new(),
			different: BTreeMap::new(),
			items: BTreeMap::new(),
		}
	}
}

impl<N: Ord + Copy, I: Ord + Clone, A> Known<N, I, A> {
	fn compare(&mut self, via: N, broadcast: &Broadcast<I>, copy: Option<&Claim<A>>) {
		let differs = self
			.items
			.get(broadcast)
			.zip(copy)
			.is_some_and(|(shown, copy)| (shown.hops, shown.min_rtt) != (copy.hops, copy.min_rtt));
		if differs {
			self.different.entry(via).or_default().insert(broadcast.clone());
		} else if let Some(set) = self.different.get_mut(&via) {
			set.remove(broadcast);
			if set.is_empty() {
				self.different.remove(&via);
			}
		}
	}

	fn revise(&mut self, broadcast: &Broadcast<I>, live: bool) {
		if let Some(was) = self.revisions.remove(broadcast)
			&& let Some(set) = self.by_revision.get_mut(&was)
		{
			set.remove(broadcast);
			if set.is_empty() {
				self.by_revision.remove(&was);
			}
		}
		if live {
			self.revisions.insert(broadcast.clone(), self.floor);
			self.by_revision
				.entry(self.floor)
				.or_default()
				.insert(broadcast.clone());
		}
	}
}

/// Pairs of relays in the order they were added, each once.
#[derive(Clone, Debug, Default)]
struct Loose {
	next: u64,
	by_age: BTreeMap<u64, (Id, Id)>,
	age: BTreeMap<(Id, Id), u64>,
}

impl Loose {
	fn len(&self) -> usize {
		self.age.len()
	}

	fn insert(&mut self, pair: (Id, Id)) {
		if let std::collections::btree_map::Entry::Vacant(entry) = self.age.entry(pair) {
			entry.insert(self.next);
			self.by_age.insert(self.next, pair);
			self.next += 1;
		}
	}

	fn remove(&mut self, pair: &(Id, Id)) {
		if let Some(age) = self.age.remove(pair) {
			self.by_age.remove(&age);
		}
	}

	fn pop_oldest(&mut self) -> Option<(Id, Id)> {
		let (_, pair) = self.by_age.pop_first()?;
		self.age.remove(&pair);
		Some(pair)
	}
}

/// The route this node uses, as it stands here: the heard offer with the link added.
#[derive(Clone, Debug, PartialEq, Eq)]
#[non_exhaustive]
#[cfg_attr(test, derive(Hash))]
pub struct Best<N> {
	/// Next-hop neighbour key.
	pub via: N,
	/// Route offer learned from `via`.
	pub offer: Offer,
}

/// How candidate routes order, lower first, as [`order`] keys them.
pub type Order<N> = (bool, Reverse<i8>, Metric, bool, bool, usize, NodeName, N);

/// What a forwarding node's usable routes give the ways to its claims ([`Router::ways`]):
/// each one's next hop, rank, and mark, and the next hop of the one in use.
#[derive(Clone, Debug, PartialEq, Eq)]
struct Ways<N> {
	routes: Vec<(N, Rank, bool)>,
	best: Option<N>,
}

/// What changed at a router since its caller last asked.
#[derive(Clone, Debug, PartialEq, Eq)]
#[non_exhaustive]
pub struct Changes<I> {
	/// The forwarding nodes whose selected route changed.
	pub routes: BTreeSet<NodeName>,
	/// The broadcasts whose claims, or what the reader shows of them, may have changed.
	pub broadcasts: BTreeSet<Broadcast<I>>,
	/// Claims a neighbour gave whose chain this node never takes, each taken as lost.
	pub looped: u64,
}

impl<I> Default for Changes<I> {
	fn default() -> Self {
		Self {
			routes: BTreeSet::new(),
			broadcasts: BTreeSet::new(),
			looped: 0,
		}
	}
}

/// One claim a request for a broadcast may follow from a node.
#[derive(Clone, Debug, PartialEq, Eq)]
#[non_exhaustive]
pub struct Way<N, A> {
	/// The forwarding node that announces the claim.
	pub origin: NodeName,
	/// Where a request following it goes next.
	pub next: Next<N>,
	/// The claim as it stands at this node: its cost, priority, and drain joined with
	/// the route's.
	pub claim: Claim<A>,
	/// The one a request naming no node takes: one way per broadcast, across every claimant,
	/// except that every local giver of this node's own claim is closest when it wins.
	pub closest: bool,
	/// The way this node sends its claimant's route on by, so the only one of the claimant's
	/// ways a neighbour's readers reach through it: one per claimant, unlike `closest`.
	pub exported: bool,
}

/// What a router retains, for budgets and leak checks.
#[cfg(test)]
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Kept {
	/// Routes heard, one per neighbour offering a forwarding node.
	pub routes: usize,
	/// Routes selected, one per forwarding node.
	pub used: usize,
	/// Hops on the heard routes' paths.
	pub hops: usize,
	/// Routes sent, one per neighbour and forwarding node.
	pub sent: usize,
	/// Claims in the merged view of each forwarding node.
	pub items: usize,
	/// Claims in each neighbour's copy.
	pub heard: usize,
	/// Claims told to endpoints and scoped neighbours.
	pub told: usize,
	/// Dead hops.
	pub pending: usize,
	/// Pairs of relays with a session known closed, as the floors keep them.
	pub closed: usize,
	/// Claims shown unavailable while the reader waits to show them offline.
	pub waiting: usize,
}

/// One node's router: `N` keys its neighbours, `I` is the Identity a claim serves, and
/// `A` what else a publisher says of a claim.
#[derive(Clone)]
pub struct Router<N, I, A> {
	me: NodeName,
	/// The Node ID it announces the claims it took over a marked link under: `me` with the
	/// Marked bit, whose route is marked from the start, so no such claim ever crosses
	/// another marked link while every neighbour still gets each copy whole.
	me_marked: NodeName,
	/// Whether it carries claims between its peers, as a relay does: one that does names
	/// itself in the chain of every claim it takes from, or tells, a peer it exchanges no
	/// routes with. An application publishing its own claims names itself in no chain.
	forwards: bool,
	/// How long the reader shows a lost claim unavailable before offline.
	debounce: Duration,
	now: Instant,
	sessions: u64,
	peers: BTreeMap<N, Peer<I, A>>,
	/// The routing neighbours asking for the whole tree, which routes go to.
	routing: BTreeSet<N>,
	/// Routing neighbours that newly asked, owed every route as it stands.
	fresh: BTreeSet<N>,
	heard: BTreeMap<NodeName, BTreeMap<N, Heard<I, A>>>,
	/// The heard routes whose path holds each hop, ended or not.
	rx_hops: BTreeMap<Hop, BTreeMap<N, BTreeSet<NodeName>>>,
	/// The heard routes whose path joins each pair of relays, as the floor files them.
	rx_pairs: BTreeMap<(Id, Id), BTreeSet<(NodeName, N)>>,
	/// How many heard routes that are not ended hold each hop.
	live: BTreeMap<Hop, usize>,
	/// Hops no live heard route may name any more, for [`Self::forget`].
	unnamed: BTreeSet<Hop>,
	/// Closed sessions a live heard route still names, each with its far end.
	dead: BTreeMap<Hop, NodeName>,
	/// Per pair of relays, the highest session known closed, as the near relay numbered it.
	closed: BTreeMap<(Id, Id), u64>,
	/// The floors of pairs no heard route joins, oldest first.
	loose: Loose,
	/// Forwarding nodes whose route changed since the neighbours were last told.
	stale: BTreeSet<NodeName>,
	best: BTreeMap<NodeName, Best<N>>,
	/// What each forwarding node's usable routes give the ways to its claims.
	ways: BTreeMap<NodeName, Ways<N>>,
	/// The forwarding nodes whose last selected route was marked, kept while no route
	/// reaches them and their claims stay known, so the claims keep the mark.
	marks: BTreeSet<NodeName>,
	/// The sent routes, live, whose path holds each hop.
	tx_hops: BTreeMap<Hop, BTreeMap<N, BTreeSet<NodeName>>>,
	/// The neighbours sent a route to each forwarding node, ended or not.
	sent_to: BTreeMap<NodeName, BTreeSet<N>>,
	known: BTreeMap<NodeName, Known<N, I, A>>,
	/// The revision of each of its identities' claims, from the first claim it announced
	/// under it, when it begins to offer a route to it.
	revs: BTreeMap<NodeName, Rev>,
	/// Per broadcast, the claims each endpoint or scoped neighbour gave this node.
	givers: BTreeMap<Broadcast<I>, BTreeMap<N, Claim<A>>>,
	/// Per broadcast, each claim ([`Of`]) its publisher ended, with the copies of it that
	/// other ways brought and still stand ([`Self::stale_copy`]).
	withdrawn: BTreeMap<Broadcast<I>, BTreeMap<Of, Ended<N>>>,
	/// The copies an end may still close, by the claim each presents.
	copies: Copies<N, I>,
	/// The neighbour behind each of this node's own claims.
	sources: BTreeMap<Broadcast<I>, Source<N>>,
	/// The forwarding nodes claiming each broadcast, by path.
	claimants: BTreeMap<Path, BTreeMap<I, BTreeSet<NodeName>>>,
	/// Per forwarding node, the broadcasts its route's rank reaches past whether a reader
	/// can reach them: one another node claims too, whose closest claim the rank decides,
	/// and one an endpoint or scoped neighbour is shown, which is told the claim's cost.
	/// One no neighbour is shown any more stays until the rank next moves.
	ranked: BTreeMap<NodeName, BTreeSet<Broadcast<I>>>,
	/// The endpoints and scoped neighbours asking for each prefix.
	askers: BTreeMap<Path, BTreeSet<N>>,
	/// The endpoints and scoped neighbours asking at or below each path, each with how many
	/// prefixes it asks for there.
	under: BTreeMap<Path, BTreeMap<N, usize>>,
	/// What each of them is shown at those prefixes, resolved once per filing above them
	/// however many it covers.
	stands: BTreeMap<N, Stands<I, A>>,
	/// Those whose `presented` changed since [`Self::presented`] last took them.
	recounted: BTreeSet<N>,
	/// Those that may be `owed` a claim again.
	owing: BTreeSet<N>,
	/// Broadcasts whose last removal was the publisher's own withdrawal.
	ended: BTreeSet<Broadcast<I>>,
	dirty: BTreeSet<Broadcast<I>>,
	/// Claims shown unavailable since they lost every claimant, by when they go offline.
	waiting: BTreeMap<Broadcast<I>, Instant>,
	/// When the reader began showing each claim unavailable, which the debounce runs from.
	since: BTreeMap<Broadcast<I>, Instant>,
	/// What each waiting claim showed, in the order neighbours are told it.
	gone: BTreeMap<Path, BTreeMap<I, Vec<Gone<N, A>>>>,
	/// The claims lost in this input, with their claimants, until `refresh` keeps what
	/// a waiting claim showed.
	dropped: BTreeMap<Broadcast<I>, BTreeMap<NodeName, Gone<N, A>>>,
	deadlines: BTreeSet<(Instant, Broadcast<I>)>,
	/// The neighbours that lately refused a request for each broadcast, and until when none
	/// goes there, which `refusals` has by that time.
	refused: BTreeMap<Broadcast<I>, BTreeMap<N, Instant>>,
	refusals: BTreeSet<(Instant, Broadcast<I>, N)>,
	/// For each broadcast in `refused`, and each path above one, how many of them each
	/// neighbour refused. Who holds a claim is told of the claim alone, so this says whether a
	/// request may leave its way anywhere under it.
	strays: BTreeMap<Broadcast<I>, BTreeMap<N, usize>>,
	/// A refusal ended since the last refresh, so what it hid may show again.
	relented: bool,
	/// What each routing neighbour was told of the ways to the claims it holds of each
	/// forwarding node, but for those that follow the route it was offered.
	reaches: BTreeMap<(N, NodeName), BTreeMap<Broadcast<I>, Reach>>,
	/// The broadcasts, and the forwarding nodes some of whose claims, that a request may have
	/// another way to than the routing neighbours were last told.
	unsure: BTreeSet<Broadcast<I>>,
	rerouted: BTreeSet<NodeName>,
	/// The broadcasts that the reader shows a claim of that stands for a broader one, the only
	/// ones that a request may follow a claim filed above for instead.
	raised: Raised<N, I>,
	reader: Reader<A, I>,
	out: Vec<(N, Queued<I, A>)>,
	/// What changed since [`Self::changes`] last took it, once a caller follows it.
	log: Option<Changes<I>>,
	/// Routes, claims, hops, and neighbours visited, for per-change work checks.
	#[cfg(test)]
	work: Work,
	/// Each identity's claims at each revision, for the search's truth.
	#[cfg(test)]
	history: BTreeMap<NodeName, Vec<Claims<I, A>>>,
	/// How many copies of a forwarding node's claims this node dropped.
	#[cfg(test)]
	forgets: u32,
	/// Whether each input ends by rebuilding every index to compare: on but where a
	/// benchmark's mesh is too large for it.
	#[cfg(test)]
	checked: bool,
}

/// A count behind `&self`, atomic so that a search can share its routers between threads.
#[cfg(test)]
#[derive(Debug, Default)]
struct Work(std::sync::atomic::AtomicUsize);

#[cfg(test)]
impl Work {
	fn get(&self) -> usize {
		self.0.load(std::sync::atomic::Ordering::Relaxed)
	}

	fn set(&self, count: usize) {
		self.0.store(count, std::sync::atomic::Ordering::Relaxed);
	}
}

#[cfg(test)]
impl Clone for Work {
	fn clone(&self) -> Self {
		Self(self.get().into())
	}
}

impl<N: Key, I: Ord + Clone + fmt::Debug, A: Item> Router<N, I, A> {
	/// A node with no sessions, naming itself `me`, whose reader waits `debounce` before
	/// showing a lost claim offline.
	pub fn new(me: NodeName, debounce: Duration) -> Self {
		debug_assert!(!me.marked, "a node names itself unmarked");
		Self {
			me,
			me_marked: marked_id(me),
			forwards: true,
			debounce,
			now: Instant::ZERO,
			sessions: 0,
			peers: BTreeMap::new(),
			routing: BTreeSet::new(),
			fresh: BTreeSet::new(),
			heard: BTreeMap::new(),
			rx_hops: BTreeMap::new(),
			rx_pairs: BTreeMap::new(),
			live: BTreeMap::new(),
			unnamed: BTreeSet::new(),
			dead: BTreeMap::new(),
			closed: BTreeMap::new(),
			loose: Loose::default(),
			stale: BTreeSet::new(),
			best: BTreeMap::new(),
			ways: BTreeMap::new(),
			marks: BTreeSet::new(),
			tx_hops: BTreeMap::new(),
			sent_to: BTreeMap::new(),
			known: BTreeMap::new(),
			revs: BTreeMap::new(),
			givers: BTreeMap::new(),
			withdrawn: BTreeMap::new(),
			copies: Copies(BTreeMap::new()),
			sources: BTreeMap::new(),
			claimants: BTreeMap::new(),
			ranked: BTreeMap::new(),
			askers: BTreeMap::new(),
			under: BTreeMap::new(),
			stands: BTreeMap::new(),
			recounted: BTreeSet::new(),
			owing: BTreeSet::new(),
			ended: BTreeSet::new(),
			dirty: BTreeSet::new(),
			waiting: BTreeMap::new(),
			since: BTreeMap::new(),
			gone: BTreeMap::new(),
			dropped: BTreeMap::new(),
			deadlines: BTreeSet::new(),
			refused: BTreeMap::new(),
			refusals: BTreeSet::new(),
			strays: BTreeMap::new(),
			relented: false,
			reaches: BTreeMap::new(),
			unsure: BTreeSet::new(),
			rerouted: BTreeSet::new(),
			raised: Raised::default(),
			reader: Reader::default(),
			out: Vec::new(),
			log: None,
			#[cfg(test)]
			work: Work::default(),
			#[cfg(test)]
			history: [me, marked_id(me)].map(|id| (id, vec![BTreeMap::new()])).into(),
			#[cfg(test)]
			forgets: 0,
			#[cfg(test)]
			checked: true,
		}
	}

	/// How this node names itself on a path.
	pub fn me(&self) -> NodeName {
		self.me
	}

	/// Carry no claim between peers, as an application publishing its own does: it then
	/// names itself in no chain. A node forwards until told this, before any session.
	pub fn endpoint(&mut self) {
		debug_assert!(self.peers.is_empty(), "set before any session");
		self.forwards = false;
	}

	/// How it names itself as the node announcing what it took over a marked link.
	#[cfg(test)]
	pub fn me_marked(&self) -> NodeName {
		self.me_marked
	}

	/// Whether `origin` is one of this node's own identities.
	fn is_self(&self, origin: NodeName) -> bool {
		origin == self.me || origin == self.me_marked
	}

	/// The identities this node offers a route to: those it announced a claim under.
	fn announcing(&self) -> Vec<NodeName> {
		self.revs.keys().copied().collect()
	}

	/// What to send, with every route as it stands now: a burst of input is read first.
	pub fn drain(&mut self) -> Vec<(N, Msg<I, A>)> {
		(self.queued().into_iter())
			.map(|(peer, queued)| (peer, queued.msg))
			.collect()
	}

	/// [`Self::drain`], with what a sender that coalesces each message needs.
	pub(super) fn queued(&mut self) -> Vec<(N, Queued<I, A>)> {
		self.catch_up();
		self.advertise();
		self.signal();
		std::mem::take(&mut self.out)
	}

	fn send(&mut self, peer: N, msg: Msg<I, A>) {
		self.out.push((peer, Queued::new(msg)));
	}

	/// Take the reader events, in order.
	pub fn events(&mut self) -> Vec<Event<A, I>> {
		self.reader.events()
	}

	/// How the reader sees each broadcast.
	pub fn shown(&self) -> &BTreeMap<(I, Path), Shown<A>> {
		self.reader.shown()
	}

	/// The time is `now`: a claim lost from here waits its debounce from it.
	pub fn clock(&mut self, now: Instant) {
		self.now = self.now.max(now);
	}

	/// When the reader next shows a waiting claim offline, or a refusal ends.
	pub fn deadline(&self) -> Option<Instant> {
		let refusal = self.refusals.first().map(|(until, ..)| *until);
		(self.deadlines.first().map(|(at, _)| *at).into_iter())
			.chain(refusal)
			.min()
	}

	/// It is `now`: show offline each claim that waited out its debounce.
	pub fn timeout(&mut self, now: Instant) {
		self.catch_up();
		self.clock(now);
		self.relent_due();
		self.refresh();
		let mut due: BTreeMap<I, BTreeMap<Path, Option<Shown<A>>>> = BTreeMap::new();
		while let Some((at, _)) = self.deadlines.first()
			&& *at <= self.now
		{
			let (_, (path, identity)) = self.deadlines.pop_first().expect("a deadline");
			self.visit();
			let broadcast = (path, identity);
			self.waiting.remove(&broadcast);
			self.since.remove(&broadcast);
			self.ungone(&broadcast);
			let (path, identity) = broadcast;
			due.entry(identity).or_default().insert(path, None);
		}
		let mut gone = Vec::new();
		for (identity, claims) in due {
			gone.extend(claims.keys().map(|path| (path.clone(), identity.clone())));
			self.reader.apply(identity, |_| true, claims, |_| false);
		}
		// An endpoint or scoped neighbour hears it lost only now.
		for broadcast in &gone {
			self.raise(broadcast);
		}
		for broadcast in &gone {
			self.exports(broadcast, false);
			self.part(broadcast);
		}
		for broadcast in &gone {
			for below in self.presented_below(broadcast) {
				self.exports(&below, false);
				self.unsure.insert(below);
			}
		}
		if let Some(log) = &mut self.log {
			log.broadcasts.extend(gone);
		}
	}

	// --- Sessions ---

	/// A session to `peer` opened. This node asks it at once, and answers nothing until it
	/// asks in turn.
	pub fn connect(&mut self, peer: N, port: Port) -> Result<(), Error> {
		self.connect_tagged(peer, port, None)
	}

	pub(super) fn connect_tagged(&mut self, peer: N, port: Port, tag: Option<u64>) -> Result<(), Error> {
		// An endpoint forwards nothing, so nothing loops through a free link to one.
		if port.cost == 0 && port.role != Role::Endpoint {
			return Err(Error::ZeroCost);
		}
		if self.peers.contains_key(&peer) {
			return Err(Error::Duplicate);
		}
		// A session that exchanges routes has one stream: what it asks for is never sent back
		// over it, which nothing would tell another stream of it.
		let routing = matches!(port.role, Role::Routing(_));
		let mut siblings = (self.peers.values()).filter(|other| tag.is_some() && other.tag == tag);
		if siblings.any(|other| routing || other.routing().is_some()) {
			return Err(Error::Duplicate);
		}
		self.sessions += 1;
		let ask: BTreeSet<Path> = match &port.role {
			// Of a scoped neighbour, only what its grant covers, the wider of two nested.
			Role::Scoped(regions) => (regions.iter())
				.filter(|region| !ancestors(region).any(|above| above != **region && regions.contains(&above)))
				.cloned()
				.collect(),
			Role::Routing(_) | Role::Endpoint => BTreeSet::from([Path::empty()]),
		};
		self.peers.insert(
			peer,
			Peer {
				port,
				session: self.sessions,
				tag,
				draining: false,
				stale: false,
				leaving: false,
				answering: false,
				asked: BTreeMap::new(),
				asking: VecDeque::new(),
				projected: ask.clone(),
				asks: BTreeSet::new(),
				offers: BTreeSet::new(),
				sent: BTreeMap::new(),
				given: BTreeMap::new(),
				told: BTreeMap::new(),
				presented: 0,
				backlog: Backlog::default(),
				owed: BTreeMap::new(),
			},
		);
		// A scoped neighbour whose grant covers nothing is asked for nothing.
		if ask.is_empty() {
			return Ok(());
		}
		let edit = Edit {
			remove: Vec::new(),
			add: ask.into_iter().collect(),
		};
		self.peers
			.get_mut(&peer)
			.expect("just connected")
			.asking
			.push_back(edit.clone());
		self.send(peer, Msg::Ask(edit));
		Ok(())
	}

	/// Edit what this node asks `peer` for, an endpoint or scoped neighbour: a node that
	/// never forwards asks only for what its readers want. The edit takes effect at the
	/// neighbour's marker, where this node drops what the removed prefixes covered.
	pub fn ask(&mut self, peer: N, edit: Edit) -> Result<(), Error> {
		let state = self.peers.get_mut(&peer).ok_or(Error::UnknownNeighbor)?;
		if state.routing().is_some() {
			return Err(Error::Partial);
		}
		edit.apply(&mut state.projected, false)?;
		state.asking.push_back(edit.clone());
		self.send(peer, Msg::Ask(edit));
		Ok(())
	}

	/// What this node asks `peer` for, once the neighbour answers every edit.
	pub fn asking(&self, peer: N) -> BTreeSet<Path> {
		self.peers
			.get(&peer)
			.map(|state| state.projected.clone())
			.unwrap_or_default()
	}

	/// Whether this node exchanges routes with `peer`, which is asked for the whole tree.
	pub fn exchanges(&self, peer: N) -> bool {
		self.peers.get(&peer).is_some_and(|state| state.routing().is_some())
	}

	/// Whether `peer` has answered every edit of what this node asks it for.
	pub fn answered(&self, peer: N) -> bool {
		self.peers.get(&peer).is_some_and(|state| state.asking.is_empty())
	}

	/// Follow what changes from here on, for [`Self::changes`].
	pub fn follow(&mut self) {
		self.log.get_or_insert_default();
	}

	/// Take what changed since the last call, if [`Self::follow`] was called.
	pub fn changes(&mut self) -> Changes<I> {
		self.log.as_mut().map(std::mem::take).unwrap_or_default()
	}

	/// The route this node uses to `origin`: the neighbour, and the offer as it stands here.
	#[cfg(test)]
	pub fn best(&self, origin: NodeName) -> Option<(N, &Offer)> {
		self.best.get(&origin).map(|best| (best.via, &best.offer))
	}

	/// Price `peer`'s link at `cost` before it answers anything, for a session that asks
	/// before it learns what its link costs. What arrives from then on is charged `cost`.
	pub fn price(&mut self, peer: N, cost: Metric) -> Result<(), Error> {
		let state = self.peers.get_mut(&peer).ok_or(Error::UnknownNeighbor)?;
		if cost == 0 && state.port.role != Role::Endpoint {
			return Err(Error::ZeroCost);
		}
		debug_assert!(
			!state.answering && state.offers.is_empty() && state.given.is_empty(),
			"priced after the peer answered"
		);
		state.port.cost = cost;
		Ok(())
	}

	/// How `peer`'s link is configured.
	pub fn port(&self, peer: N) -> Option<Port> {
		self.peers.get(&peer).map(|state| state.port.clone())
	}

	/// The broadcasts `origin` claims, as far as this node knows.
	pub fn claimed(&self, origin: NodeName) -> impl Iterator<Item = &Broadcast<I>> {
		self.known.get(&origin).into_iter().flat_map(|known| known.items.keys())
	}

	/// Whether a request `peer` sent may follow `origin`'s claim of `broadcast` from here:
	/// never one that reached this node over a marked link when `peer`'s is marked too, nor
	/// one that entered elsewhere when `peer` reads the local view, as `peer` is never told
	/// of either.
	pub fn admits(&self, peer: N, origin: NodeName, broadcast: &Broadcast<I>) -> bool {
		let Some(port) = self.peers.get(&peer).map(|peer| &peer.port) else {
			return true;
		};
		let entered = self.is_self(origin) && self.sources.get(broadcast).is_some_and(|source| source.local);
		!(port.upstream && self.crossed_mark(origin, broadcast)) && !(port.view_local && !entered)
	}

	/// How many routes and claims `peer` holds of what this node sent it: what a neighbour
	/// that lost everything would be sent again.
	pub fn held(&self, peer: N) -> usize {
		let Some(state) = self.peers.get(&peer) else {
			return 0;
		};
		let claims = |origin: &NodeName| self.known.get(origin).map_or(0, |known| known.items.len());
		let routes: usize = state.sent.keys().map(|origin| 1 + claims(origin)).sum();
		routes + state.told.values().map(Few::len).sum::<usize>()
	}

	/// The session to `peer` closed: everything learned or sent on it goes, and a routing
	/// neighbour's session is named to the neighbours this node sent a route through it.
	pub fn disconnect(&mut self, peer: N) {
		let Some(gone) = self.peers.get_mut(&peer) else {
			return;
		};
		let sent = std::mem::take(&mut gone.sent);
		let asks = std::mem::take(&mut gone.asks);
		let routing = gone.routing().is_some();
		self.routing.remove(&peer);
		self.fresh.remove(&peer);
		// Nothing still unsent goes to a session that closed.
		self.out.retain(|(to, _)| *to != peer);
		for (origin, offer) in &sent {
			self.unsend(peer, *origin, offer.as_ref());
			self.unsignal(peer, *origin);
			if let Some(peers) = self.sent_to.get_mut(origin) {
				peers.remove(&peer);
				if peers.is_empty() {
					self.sent_to.remove(origin);
				}
			}
		}
		self.stands.remove(&peer);
		self.recounted.remove(&peer);
		self.owing.remove(&peer);
		if !routing {
			for prefix in &asks {
				self.unask(prefix, peer);
			}
		}
		// Asking for nothing, it is told nothing of what goes with it.
		self.unlearn(peer);
		self.unreach(peer);
		self.peers.remove(&peer);
		self.done();
	}

	/// `peer` finished what it says while its session stays open: everything learned on it
	/// goes, as [`Self::disconnect`] ends it, and anything more it says but an edit of what
	/// it asks for is refused. What it asked for is still answered.
	pub(super) fn retract(&mut self, peer: N) {
		let Some(state) = self.peers.get_mut(&peer) else {
			return;
		};
		// It answers no edit any more, so it is asked for nothing.
		state.answering = false;
		state.asking.clear();
		state.asked.clear();
		state.projected.clear();
		self.unlearn(peer);
		self.done();
	}

	/// Everything learned from `peer` goes, and a routing neighbour's session is named to
	/// the neighbours this node sent a route through it.
	fn unlearn(&mut self, peer: N) {
		let Some(state) = self.peers.get_mut(&peer) else {
			return;
		};
		let session = state.session;
		let far = state.routing();
		let broadcasts: Vec<_> = state.broadcasts().collect();
		state.given.clear();
		let offers = std::mem::take(&mut state.offers);
		let mut touched = BTreeSet::new();
		for &origin in &offers {
			self.unhear(origin, peer);
			touched.insert(origin);
		}
		let lost: Vec<_> = (broadcasts.into_iter())
			.map(|broadcast| {
				self.ungive(&broadcast, peer);
				(broadcast, Change::Lost)
			})
			.collect();
		self.restate_batch(lost);
		// The session is named before any route it carried is withdrawn: a neighbour that
		// hears only the withdrawal still takes the routes others offer through it.
		// A floor covers every session of its pair at or below it, so a session closing while
		// an older one to the same relay lives is never named: its floor would cover the
		// older, live one, and every route still crossing it. Its routes go by replacement.
		if let Some(far) = far {
			let older = (self.peers.values())
				.any(|peer| peer.session < session && peer.routing().is_some_and(|id| id.relay == far.relay));
			if !older {
				let hop = Hop { node: self.me, session };
				self.closed(hop, far, None, &mut touched);
			}
		}
		self.forget();
		for &origin in &offers {
			self.unheard(origin);
		}
		for origin in touched {
			self.reselect(origin);
		}
	}

	/// `peer` sent GOAWAY: every route and claim it gave over this session ranks as draining.
	/// Another session to the same node, such as a reconnect's replacement, ranks as usual.
	pub fn goaway(&mut self, peer: N) {
		let Some(state) = self.peers.get_mut(&peer) else {
			return;
		};
		if state.draining {
			return;
		}
		state.draining = true;
		self.rerank(peer);
	}

	/// `peer`'s transport reports it `stale`, or live again. While stale, every route through it ranks as draining, here and at every node
	/// this node's routes reach, and so does every claim it gave. Being live again restores
	/// every route at once.
	pub fn stale(&mut self, peer: N, stale: bool) {
		let Some(state) = self.peers.get_mut(&peer) else {
			return;
		};
		if state.stale == stale {
			return;
		}
		state.stale = stale;
		self.rerank(peer);
	}

	/// Refresh a live link without charging it twice or changing any rank.
	pub fn set_min_rtt(&mut self, peer: N, min_rtt: Option<u64>) {
		let Some(state) = self.peers.get_mut(&peer) else { return };
		if state.port.min_rtt == min_rtt || state.port.cost == 0 {
			return;
		}
		state.port.min_rtt = min_rtt;
		for broadcast in state.broadcasts() {
			let given = state.given(&broadcast).expect("held by peer");
			let claim = self
				.givers
				.get_mut(&broadcast)
				.and_then(|givers| givers.get_mut(&peer))
				.expect("indexed giver");
			claim.min_rtt = rtt(given.min_rtt, min_rtt);
		}
		self.rerank(peer);
	}

	/// This node is leaving its session with `peer`: every route and claim `peer` gave ranks as
	/// draining here, and every route this node offers over that session is offered as draining,
	/// so readers at both ends move to a successor's routes as they land. A successor session
	/// ranks as usual.
	pub fn leave(&mut self, peer: N) {
		let Some(state) = self.peers.get_mut(&peer) else {
			return;
		};
		if state.leaving {
			return;
		}
		state.leaving = true;
		let sent: Vec<NodeName> = state.sent.keys().copied().collect();
		for origin in sent {
			self.advertise_to(origin, peer);
		}
		self.rerank(peer);
	}

	/// What `peer` offers and gave changed rank here.
	fn rerank(&mut self, peer: N) {
		let state = &self.peers[&peer];
		let origins: Vec<NodeName> = state.offers.iter().copied().collect();
		let broadcasts: Vec<Broadcast<I>> = state.broadcasts().collect();
		for origin in origins {
			self.reselect(origin);
		}
		let broadcasts: Vec<_> = broadcasts
			.into_iter()
			.map(|broadcast| (broadcast, Change::Lost))
			.collect();
		self.restate_batch(broadcasts);
		self.done();
	}

	/// `peer` edited what it asks this node for. The edit takes effect behind the marker
	/// this node sends first: both sides drop what the removed prefixes covered there, and
	/// what the added prefixes cover follows, closed by SYNCED for each. A routing neighbour asks for the whole
	/// tree or nothing, since it forwards for every node behind it.
	pub fn edit(&mut self, peer: N, edit: Edit) -> Result<(), Error> {
		self.take_edit(peer, edit)?;
		self.fill_all(peer);
		Ok(())
	}

	/// [`Self::edit`], leaving what the peer is told to [`Self::fill`].
	fn take_edit(&mut self, peer: N, edit: Edit) -> Result<(), Error> {
		// What changed before the edit is told before it.
		self.catch_up();
		let state = self.peers.get_mut(&peer).ok_or(Error::UnknownNeighbor)?;
		if state.routing().is_none() {
			return self.defer(peer, edit, Moves::Afresh);
		}
		let was_empty = state.asks.is_empty();
		edit.apply(&mut state.asks, true)?;
		let is_empty = state.asks.is_empty();
		let mut edited = Queued::new(Msg::Edited);
		if !was_empty && is_empty {
			edited.clear = Clear::Routes;
		}
		self.out.push((peer, edited));
		match (was_empty, is_empty) {
			(true, false) => {
				self.routing.insert(peer);
				self.fresh.insert(peer);
			}
			(false, true) => {
				// Both sides drop the routes at the marker.
				self.routing.remove(&peer);
				self.fresh.remove(&peer);
				let sent = std::mem::take(&mut state.sent);
				for (origin, offer) in sent {
					self.unsend(peer, origin, offer.as_ref());
					if let Some(peers) = self.sent_to.get_mut(&origin) {
						peers.remove(&peer);
						if peers.is_empty() {
							self.sent_to.remove(&origin);
						}
					}
				}
			}
			_ => {}
		}
		self.done();
		Ok(())
	}

	/// Edit in place what `peer` asks this node for, as the node reading for it does when what
	/// it may be shown changes. Unlike [`Self::edit`], neither side drops anything: what the
	/// removed and added prefixes both show stays told, and `peer` is told only what reads
	/// otherwise, behind an `Edited` where it takes effect, then `Synced` for each added
	/// prefix. The work grows with what changed and the claims at its boundaries, never with
	/// what both sides show.
	pub fn reshape(&mut self, peer: N, edit: Edit) -> Result<(), Error> {
		self.take_reshape(peer, edit)?;
		self.fill_all(peer);
		Ok(())
	}

	/// [`Self::reshape`], leaving what the peer is told to [`Self::fill`].
	pub(super) fn take_reshape(&mut self, peer: N, edit: Edit) -> Result<(), Error> {
		self.catch_up();
		let state = self.peers.get(&peer).ok_or(Error::UnknownNeighbor)?;
		if state.routing().is_some() {
			return Err(Error::Partial);
		}
		self.defer(peer, edit, Moves::InPlace)
	}

	/// Put `edit` of what `peer`, an endpoint or scoped neighbour, asks for in effect once it
	/// was told everything the edits before it ask for.
	fn defer(&mut self, peer: N, edit: Edit, moves: Moves) -> Result<(), Error> {
		let state = self.peers.get_mut(&peer).ok_or(Error::UnknownNeighbor)?;
		if state.backlog.is_empty() {
			edit.apply(&mut state.asks, false)?;
			self.begin(peer, edit, moves);
			return Ok(());
		}
		let backlog = &mut state.backlog;
		match backlog.edits.is_empty() {
			true => {
				let mut projected = state.asks.clone();
				edit.apply(&mut projected, false)?;
				backlog.projected = projected;
			}
			false => edit.apply(&mut backlog.projected, false)?,
		}
		// Both sides drop what it covers at the marker, so the rest is never told.
		if moves == Moves::Afresh {
			let removed: BTreeSet<&Path> = edit.remove.iter().collect();
			for fill in &mut backlog.fills {
				fill.retired |= fill.pass != Pass::Shed && removed.contains(&fill.prefix);
			}
		}
		backlog.edits.push_back((edit, moves));
		Ok(())
	}

	/// `edit`, already applied to what `peer` asks for, takes effect here: its marker goes out,
	/// and what it changes is left to [`Self::fill`].
	fn begin(&mut self, peer: N, edit: Edit, moves: Moves) {
		let Edit { remove, add } = edit;
		let mut edited = Queued::new(Msg::Edited);
		// Of what it asked for before, only a removed prefix can overlap an added one, and the
		// reverse, so what a reshape's sides read alike lies strictly below the other side's
		// edit. Otherwise a prefix removed and added again is another prefix to the peer, which
		// dropped what the first one covered: an added one reads all of its own.
		let removed: Arc<BTreeSet<Path>> = Arc::new(remove.iter().cloned().collect());
		let added: Arc<BTreeSet<Path>> = Arc::new(add.iter().cloned().collect());
		let other = |side: &Arc<BTreeSet<Path>>| match moves {
			Moves::Afresh => Default::default(),
			Moves::InPlace => side.clone(),
		};
		let (without, within) = (other(&removed), other(&added));
		let fill = |prefix: Path, other: &Arc<BTreeSet<Path>>, pass: Pass| Fill {
			prefix,
			other: other.clone(),
			pass,
			after: None,
			retired: false,
		};
		let mut fills = VecDeque::new();
		if moves == Moves::Afresh {
			// Both sides drop what the removed prefixes covered at the marker.
			let state = self.peers.get_mut(&peer).expect("a neighbour");
			for prefix in &remove {
				for (path, claims) in remove_region(&mut state.told, prefix) {
					state.presented -= claims.values().filter(|told| told.broader()).count();
					if !within_any(&path, &state.asks) {
						continue;
					}
					for (identity, told) in claims.iter().filter(|(_, told)| !told.broader()) {
						(state.owed).insert((path.clone(), identity.clone()), told.claim());
					}
				}
			}
			if !state.owed.is_empty() {
				self.owing.insert(peer);
			}
			self.recounted.insert(peer);
		}
		// Added first, so a filing both sides lie below keeps what it was resolved to.
		for prefix in added.difference(&removed) {
			self.index(prefix, peer);
		}
		for prefix in removed.difference(&added) {
			self.unask(prefix, peer);
		}
		for prefix in &remove {
			// What it is no longer shown goes first, so a peer at its cap has room for what
			// arrives.
			if moves == Moves::InPlace {
				fills.push_back(fill(prefix.clone(), &within, Pass::Shed));
			}
		}
		fills.extend(add.into_iter().map(|prefix| fill(prefix, &without, Pass::Inside)));
		if moves == Moves::Afresh && !remove.is_empty() {
			edited.clear = Clear::Prefixes(remove);
		}
		self.out.push((peer, edited));
		self.peers.get_mut(&peer).expect("a neighbour").backlog.fills = fills;
		self.repaid(peer);
	}

	/// Once `peer` was told everything it asked for, whatever it is still owed is gone.
	fn repaid(&mut self, peer: N) {
		let state = self.peers.get_mut(&peer).expect("a neighbour");
		if state.backlog.is_empty() && self.owing.remove(&peer) {
			state.owed.clear();
		}
	}

	/// Whether `peer` asked for something it has yet to be told ([`Self::fill`]).
	pub(super) fn filling(&self, peer: N) -> bool {
		self.peers.get(&peer).is_some_and(|state| !state.backlog.is_empty())
	}

	/// Tell `peer` more of what it asked for, visiting about `limit` claims, and take what is
	/// queued for it alone, in order.
	pub(super) fn fill(&mut self, peer: N, limit: usize) -> Vec<Queued<I, A>> {
		self.catch_up();
		let mut left = limit;
		while left > 0 && self.filling(peer) {
			left = left.saturating_sub(self.advance(peer, left));
		}
		(self.out.extract_if(.., |(to, _)| *to == peer))
			.map(|(_, queued)| queued)
			.collect()
	}

	/// Tell `peer` everything it asked for.
	fn fill_all(&mut self, peer: N) {
		if !self.filling(peer) {
			return;
		}
		while self.filling(peer) {
			self.advance(peer, usize::MAX);
		}
		#[cfg(test)]
		if self.checked {
			self.check();
		}
	}

	/// Take each endpoint and scoped neighbour whose count changed since the last call, with how
	/// many claims broader than one of its prefixes it is told, one counted once for each such
	/// prefix: what it makes this node hold beyond the claims themselves.
	pub(super) fn presented(&mut self) -> Vec<(N, usize)> {
		(std::mem::take(&mut self.recounted).into_iter())
			.filter_map(|peer| Some((peer, self.peers.get(&peer)?.presented)))
			.collect()
	}

	/// Take one step of `peer`'s backlog, visiting at most `limit` claims. Returns how many it
	/// visited, or 1 for a step that visits none.
	fn advance(&mut self, peer: N, limit: usize) -> usize {
		let backlog = &mut self.peers.get_mut(&peer).expect("a neighbour").backlog;
		let Some(mut fill) = backlog.fills.pop_front() else {
			let Some((edit, moves)) = backlog.edits.pop_front() else {
				return 1;
			};
			if backlog.edits.is_empty() {
				backlog.projected = BTreeSet::new();
			}
			let state = self.peers.get_mut(&peer).expect("a neighbour");
			edit.apply(&mut state.asks, false).expect("checked as it arrived");
			let cost = 1 + edit.remove.len() + edit.add.len();
			self.begin(peer, edit, moves);
			return cost;
		};
		let due = match fill.retired {
			true => BTreeSet::new(),
			false => self.due(peer, &fill, limit),
		};
		let visited = due.len();
		for broadcast in &due {
			match fill.pass {
				// Presented at the prefix itself.
				Pass::Above => self.export(peer, &fill.prefix, &broadcast.1),
				Pass::Inside => {
					self.rank_all(broadcast);
					self.export(peer, &broadcast.0, &broadcast.1);
				}
				Pass::Shed => self.export(peer, &broadcast.0, &broadcast.1),
			}
		}
		let next = match (visited < limit, fill.pass) {
			(false, pass) => {
				fill.after = due.into_iter().next_back();
				Some(pass)
			}
			(true, Pass::Inside) => {
				fill.after = None;
				Some(Pass::Above)
			}
			(true, Pass::Shed) => None,
			(true, Pass::Above) => {
				self.send(peer, Msg::Synced(fill.prefix.clone()));
				None
			}
		};
		match next {
			Some(pass) => {
				fill.pass = pass;
				let state = self.peers.get_mut(&peer).expect("a neighbour");
				state.backlog.fills.push_front(fill);
			}
			None => self.repaid(peer),
		}
		visited.max(1)
	}

	/// The next broadcasts `fill` visits for `peer`, by where each is filed, at most `limit`:
	/// every one, claimed or a lost one waiting out the debounce, that reads otherwise than on
	/// the other side of the edit. One that changes meanwhile is told as it does.
	fn due(&self, peer: N, fill: &Fill<I>, limit: usize) -> BTreeSet<Broadcast<I>> {
		let Fill {
			prefix, other, after, ..
		} = fill;
		let from = after.as_ref().map(|(path, _)| path);
		let mut due: BTreeSet<Broadcast<I>> = match fill.pass {
			Pass::Shed => rest(reshaped(&self.peers[&peer].told, prefix, other, from), after)
				.take(limit)
				.collect(),
			Pass::Inside => {
				let claimed = rest(reshaped(&self.claimants, prefix, other, from), after).take(limit);
				let waiting = rest(reshaped(&self.gone, prefix, other, from), after).take(limit);
				claimed.chain(waiting).collect()
			}
			// Asked for before, it presents the same claims there as it did.
			Pass::Above if other.contains(prefix) => BTreeSet::new(),
			Pass::Above => {
				let above: Vec<Path> = (ancestors(prefix))
					.filter(|above| above != prefix && from.is_none_or(|from| above >= from))
					.collect();
				let claimed = above.iter().filter_map(|above| self.claimants.get_key_value(above));
				let waiting = above.iter().filter_map(|above| self.gone.get_key_value(above));
				let claimed = rest(claimed, after).take(limit);
				claimed.chain(rest(waiting, after).take(limit)).collect()
			}
		};
		while due.len() > limit {
			due.pop_last();
		}
		due
	}

	/// The prefixes this node asks `peer` for whose initial set it has yet to send.
	pub fn unsynced(&self, peer: N) -> BTreeSet<Path> {
		let Some(state) = self.peers.get(&peer) else {
			return BTreeSet::new();
		};
		let synced = |prefix: &&Path| state.asked.get(*prefix) == Some(&true);
		(state.projected.iter())
			.filter(|prefix| !synced(prefix))
			.cloned()
			.collect()
	}

	/// Whether `peer` sent the initial set of `prefix`, which this node asks it for, or
	/// `None` when it does not ask for it.
	#[cfg(test)]
	pub fn is_synced(&self, peer: N, prefix: &Path) -> Option<bool> {
		let peer = self.peers.get(&peer)?;
		let pending = || peer.asking.iter().any(|edit| edit.add.contains(prefix));
		(peer.asked.get(prefix).copied()).or_else(|| pending().then_some(false))
	}

	/// Take in a message `from` sent. An error is a message the rule never sends, which
	/// closes the session; nothing of it is applied.
	pub fn recv(&mut self, from: N, msg: Msg<I, A>) -> Result<(), Error> {
		self.take(from, msg)?;
		self.done();
		self.fill_all(from);
		Ok(())
	}

	/// [`Self::recv`], leaving what readers and neighbours are shown of it to
	/// [`Self::catch_up`], so a burst of messages is resolved once, and what `from` asks for to
	/// [`Self::fill`].
	pub(super) fn take(&mut self, from: N, msg: Msg<I, A>) -> Result<(), Error> {
		if let Msg::Claims { changes, .. } | Msg::Announce { changes } = &msg {
			self.settle(changes);
		}
		let peer = self.peers.get_mut(&from).ok_or(Error::UnknownNeighbor)?;
		let routing = peer.routing().is_some();
		match msg {
			Msg::Ask(edit) => return self.take_edit(from, edit),
			Msg::Edited => {
				// It answers this node's oldest edit, which takes effect here for both.
				// Removed first, as the peer applies it: a prefix removed and added again
				// is asked for afresh.
				let edit = peer.asking.pop_front().ok_or(Error::Unasked)?;
				peer.answering = true;
				let mut lost = Vec::new();
				for prefix in &edit.remove {
					peer.asked.remove(prefix);
					for (path, claims) in remove_region(&mut peer.given, prefix) {
						lost.extend(claims.into_keys().map(|id| (path.clone(), id)));
					}
				}
				for prefix in &edit.add {
					peer.asked.insert(prefix.clone(), false);
				}
				let restated: Vec<_> = lost
					.into_iter()
					.map(|broadcast| {
						self.ungive(&broadcast, from);
						(broadcast, Change::Lost)
					})
					.collect();
				self.restate_batch(restated);
				return Ok(());
			}
			Msg::Synced(prefix) => {
				let synced = peer
					.asked
					.get_mut(&prefix)
					.filter(|_| peer.answering)
					.ok_or(Error::Unasked)?;
				*synced = true;
				return Ok(());
			}
			_ if !peer.answering => return Err(Error::Unasked),
			Msg::Route { origin, offer } if routing => self.route(from, origin, offer)?,
			Msg::Claims { origin, changes, floor } if routing => self.claims(from, origin, changes, floor)?,
			Msg::Reach {
				origin,
				broadcast,
				reach,
			} if routing => self.hear_reach(from, origin, broadcast, reach)?,
			Msg::Dead { hop, far } if routing => {
				self.check_dead(from, hop, far)?;
				let mut touched = BTreeSet::new();
				self.closed(hop, far, Some(from), &mut touched);
				for origin in touched {
					self.reselect(origin);
				}
			}
			Msg::Drain { node } if routing => {
				// Older relays name a neighbour that sent GOAWAY, even one replacing a single session.
				// Acting on that would demote healthy sessions, and their routes carry the drain anyway.
				let named = (self.rx_hops.range(hops_of(node)))
					.filter_map(|(_, by)| by.get(&from))
					.flatten()
					.any(|origin| !self.heard[origin][&from].ended);
				if !named {
					return Err(Error::Unrouted);
				}
			}
			Msg::Announce { changes } if !routing => self.adopt(from, changes)?,
			_ => return Err(Error::Role),
		}
		Ok(())
	}

	/// Show an end no one was shown yet before `changes` claim the broadcast again, or the claim
	/// would seem never to have ended.
	fn settle(&mut self, changes: &[(Broadcast<I>, Change<A>)]) {
		let again = |(broadcast, change): &(Broadcast<I>, Change<A>)| {
			matches!(change, Change::Live(_)) && self.ended.contains(broadcast)
		};
		if !self.ended.is_empty() && changes.iter().any(again) {
			self.catch_up();
		}
	}

	/// Show readers, endpoints, and scoped neighbours what [`Self::take`] changed. Returns
	/// whether anything had.
	pub(super) fn catch_up(&mut self) -> bool {
		if self.dirty.is_empty() {
			return false;
		}
		self.done();
		true
	}

	/// An input is done: show readers, and announce to endpoints and scoped neighbours.
	/// Routes wait for [`Self::drain`].
	fn done(&mut self) {
		self.refresh();
		#[cfg(test)]
		if self.checked {
			self.check();
		}
	}

	// --- Routes ---

	fn route(&mut self, from: N, origin: NodeName, offer: Option<Offer>) -> Result<(), Error> {
		self.visit();
		let sender = self.peers[&from].routing().expect("a routing neighbour");
		match offer {
			Some(offer) => {
				// The sender extended a route that led to `origin` and did not name this
				// relay, by its own hop, and never past the longest path.
				let path = &offer.path;
				let built = path.len() >= 2 || offer.cost == 0;
				if path.first()
					!= Some(&Hop {
						node: origin,
						session: 0,
					}) || path.last().map(|hop| hop.node) != Some(sender)
					|| path.len() > MAX_HOPS
					|| names(path, self.me.relay)
					|| !built || !marked_well(path)
				{
					return Err(Error::Malformed);
				}
				self.hear(origin, from, offer);
			}
			None => {
				if !self.heard.get(&origin).is_some_and(|offers| offers.contains_key(&from)) {
					return Err(Error::Unrouted);
				}
				self.unhear(origin, from);
				self.unheard(origin);
			}
		}
		self.forget();
		self.reselect(origin);
		Ok(())
	}

	/// The neighbour heard from names a closed session only on a live route it offered,
	/// and the node it names at the far end is the one before the session's hop there.
	fn check_dead(&self, from: N, hop: Hop, far: NodeName) -> Result<(), Error> {
		let origins = self.rx_hops.get(&hop).and_then(|by| by.get(&from));
		let mut live = (origins.into_iter().flatten())
			.map(|origin| &self.heard[origin][&from])
			.filter(|heard| !heard.ended)
			.peekable();
		if live.peek().is_none() {
			return Err(Error::Unrouted);
		}
		for heard in live {
			let at = heard.offer.path.iter().position(|named| *named == hop);
			if at.is_none_or(|at| at == 0 || heard.offer.path[at - 1].node != far) {
				return Err(Error::Malformed);
			}
		}
		Ok(())
	}

	/// File `offer` as what `from` says of `origin`, keeping its copy of the claims.
	fn hear(&mut self, origin: NodeName, from: N, offer: Offer) {
		let offers = self.heard.entry(origin).or_default();
		let old = match offers.get_mut(&from) {
			Some(heard) => {
				let ended = std::mem::replace(&mut heard.ended, false);
				Some((std::mem::replace(&mut heard.offer, offer.clone()), ended))
			}
			None => {
				offers.insert(
					from,
					Heard {
						offer: offer.clone(),
						ended: false,
						floor: 0,
						items: BTreeMap::new(),
						reach: BTreeMap::new(),
					},
				);
				self.peers.get_mut(&from).expect("a neighbour").offers.insert(origin);
				None
			}
		};
		if let Some((old, ended)) = old {
			self.untrack(origin, from, &old.path, !ended);
		}
		self.track(origin, from, &offer.path);
	}

	/// `from` no longer offers `origin`: its copy of the claims goes with the route.
	fn unhear(&mut self, origin: NodeName, from: N) {
		let Some(offers) = self.heard.get_mut(&origin) else {
			return;
		};
		let Some(heard) = offers.remove(&from) else {
			return;
		};
		if let Some(known) = self.known.get_mut(&origin) {
			known.different.remove(&from);
		}
		if let Some(peer) = self.peers.get_mut(&from) {
			peer.offers.remove(&origin);
		}
		self.untrack(origin, from, &heard.offer.path, !heard.ended);
	}

	/// The neighbour's word ends `from`'s route to `origin`.
	fn end_heard(&mut self, origin: NodeName, from: N) {
		let heard = self.heard.get_mut(&origin).and_then(|offers| offers.get_mut(&from));
		let Some(heard) = heard.filter(|heard| !heard.ended) else {
			return;
		};
		heard.ended = true;
		let path = heard.offer.path.clone();
		for hop in path.iter() {
			self.unlive(*hop);
		}
	}

	/// No neighbour offers `origin` any more: its claims go, and so does every route this
	/// node sent to it, at once. A copy of its claims learned later may be older than the
	/// one this node passed on, so it travels only on a route that starts afresh.
	fn unheard(&mut self, origin: NodeName) {
		if !self.heard.get(&origin).is_some_and(BTreeMap::is_empty) {
			return;
		}
		self.heard.remove(&origin);
		if let Some(known) = self.known.remove(&origin) {
			self.count(known.items.len());
			for (broadcast, claim) in known.items {
				self.unclaim(&broadcast, origin);
				let holder = Holder::Origin(origin);
				self.copies.remove(&broadcast, of(&claim, origin), holder);
				self.unhold(&broadcast, holder, None);
				self.dirty.insert(broadcast.clone());
				self.drop_claim(broadcast, origin, claim, None);
			}
			// Without any copy, this node no longer knows how new a claim of `origin` is:
			// a stale one may start it again, until the newer floor behind it arrives.
			#[cfg(test)]
			{
				self.forgets += 1;
			}
		}
		// Its claims kept their mark as they went; nothing else reads it.
		self.marks.remove(&origin);
		for peer in self.sent_to.remove(&origin).into_iter().flatten() {
			self.visit();
			self.unsignal(peer, origin);
			let sent = (self.peers.get_mut(&peer)).and_then(|state| state.sent.remove(&origin));
			self.unsend(peer, origin, sent.flatten().as_ref());
			let queued = Queued {
				existed: Held::Uniform(true),
				..Queued::new(Msg::Route { origin, offer: None })
			};
			self.out.push((peer, queued));
		}
	}

	fn track(&mut self, origin: NodeName, from: N, path: &[Hop]) {
		for hop in path {
			self.visit();
			self.rx_hops
				.entry(*hop)
				.or_default()
				.entry(from)
				.or_default()
				.insert(origin);
			*self.live.entry(*hop).or_default() += 1;
		}
		for (pair, _) in pairs(path) {
			self.rx_pairs.entry(pair).or_default().insert((origin, from));
			self.loose.remove(&pair);
		}
	}

	fn untrack(&mut self, origin: NodeName, from: N, path: &[Hop], live: bool) {
		for hop in path {
			self.visit();
			if let Some(by) = self.rx_hops.get_mut(hop) {
				if let Some(origins) = by.get_mut(&from) {
					origins.remove(&origin);
					if origins.is_empty() {
						by.remove(&from);
					}
				}
				if by.is_empty() {
					self.rx_hops.remove(hop);
				}
			}
			if live {
				self.unlive(*hop);
			}
		}
		for (pair, _) in pairs(path) {
			if let Some(routes) = self.rx_pairs.get_mut(&pair) {
				routes.remove(&(origin, from));
				if routes.is_empty() {
					self.rx_pairs.remove(&pair);
					if self.closed.contains_key(&pair) {
						self.loose.insert(pair);
					}
				}
			}
		}
	}

	fn unlive(&mut self, hop: Hop) {
		let count = self.live.get_mut(&hop).expect("a live hop");
		*count -= 1;
		if *count == 0 {
			self.live.remove(&hop);
			self.unnamed.insert(hop);
		}
	}

	/// Forget each dead hop no live heard route names, and the oldest
	/// floors no heard route joins while they outnumber the pairs heard routes join.
	fn forget(&mut self) {
		// Bounded by the heard routes, as the floors they join are.
		while self.loose.len() > self.rx_pairs.len() {
			self.visit();
			let pair = self.loose.pop_oldest().expect("a loose floor");
			self.closed.remove(&pair);
		}
		for hop in std::mem::take(&mut self.unnamed) {
			self.visit();
			if !self.live.contains_key(&hop) {
				self.dead.remove(&hop);
			}
		}
	}

	/// A session closed: this node's own when `from` is `None`. The origins whose routes
	/// it may change go in `touched`.
	fn closed(&mut self, hop: Hop, far: NodeName, from: Option<N>, touched: &mut BTreeSet<NodeName>) {
		self.visit();
		// The neighbour's word ends every route it offered through the session.
		if let Some(from) = from {
			let origins: Vec<NodeName> = (self.rx_hops.get(&hop).and_then(|by| by.get(&from)))
				.into_iter()
				.flatten()
				.copied()
				.collect();
			for origin in origins {
				self.end_heard(origin, from);
				touched.insert(origin);
			}
		}
		// A path naming this relay is refused anyway, so its own sessions need no floor.
		if hop.node.relay != self.me.relay {
			let (pair, at) = floor_of(hop, far);
			let highest = self.closed.entry(pair).or_default();
			if at > *highest {
				*highest = at;
				let routes = self.rx_pairs.get(&pair).into_iter().flatten();
				touched.extend(routes.map(|(origin, _)| *origin));
			}
		}
		let named = self.live.contains_key(&hop);
		let tell: Vec<N> = (self.tx_hops.get(&hop).into_iter())
			.flat_map(BTreeMap::keys)
			.filter(|peer| Some(**peer) != from)
			.copied()
			.collect();
		if !self.dead.contains_key(&hop) && (named || !tell.is_empty() || from.is_none()) {
			if named {
				self.dead.insert(hop, far);
				let routes = self.rx_hops.get(&hop).into_iter().flat_map(BTreeMap::values).flatten();
				touched.extend(routes.copied());
			}
			for peer in tell {
				self.send(peer, Msg::Dead { hop, far });
				let origins = self.tx_hops[&hop][&peer].clone();
				for origin in origins {
					let sent = (self.peers.get_mut(&peer))
						.and_then(|state| state.sent.get_mut(&origin))
						.and_then(Option::take);
					self.unsend(peer, origin, sent.as_ref());
					// Owed its next offer, or its explicit end.
					self.stale.insert(origin);
				}
			}
		}
		self.forget();
	}

	/// Every route to `origin` a neighbour offers that this node may use, as it would
	/// hold it: priced and ranked over the link it came on.
	pub fn usable(&self, origin: NodeName) -> Vec<Best<N>> {
		let here = Here {
			closed: &self.closed,
			dead: &self.dead,
			draining: &BTreeSet::new(),
		};
		let mut usable = Vec::new();
		for (&via, heard) in self.heard.get(&origin).into_iter().flatten() {
			self.visit();
			let peer = &self.peers[&via];
			if heard.ended {
				continue;
			}
			if let Some(offer) = here.arrive(&peer.port, peer.demoted(), &heard.offer) {
				usable.push(Best { via, offer });
			}
		}
		usable
	}

	/// Pick the route to `origin`, and mark it stale for the neighbours if it changed.
	fn reselect(&mut self, origin: NodeName) {
		let current = self.best.get(&origin).map(|best| best.via);
		let mut pick: Option<(Best<N>, Order<N>)> = None;
		let usable = self.usable(origin);
		let mut ways = Ways {
			routes: (usable.iter())
				.map(|mine| (mine.via, mine.offer.rank(), mine.offer.marked))
				.collect(),
			best: None,
		};
		for mine in usable {
			let key = order(&mine, current);
			if pick.as_ref().is_none_or(|(_, best)| key < *best) {
				pick = Some((mine, key));
			}
		}
		let pick = pick.map(|(best, _)| best);
		ways.best = pick.as_ref().map(|best| best.via);
		self.relog(origin, ways);
		let was = self.best.get(&origin);
		if was == pick.as_ref() {
			return;
		}
		let flipped = was.is_some() != pick.is_some();
		let moved = was.map(|best| best.offer.rank()) != pick.as_ref().map(|best| best.offer.rank());
		// Every claim shown through the route carries its mark, whatever the rank.
		let metrics_changed = was.zip(pick.as_ref()).is_some_and(|(was, pick)| {
			was.via != pick.via || was.offer.min_rtt != pick.offer.min_rtt || was.offer.hops() != pick.offer.hops()
		});
		let remarked = (was.zip(pick.as_ref())).is_some_and(|(was, pick)| was.offer.marked != pick.offer.marked);
		match &pick {
			Some(best) if best.offer.marked => _ = self.marks.insert(origin),
			Some(_) => _ = self.marks.remove(&origin),
			None if !self.known.contains_key(&origin) => _ = self.marks.remove(&origin),
			None => {}
		}
		match pick {
			Some(best) => self.best.insert(origin, best),
			None => self.best.remove(&origin),
		};
		// Whether its claims are reachable follows the route, and so does the rank of each
		// that the rank reaches.
		if (flipped || remarked)
			&& let Some(known) = self.known.get(&origin)
		{
			self.count(known.items.len());
			self.dirty.extend(known.items.keys().cloned());
		} else if (moved || metrics_changed)
			&& let Some(mut ranked) = self.ranked.remove(&origin)
		{
			self.count(ranked.len());
			ranked.retain(|broadcast| self.shared(broadcast) || self.watched(&broadcast.0));
			self.dirty.extend(ranked.iter().cloned());
			if !ranked.is_empty() {
				self.ranked.insert(origin, ranked);
			}
		}
		self.stale.insert(origin);
		if let Some(best) = self.best.get(&origin)
			&& current != Some(best.via)
			&& let Some(known) = self.known.get(&origin)
		{
			let mut touched = known.different.get(&best.via).cloned().unwrap_or_default();
			let floor = self.heard[&origin][&best.via].floor;
			for (_, names) in known.by_revision.range((Bound::Excluded(floor), Bound::Unbounded)) {
				touched.extend(names.iter().cloned());
			}
			self.refresh_measurements(origin, best.via, touched);
		}
	}

	/// Log `origin`'s route as changed once what its ways carry does. A route that is not
	/// the best still serves the origin's claims, so a change to any usable route counts,
	/// but one that leaves every way's next hop, rank, and mark alone, such as a new path
	/// at the same cost, changes nothing a reader follows.
	fn relog(&mut self, origin: NodeName, ways: Ways<N>) {
		let changed = match ways.routes.is_empty() {
			true => self.ways.remove(&origin).is_some(),
			false => self.ways.insert(origin, ways.clone()).as_ref() != Some(&ways),
		};
		if changed && let Some(log) = &mut self.log {
			log.routes.insert(origin);
		}
		self.reroute(origin);
	}

	/// What `peer` should hear of `origin` now.
	fn offer_for(&self, origin: NodeName, peer: N) -> Option<Offer> {
		let to = self.peers.get(&peer)?;
		let to_id = to.routing()?;
		let mut offer = if self.is_self(origin) {
			// Nothing routes to an identity that announces nothing.
			if !self.revs.contains_key(&origin) {
				return None;
			}
			Offer::own(self.me, origin, to.port.upstream)?
		} else {
			let best = self.best.get(&origin)?;
			// Never back over the session it came on.
			if best.via == peer {
				return None;
			}
			(best.offer).onward(self.me, self.peers[&best.via].session, to_id, to.port.upstream)?
		};
		// The session is being left, so the neighbour ranks every route over it last too.
		offer.draining |= to.leaving;
		Some(offer)
	}

	/// Tell every routing neighbour of each route that changed, and a neighbour that newly
	/// asked of every route.
	fn advertise(&mut self) {
		for peer in std::mem::take(&mut self.fresh) {
			let origins: BTreeSet<NodeName> = (self.best.keys().copied()).chain(self.announcing()).collect();
			for origin in origins {
				self.advertise_to(origin, peer);
				self.rerouted.insert(origin);
			}
			self.send(peer, Msg::Synced(Path::empty()));
		}
		self.advertise_stale(None);
	}

	/// Send each route that changed, but `except`'s, to every routing neighbour now, rather
	/// than at the next drain.
	fn advertise_stale(&mut self, except: Option<NodeName>) {
		let stale: Vec<NodeName> = (self.stale.iter().copied())
			.filter(|origin| Some(*origin) != except)
			.collect();
		if stale.is_empty() {
			return;
		}
		let peers: Vec<N> = self.routing.iter().copied().collect();
		for origin in stale {
			self.stale.remove(&origin);
			for &peer in &peers {
				self.advertise_to(origin, peer);
			}
		}
	}

	fn advertise_to(&mut self, origin: NodeName, peer: N) {
		self.visit();
		let offer = self.offer_for(origin, peer);
		let state = self.peers.get_mut(&peer).expect("a routing neighbour");
		let was = state.sent.get(&origin);
		// Unchanged, unless a closed session ended what it was sent, which it is owed.
		let unchanged = was.is_none_or(Option::is_some) && was.and_then(Option::as_ref) == offer.as_ref();
		if unchanged {
			return;
		}
		let fresh = was.is_none();
		let old = match &offer {
			Some(offer) => state.sent.insert(origin, Some(offer.clone())),
			None => state.sent.remove(&origin),
		};
		self.unsend(peer, origin, old.flatten().as_ref());
		match &offer {
			Some(offer) => {
				for hop in offer.path.iter() {
					let by = self.tx_hops.entry(*hop).or_default();
					by.entry(peer).or_default().insert(origin);
				}
				self.sent_to.entry(origin).or_default().insert(peer);
			}
			None => {
				if let Some(peers) = self.sent_to.get_mut(&origin) {
					peers.remove(&peer);
					if peers.is_empty() {
						self.sent_to.remove(&origin);
					}
				}
				self.unsignal(peer, origin);
			}
		}
		let started = fresh && offer.is_some();
		let queued = Queued {
			existed: Held::Uniform(!fresh),
			..Queued::new(Msg::Route { origin, offer })
		};
		self.out.push((peer, queued));
		// A route that starts brings the claims as they stand, even none: the floor alone
		// outranks an older copy of what was withdrawn.
		if started && let Some(known) = self.known.get(&origin) {
			self.count(known.items.len());
			let changes: Vec<_> = (known.items.iter())
				.map(|(broadcast, claim)| (broadcast.clone(), Change::Live(claim.clone())))
				.collect();
			let floor = known.floor;
			let queued = Queued {
				existed: Held::Uniform(false),
				..Queued::new(Msg::Claims { origin, changes, floor })
			};
			self.out.push((peer, queued));
		}
	}

	/// Unindex a live route sent to `peer`.
	fn unsend(&mut self, peer: N, origin: NodeName, offer: Option<&Offer>) {
		let Some(offer) = offer else {
			return;
		};
		for hop in offer.path.iter() {
			self.visit();
			if let Some(by) = self.tx_hops.get_mut(hop) {
				if let Some(origins) = by.get_mut(&peer) {
					origins.remove(&origin);
					if origins.is_empty() {
						by.remove(&peer);
					}
				}
				if by.is_empty() {
					self.tx_hops.remove(hop);
				}
			}
		}
	}

	// --- Claims ---

	fn claims(
		&mut self,
		from: N,
		origin: NodeName,
		changes: Vec<(Broadcast<I>, Change<A>)>,
		floor: Rev,
	) -> Result<(), Error> {
		self.count(changes.len());
		let heard = (self.heard.get_mut(&origin))
			.and_then(|offers| offers.get_mut(&from))
			.ok_or(Error::Unrouted)?;
		if floor == 0 || floor < heard.floor || !well_built(&changes) {
			return Err(Error::Malformed);
		}
		// Only the two path observations may be restated at a standing floor. Validate the
		// whole batch before replacing any copy, including a coalesced return to its old value.
		if floor == heard.floor {
			if changes.is_empty() {
				return Err(Error::Malformed);
			}
			for (broadcast, change) in &changes {
				let (Some(was), Change::Live(claim)) = (heard.items.get(broadcast), change) else {
					return Err(Error::Malformed);
				};
				let mut allowed = was.clone();
				allowed.hops = claim.hops;
				allowed.min_rtt = claim.min_rtt;
				if allowed != *claim {
					return Err(Error::Malformed);
				}
			}
		}
		let was = heard.floor;
		// A copy that comes back is said to have a way until its sender says otherwise again.
		let unreached = !heard.reach.is_empty();
		for (broadcast, change) in &changes {
			match change {
				Change::Live(claim) => _ = heard.items.insert(broadcast.clone(), claim.clone()),
				Change::Ended | Change::Lost => {
					heard.items.remove(broadcast);
					heard.reach.remove(broadcast);
				}
			}
		}
		heard.floor = floor;
		let named = changes.iter().map(|(broadcast, _)| broadcast.clone());
		self.unsure.extend(named.clone());
		// So may a request at a filing below that follows one of them instead, even if this
		// node's view of `origin` stays as it is.
		for broadcast in named.clone() {
			let below = self.filings_below(&broadcast);
			self.unsure.extend(below);
		}
		let selected = self.best.get(&origin).is_some_and(|best| best.via == from);
		if unreached {
			self.dirty.extend(named);
		}
		// What a request may follow through the sender moved with its copy, even when this
		// node's view of `origin`, and so what anyone is shown, did not.
		if let Some(log) = &mut self.log {
			log.broadcasts
				.extend(changes.iter().map(|(broadcast, _)| broadcast.clone()));
		}
		let known = self.known.entry(origin).or_default();
		for (broadcast, change) in &changes {
			let copy = match change {
				Change::Live(claim) => Some(claim),
				Change::Ended | Change::Lost => None,
			};
			known.compare(from, broadcast, copy);
		}
		// The newest floor wins, so an older copy never revives what a newer one withdrew.
		if floor <= known.floor {
			if selected {
				// Snapshots and coalesced batches can name a claim at a later floor than
				// the delta that changed it. Revisit it as soon as this copy catches up.
				let mut touched = BTreeSet::new();
				for (_, names) in known.by_revision.range((Bound::Excluded(was), Bound::Included(floor))) {
					touched.extend(names.iter().cloned());
				}
				touched.extend(changes.into_iter().map(|(name, _)| name));
				self.refresh_measurements(origin, from, touched);
			}
			return Ok(());
		}
		let mut visited = 0;
		// A gap can hide a release and reannouncement only for a claim this
		// message actually names. A new route's snapshot names every live
		// claim, but a coalesced delta leaves untouched copies suppressed.
		let gap = floor.saturating_sub(known.floor) >= 2;
		if gap && !self.withdrawn.is_empty() {
			for (broadcast, change) in &changes {
				if matches!(change, Change::Live(_)) {
					// `publish` restates the claim, which files it among the live copies.
					self.unhold(broadcast, Holder::Origin(origin), None);
				}
			}
		}
		let known = &self.known[&origin];
		let changes = match was == known.floor {
			// The copy matched this node's at the same revision, so the message's changes
			// bring it to the new one.
			true => changes,
			// A copy that lagged overtook it: what differs is the difference.
			false => {
				let heard = &self.heard[&origin][&from];
				let mut diff: Vec<(Broadcast<I>, Change<A>)> = (heard.items.iter())
					.filter(|(broadcast, claim)| known.items.get(*broadcast) != Some(claim))
					.map(|(broadcast, claim)| (broadcast.clone(), Change::Live(claim.clone())))
					.collect();
				// What the newer copy lacks is lost, unless this message says its
				// publisher ended it.
				let ended: BTreeSet<&Broadcast<I>> = (changes.iter())
					.filter(|(_, change)| *change == Change::Ended)
					.map(|(broadcast, _)| broadcast)
					.collect();
				diff.extend(
					(known.items.keys())
						.filter(|broadcast| !heard.items.contains_key(*broadcast))
						.map(|broadcast| match ended.contains(broadcast) {
							true => (broadcast.clone(), Change::Ended),
							false => (broadcast.clone(), Change::Lost),
						}),
				);
				// An identical live claim across a gap can release a hold farther
				// downstream, even when this relay has no hold of its own.
				if gap {
					diff.extend(changes.into_iter().filter(
						|(broadcast, change)| matches!(change, Change::Live(claim) if known.items.get(broadcast) == Some(claim)),
					));
				}
				visited = heard.items.len() + known.items.len();
				diff
			}
		};
		self.count(visited);
		// The newest copy supplies the origin's announcement. Until the selected
		// neighbour has this revision it cannot attest to the new measurements.
		let mut changes = changes;
		if !selected {
			for (_, change) in &mut changes {
				if let Change::Live(claim) = change {
					claim.hops = None;
					claim.min_rtt = None;
				}
			}
		}
		let known = self.known.get_mut(&origin).expect("known");
		known.floor = known.floor.max(floor);
		let restated = self.publish(origin, changes);
		self.restate_batch(restated);
		Ok(())
	}

	/// A change to what we forward can change which neighbours disagree.
	fn compare_copies(&mut self, origin: NodeName, changes: &[(Broadcast<I>, Change<A>)]) {
		let Some(offers) = self.heard.get(&origin) else { return };
		self.count(offers.len().saturating_mul(changes.len()));
		let Some(known) = self.known.get_mut(&origin) else {
			return;
		};
		for (via, heard) in offers {
			for (broadcast, _) in changes {
				known.compare(*via, broadcast, heard.items.get(broadcast));
			}
		}
	}

	fn update_holders(&mut self, origin: NodeName) {
		if self.stale.contains(&origin) {
			let held: Vec<N> = self.sent_to.get(&origin).into_iter().flatten().copied().collect();
			for peer in held {
				self.advertise_to(origin, peer);
			}
		}
	}

	fn forward_claims(&mut self, origin: NodeName, changes: &[(Broadcast<I>, Change<A>)], floor: Rev, existed: Held) {
		for &peer in self.sent_to.get(&origin).into_iter().flatten() {
			self.visit();
			let queued = Queued {
				existed: existed.clone(),
				..Queued::new(Msg::Claims {
					origin,
					changes: changes.to_vec(),
					floor,
				})
			};
			self.out.push((peer, queued));
		}
	}

	/// Refresh only path observations. The selected neighbour's copy already carries
	/// the origin's contribution, so a routing neighbour must add the route separately.
	fn refresh_measurements(&mut self, origin: NodeName, via: N, touched: BTreeSet<Broadcast<I>>) {
		self.count(touched.len());
		let Some(known) = self.known.get_mut(&origin) else {
			return;
		};
		let heard = &self.heard[&origin][&via];
		let mut changes = Vec::new();
		for broadcast in touched {
			let Some(claim) = known.items.get_mut(&broadcast) else {
				continue;
			};
			let copy = heard
				.items
				.get(&broadcast)
				.filter(|_| heard.floor >= known.revisions[&broadcast]);
			let hops = copy.and_then(|c| c.hops);
			let min_rtt = copy.and_then(|c| c.min_rtt);
			if (claim.hops, claim.min_rtt) != (hops, min_rtt) {
				claim.hops = hops;
				claim.min_rtt = min_rtt;
				self.dirty.insert(broadcast.clone());
				changes.push((broadcast, Change::Live(claim.clone())));
			}
		}
		if changes.is_empty() {
			return;
		}
		let floor = known.floor;
		self.compare_copies(origin, &changes);
		self.update_holders(origin);
		self.forward_claims(origin, &changes, floor, Held::Uniform(true));
	}

	/// Apply `changes` to this node's view of `origin` and pass them, with its floor, to
	/// every neighbour it offers `origin` to. Returns any adopted copies newly held by an
	/// end in `changes` for the caller to restate.
	#[must_use]
	fn publish(&mut self, origin: NodeName, changes: Vec<(Broadcast<I>, Change<A>)>) -> Vec<(Broadcast<I>, Change<A>)> {
		// A withdrawal goes after every other route that started before it, so a claim
		// moving to another node, such as this node's other identity, arrives before it
		// leaves, at every hop it is forwarded. `origin`'s own route stays for the drain:
		// its floor already moved, so one that starts now would bring the change twice.
		let withdraws = (changes.iter()).any(|(_, change)| !matches!(change, Change::Live(_)));
		if withdraws && self.sent_to.contains_key(&origin) {
			self.advertise_stale(Some(origin));
		}
		// A neighbour that holds `origin`'s route hears what changed of it before another
		// claim of it: an upstream loses a route that turned marked, and any other neighbour
		// hears the mark, so neither passes the claim on as unmarked. Only a start brings
		// claims, and a neighbour that holds the route gets no start, so this can go now.
		self.update_holders(origin);
		let own = self.is_self(origin);
		let known = self.known.entry(origin).or_default();
		let floor = known.floor;
		let mut claimed = Vec::new();
		let mut unclaimed = Vec::new();
		let mut lost = Vec::new();
		let mut ended = Vec::new();
		// What each claim this message lost was a copy of, and at which epoch.
		let mut gone = Vec::new();
		// Whether each claim was known before its change, as every neighbour sent `origin`'s
		// claims holds it.
		let mut existed = Vec::with_capacity(changes.len());
		for (broadcast, change) in &changes {
			// The same claim again shows what it did, unless `unhold` below lets it go.
			let changed;
			match change {
				Change::Live(claim) => {
					if !own {
						known.revise(broadcast, true);
					}
					let was = known.items.insert(broadcast.clone(), claim.clone());
					existed.push(was.is_some());
					changed = was.as_ref() != Some(claim);
					match was {
						// `unhold` below files it again, unless its chain now names its announcer.
						Some(was) => self.copies.remove(broadcast, of(&was, origin), Holder::Origin(origin)),
						None => claimed.push(broadcast.clone()),
					}
					self.ended.remove(broadcast);
				}
				Change::Ended | Change::Lost => {
					known.revise(broadcast, false);
					let was = known.items.remove(broadcast);
					existed.push(was.is_some());
					// An end reaches a claim already lost, which waits to go offline.
					changed = was.is_some() || *change == Change::Ended;
					if let Some(claim) = was {
						unclaimed.push(broadcast.clone());
						let by = of(&claim, origin);
						self.copies.remove(broadcast, by, Holder::Origin(origin));
						match change {
							Change::Ended => ended.push((broadcast.clone(), by, claim.item.epoch())),
							_ => gone.push((broadcast.clone(), by, claim.item.epoch())),
						}
						// `restate` keeps its own claim's source.
						if *change == Change::Lost && !own {
							lost.push((broadcast.clone(), claim));
						}
					}
					if *change == Change::Ended {
						self.ended.insert(broadcast.clone());
					}
				}
			}
			if changed {
				self.dirty.insert(broadcast.clone());
			}
		}
		if !own {
			self.compare_copies(origin, &changes);
		}
		for (broadcast, claim) in lost {
			self.drop_claim(broadcast, origin, claim, None);
		}
		for broadcast in &claimed {
			self.claim(broadcast, origin);
		}
		for broadcast in &unclaimed {
			self.unsignal_claim(origin, broadcast);
			self.unclaim(broadcast, origin);
		}
		// Even with nothing changed: the floor alone outranks an older copy elsewhere.
		let existed = match existed.as_slice() {
			[] => Held::Uniform(false),
			[held] => Held::Uniform(*held),
			_ => Held::Each(existed.into()),
		};
		self.forward_claims(origin, &changes, floor, existed);
		// The late end of a copy already held back says nothing new.
		let ended: Vec<(Broadcast<I>, Of, u64)> = (ended.into_iter())
			.filter(|(broadcast, of, epoch)| {
				let held = self.withdrawn.get(broadcast).and_then(|held| held.get(of));
				!held.is_some_and(|ended| ended.origins.contains(&origin) && *epoch <= ended.epoch)
			})
			.collect();
		for (broadcast, change) in &changes {
			let now = match change {
				Change::Live(claim) => Some(claim),
				Change::Ended | Change::Lost => None,
			};
			self.unhold(broadcast, Holder::Origin(origin), now);
		}
		// Its publisher ended the claim: every copy of it standing now is stale, and this
		// node's own, taken across a grant from one, ends with it.
		let mut restated = Vec::new();
		if ended.is_empty() {
			return restated;
		}
		let gone = Lost::new(gone);
		for (broadcast, of, epoch) in &ended {
			for held in self.withdraw(origin, broadcast, *of, *epoch, &gone) {
				if self.givers.contains_key(&held) {
					restated.push((held, Change::Ended));
				}
			}
		}
		restated
	}

	/// Hold back each copy standing now of the claim of `broadcast` its publisher ended,
	/// `ended`, at no newer than `epoch`, at every path a copy is presented at: at or below
	/// the ended one's path, lowered by as many segments. Returns the broadcasts where
	/// any stands. `lost` are the claims the same message lost: a copy among them ends with
	/// the claim, held back or not.
	///
	/// The end reaches only where its own presentation does: a claimant, such as a scoped
	/// neighbour's adopter, may present a claim whose prefix lies outside what it may claim,
	/// so the prefix alone would let it end copies anywhere under it.
	///
	/// The end spares, at and below each path where `origin`, which ended it, still files
	/// a copy that stands, the copies at that filing's epoch: the claim is filed there
	/// too, as one origin's handles scoped to `room` and `room/a/b` file one claim at
	/// both, so those are copies of a filing that has not ended. Should `origin` end that
	/// filing later, its own end holds them back then. A copy this node adopted as
	/// presented at a prefix it asked for is no filing of its own (`Self::files`).
	fn withdraw(
		&mut self,
		origin: NodeName,
		broadcast: &Broadcast<I>,
		ended: Of,
		epoch: u64,
		lost: &Lost<I>,
	) -> Vec<Broadcast<I>> {
		let (path, identity) = broadcast;
		let (announcer, above) = ended;
		let depth = path.parts().count();
		let base = usize::try_from(above).ok().and_then(|above| depth.checked_sub(above));
		let Some((base, prefix)) = base.and_then(|base| Some((base, path.head(base)?))) else {
			return Vec::new();
		};
		let claim: Presented<I> = (identity.clone(), announcer, prefix);
		// Who holds a copy at each path it may stand at. Beneath the ended one's path every
		// copy is presented below its own prefix, so the index has each that stands.
		let mut copies: BTreeMap<Path, Vec<Holder<N>>> = (self.copies.0.get(&claim).into_iter())
			.flat_map(|paths| below(paths, path))
			.map(|(at, holders)| (at.clone(), holders.iter().copied().collect()))
			.collect();
		// A copy this message lost has no holder left to find it by.
		if let Some(paths) = lost.copies.get(&claim) {
			for at in within_set(paths, path) {
				copies.entry(at.clone()).or_default();
			}
		}
		let claimants = (self.claimants.get(path).and_then(|claims| claims.get(identity)))
			.into_iter()
			.flatten()
			.map(|origin| Holder::Origin(*origin));
		let givers = (self.givers.get(broadcast).into_iter().flatten()).map(|(peer, _)| Holder::Peer(*peer));
		copies.insert(path.clone(), claimants.chain(givers).collect());
		self.count(copies.values().map(|holders| 1 + holders.len()).sum());
		let copy_of = |at: &Path| (announcer, (at.parts().count() - base) as u64);
		// The epoch of the claim `origin` still files and shows at `at`.
		let filed = |at: Path| {
			let here = (at, identity.clone());
			let claim = self.held_by(&here, Holder::Origin(origin))?;
			let standing = of(claim, origin) == copy_of(&here.0) && claim.item.epoch() <= epoch;
			let standing = standing && !self.stale_copy(&here, claim, Holder::Origin(origin));
			(standing && self.files(origin, &here, claim)).then(|| claim.item.epoch())
		};
		// The deepest such filing at or above each path spares the copies there at its epoch.
		let spared: Vec<Option<u64>> = (copies.keys())
			.map(|at| {
				(depth..=at.parts().count())
					.rev()
					.find_map(|parts| filed(at.head(parts)?))
			})
			.collect();
		let mut held = Vec::new();
		for ((at, mut holders), spared) in copies.into_iter().zip(spared) {
			let of = copy_of(&at);
			let copy = |by: Of, at_epoch: u64| by == of && at_epoch <= epoch && Some(at_epoch) != spared;
			let here = (at, identity.clone());
			// The reader there showed a copy, a claim that stands, or one that went with this
			// end: a lost claim that was no copy of the ended one waits out the debounce.
			let gone = lost.at.get(&here).map(|(by, at_epoch)| copy(*by, *at_epoch));
			holders.retain(|holder| {
				self.held_by(&here, *holder).is_some_and(|claim| {
					!holder.announced(claim, self.me.relay)
						&& holder.of(claim).is_some_and(|by| copy(by, claim.item.epoch()))
				})
			});
			if holders.is_empty() {
				// Nothing left to hold back, but the copy lost here ends with its claim.
				if gone == Some(true) {
					self.ended.insert(here.clone());
					self.dirty.insert(here);
				}
				continue;
			}
			let record = self.withdrawn.entry(here.clone()).or_default();
			let record = record.entry(of).or_insert_with(|| Ended {
				epoch,
				origins: BTreeSet::new(),
				peers: BTreeSet::new(),
			});
			record.epoch = record.epoch.max(epoch);
			for holder in holders {
				record.hold(holder);
				self.copies.remove(&here, of, holder);
			}
			if gone != Some(false) {
				self.ended.insert(here.clone());
			}
			self.dirty.insert(here.clone());
			held.push(here);
		}
		held
	}

	/// The claim of `broadcast` that `holder` holds.
	fn held_by(&self, broadcast: &Broadcast<I>, holder: Holder<N>) -> Option<&Claim<A>> {
		match holder {
			Holder::Origin(origin) => self.known.get(&origin)?.items.get(broadcast),
			Holder::Peer(peer) => self.givers.get(broadcast)?.get(&peer),
		}
	}

	/// Whether `origin` files `claim` of `broadcast` at its path rather
	/// than only a broader claim presented there. This node's own copy given by
	/// neighbours is filed when a giver of the same claim, not held back, gave it inside a
	/// prefix this node asked it for, where a claim stands for itself; one given only at a
	/// prefix asked for may be a broader claim lowered to it. A neighbour gone takes what
	/// it was asked with it.
	fn files(&self, origin: NodeName, broadcast: &Broadcast<I>, claim: &Claim<A>) -> bool {
		if !self.is_self(origin) || claim.item.above() == 0 || !self.sources.contains_key(broadcast) {
			return true;
		}
		let by = of(claim, origin);
		(self.givers.get(broadcast).into_iter().flatten()).any(|(peer, given)| {
			let asked = self.peers.get(peer).map(|peer| &peer.asked);
			given_of(given) == Some(by)
				&& given.item.above() == claim.item.above()
				&& given.item.epoch() == claim.item.epoch()
				&& !self.stale_copy(broadcast, given, Holder::Peer(*peer))
				&& asked.is_some_and(|asked| !asked.contains_key(&broadcast.0))
		})
	}

	/// `holder` now holds `now` of `broadcast`. It lets go of each ended claim that is no
	/// longer a copy of, another announcer's claim, a newer epoch, or none, and an ended
	/// claim no copy of stands any more is forgotten. What it holds that no end holds back
	/// is live, for a later end to find. A claimant's copy let go shows again.
	fn unhold(&mut self, broadcast: &Broadcast<I>, holder: Holder<N>, now: Option<&Claim<A>>) {
		let by = now.and_then(|claim| Some((holder.of(claim)?, claim.item.epoch())));
		let (mut stale, mut freed) = (false, false);
		if let Some(held) = self.withdrawn.get_mut(broadcast) {
			held.retain(|of, ended| {
				match by.is_some_and(|(by, epoch)| by == *of && epoch <= ended.epoch) {
					true => stale |= ended.holds(holder),
					false => {
						freed |= ended.holds(holder);
						ended.release(holder);
					}
				}
				!(ended.origins.is_empty() && ended.peers.is_empty())
			});
			if held.is_empty() {
				self.withdrawn.remove(broadcast);
			}
		}
		if freed && matches!(holder, Holder::Origin(_)) {
			self.dirty.insert(broadcast.clone());
		}
		if let Some((by, _)) = by
			&& !stale && !now.is_some_and(|claim| holder.announced(claim, self.me.relay))
		{
			self.copies.insert(broadcast, by, holder);
		}
	}

	/// Whether `claim` of `broadcast`, held by `holder`, is a copy of a claim its publisher
	/// ended that stood when the end arrived ([`Ended`]): it would show a moment before its
	/// own end arrives by its own way.
	fn stale_copy(&self, broadcast: &Broadcast<I>, claim: &Claim<A>, holder: Holder<N>) -> bool {
		let Some(held) = self.withdrawn.get(broadcast) else {
			return false;
		};
		(holder.of(claim).and_then(|by| held.get(&by)))
			.is_some_and(|ended| ended.holds(holder) && claim.item.epoch() <= ended.epoch)
	}

	fn claim(&mut self, broadcast: &Broadcast<I>, origin: NodeName) {
		let (path, identity) = broadcast;
		let origins = (self.claimants.entry(path.clone()).or_default())
			.entry(identity.clone())
			.or_default();
		if !origins.insert(origin) {
			return;
		}
		// The claimant it now shares the broadcast with ranks it too. One a neighbour is shown
		// alone is ranked as it is told.
		if origins.len() >= 2 {
			let other = (origins.len() == 2).then(|| *origins.iter().find(|other| **other != origin).expect("another"));
			for origin in std::iter::once(origin).chain(other) {
				self.rank(origin, broadcast, true);
			}
		}
	}

	/// `claimant` lost its claim of `broadcast`, which `source` gave this node if its own.
	fn drop_claim(&mut self, broadcast: Broadcast<I>, claimant: NodeName, claim: Claim<A>, source: Option<Source<N>>) {
		// It keeps the mark of the route it came on, which no neighbour it is shown to
		// knows of.
		let routed = !self.is_self(claimant) && self.marks.contains(&claimant);
		let claim = Claim {
			unavailable: true,
			marked: claim.marked || routed,
			..claim
		};
		let gone = Gone {
			claimant,
			claim,
			source,
		};
		// A claimant that lost it twice before anyone was shown so lost the latest.
		self.dropped.entry(broadcast).or_default().insert(claimant, gone);
	}

	fn unclaim(&mut self, broadcast: &Broadcast<I>, origin: NodeName) {
		let (path, identity) = broadcast;
		let Some(claims) = self.claimants.get_mut(path) else {
			return;
		};
		let Some(origins) = claims.get_mut(identity) else {
			return;
		};
		if !origins.remove(&origin) {
			return;
		}
		if origins.is_empty() {
			claims.remove(identity);
			if claims.is_empty() {
				self.claimants.remove(path);
			}
		}
		self.rank(origin, broadcast, false);
	}

	/// File `broadcast` among the ones `origin`'s rank reaches, or not.
	fn rank(&mut self, origin: NodeName, broadcast: &Broadcast<I>, ranked: bool) {
		self.visit();
		match ranked {
			true => {
				self.ranked.entry(origin).or_default().insert(broadcast.clone());
			}
			false => {
				if let Some(set) = self.ranked.get_mut(&origin) {
					set.remove(broadcast);
					if set.is_empty() {
						self.ranked.remove(&origin);
					}
				}
			}
		}
	}

	/// File `broadcast` among the ones each of its claimants' ranks reaches.
	fn rank_all(&mut self, broadcast: &Broadcast<I>) {
		let (path, identity) = broadcast;
		let origins = self.claimants.get(path).and_then(|claims| claims.get(identity));
		for origin in origins.into_iter().flatten() {
			self.visit();
			let ranked = self.ranked.entry(*origin).or_default();
			if !ranked.contains(broadcast) {
				ranked.insert(broadcast.clone());
			}
		}
	}

	/// Whether two or more nodes claim `broadcast`.
	fn shared(&self, (path, identity): &Broadcast<I>) -> bool {
		let origins = self.claimants.get(path).and_then(|claims| claims.get(identity));
		origins.is_some_and(|origins| origins.len() >= 2)
	}

	/// Whether an endpoint or scoped neighbour is shown the claims at `path`: one asks at
	/// or above it, or below it, where the most specific claim above is presented.
	fn watched(&self, path: &Path) -> bool {
		self.under.contains_key(path) || heads(path).any(|above| self.askers.contains_key(above))
	}

	/// Apply several endpoint or scoped-grant batches together, assigning at most one
	/// revision per changed claimant across them all (or up to three revisions on
	/// simultaneous opposite-direction moves/takeovers between `me` and `me_marked`).
	/// Validates every batch before mutating `given`/`givers` so an error leaves no
	/// half-applied state.
	pub(super) fn adopt_many(
		&mut self,
		batches: impl IntoIterator<Item = (N, Vec<(Broadcast<I>, Change<A>)>)>,
	) -> Result<(), Error> {
		let batches: Vec<_> = batches.into_iter().collect();
		for (from, changes) in &batches {
			self.check_adopt(*from, changes)?;
		}
		for (_, changes) in &batches {
			self.settle(changes);
		}
		let mut touched = BTreeMap::new();
		for (from, changes) in batches {
			self.apply_adopt(from, changes, &mut touched);
		}
		self.restate_batch(touched);
		self.done();
		Ok(())
	}

	/// Claims from an endpoint or across a scoped grant become this node's own.
	fn adopt(&mut self, from: N, changes: Vec<(Broadcast<I>, Change<A>)>) -> Result<(), Error> {
		self.check_adopt(from, &changes)?;
		let mut touched = BTreeMap::new();
		self.apply_adopt(from, changes, &mut touched);
		self.restate_batch(touched);
		Ok(())
	}

	/// Verify that `from` is a known neighbour, every path in `changes` falls within what
	/// this node asked it for, and `changes` is well-built.
	fn check_adopt(&self, from: N, changes: &[(Broadcast<I>, Change<A>)]) -> Result<(), Error> {
		let peer = self.peers.get(&from).ok_or(Error::UnknownNeighbor)?;
		// A claim may arrive alone. Look up its ancestors in the live requests
		// without copying every requested prefix for each claim.
		if changes
			.iter()
			.any(|((path, _), _)| !heads(path).any(|head| peer.asked.contains_key(head)))
		{
			return Err(Error::Unasked);
		}
		if !well_built(changes) {
			return Err(Error::Malformed);
		}
		Ok(())
	}

	/// Record `from`'s validated claim changes in `given`/`givers` and queue every touched
	/// broadcast for a single batched restatement.
	fn apply_adopt(
		&mut self,
		from: N,
		changes: Vec<(Broadcast<I>, Change<A>)>,
		touched: &mut BTreeMap<Broadcast<I>, Change<A>>,
	) {
		for (broadcast, change) in changes {
			self.visit();
			let mut baseline = None;
			let change = match change {
				Change::Live(claim) if !takes(&claim.chain, self.me.relay, self.forwards) => {
					if let Some(log) = &mut self.log {
						log.looped += 1;
					}
					Change::Lost
				}
				Change::Live(claim) if !claim.can_cross(&self.peers[&from].port) => Change::Lost,
				Change::Live(claim) => {
					let peer = &self.peers[&from];
					let had = peer.given(&broadcast).map(|had| precedence(&had.item));
					// Adopted before anything reads its mark, which the link it came over may set.
					baseline = claim.min_rtt;
					let mut claim = claim.adopted(self.me.relay, self.forwards, &peer.port).expect("taken");
					if self.forwards && peer.port.client() {
						claim.chain.rotate_right(1);
					}
					// Unavailable is only ever news of a run this neighbour gave before: one first
					// seen unavailable, which nothing can serve, is not there until it is
					// available. A neighbour that moved to it no longer gives the run it gave.
					if claim.unavailable && had != Some(precedence(&claim.item)) {
						if had.is_none() {
							continue;
						}
						// A routing neighbour needs the replacement's announce ID so a
						// later explicit end can retire it. Other neighbours keep the
						// original offline handoff behavior.
						let owner = if claim.marked { self.me_marked } else { self.me };
						match self.sent_to.contains_key(&owner) {
							true => Change::Live(claim),
							false => Change::Lost,
						}
					} else {
						Change::Live(claim)
					}
				}
				change => change,
			};
			let peer = self.peers.get_mut(&from).expect("a neighbour");
			match change {
				Change::Live(claim) => {
					let claims = peer.given.entry(broadcast.0.clone()).or_default();
					// Keep the pre-link baseline for a later refresh, even while the link is unknown.
					let mut given = claim.clone();
					given.min_rtt = baseline;
					claims.insert(broadcast.1.clone(), given);
					let givers = self.givers.entry(broadcast.clone()).or_default();
					let holder = Holder::Peer(from);
					if let Some(was) = givers.insert(from, claim.clone()).and_then(|was| given_of(&was)) {
						self.copies.remove(&broadcast, was, holder);
					}
					self.unhold(&broadcast, holder, Some(&claim));
					touched.insert(broadcast, Change::Lost);
				}
				cause => {
					if let Some(claims) = peer.given.get_mut(&broadcast.0)
						&& claims.remove(&broadcast.1).is_some()
					{
						if claims.is_empty() {
							peer.given.remove(&broadcast.0);
						}
						self.ungive(&broadcast, from);
						touched.insert(broadcast, cause);
					} else if cause == Change::Ended {
						// An explicit end may arrive after an unavailable copy was already
						// dropped. Keep it for the reader and any exports still held here.
						self.ended.insert(broadcast.clone());
						self.dirty.insert(broadcast.clone());
						touched.insert(broadcast, Change::Ended);
					}
				}
			}
		}
	}

	fn ungive(&mut self, broadcast: &Broadcast<I>, peer: N) {
		let holder = Holder::Peer(peer);
		if let Some(givers) = self.givers.get_mut(broadcast) {
			if let Some(was) = givers.remove(&peer).and_then(|was| given_of(&was)) {
				self.copies.remove(broadcast, was, holder);
			}
			if givers.is_empty() {
				self.givers.remove(broadcast);
			}
		}
		self.unhold(broadcast, holder, None);
	}

	/// Announce the cheapest claim any neighbour gave this node for each broadcast in
	/// `items`, or withdraw it for its `cause` when none is left, assigning one revision
	/// per changed claimant (`me` and `me_marked`) across the whole batch (or up to three
	/// revisions when a batch moves or replaces claims in both directions between `me` and
	/// `me_marked`, preserving arrival-before-departure).
	///
	/// Recomputes from current `givers`, `withdrawn`, and `known` before each claimant
	/// revision so copies held by `withdraw` during one claimant's `publish` are never
	/// republished from a stale snapshot.
	fn restate_batch(&mut self, items: impl IntoIterator<Item = (Broadcast<I>, Change<A>)>) {
		let mut pending: BTreeMap<Broadcast<I>, Change<A>> = BTreeMap::new();
		for (broadcast, cause) in items {
			pending
				.entry(broadcast)
				.and_modify(|existing| {
					if cause == Change::Ended {
						*existing = Change::Ended;
					}
				})
				.or_insert(cause);
		}
		type PendingChanges<I, A> = BTreeMap<NodeName, Vec<(Broadcast<I>, Change<A>)>>;
		while !pending.is_empty() {
			let mut live: PendingChanges<I, A> = BTreeMap::new();
			let mut gone: PendingChanges<I, A> = BTreeMap::new();
			let mut dropped: BTreeMap<(NodeName, Broadcast<I>), Claim<A>> = BTreeMap::new();

			for (broadcast, cause) in &pending {
				let held_me = self.known.get(&self.me).and_then(|known| known.items.get(broadcast));
				let held_marked = self
					.known
					.get(&self.me_marked)
					.and_then(|known| known.items.get(broadcast));
				let was_held = |claim: &Claim<A>| {
					[held_me, held_marked]
						.into_iter()
						.flatten()
						.any(|held| held.item == claim.item && held.marked == claim.marked)
				};
				let candidates: Vec<_> = (self.givers.get(broadcast).into_iter().flatten())
					.filter(|(peer, claim)| !self.stale_copy(broadcast, claim, Holder::Peer(**peer)))
					.map(|(&peer, claim)| {
						self.visit();
						// A claim from a neighbour that sent GOAWAY, or is stale, is draining from here
						// on. Applied here rather than kept on the claim, so being live again
						// restores it without waiting for the neighbour to announce it again.
						let mut claim = claim.clone();
						claim.draining |= self.peers.get(&peer).is_some_and(Peer::demoted);
						// The same for one that refused what was asked of it.
						claim.unavailable |= self.lead_to(peer, broadcast, &broadcast.0, None) == Lead::Shut;
						(claim, peer)
					})
					.collect();
				let order = |(claim, peer): &(Claim<A>, N)| {
					let owner = match claim.marked {
						true => self.me_marked,
						false => self.me,
					};
					(
						precedence(&claim.item),
						claim.unavailable,
						claim_order(claim, None, owner),
						*peer,
					)
				};
				let available = candidates
					.iter()
					.filter(|(claim, _)| !claim.unavailable)
					.min_by_key(|pair| order(pair));
				let unavailable = candidates
					.iter()
					.filter(|(claim, _)| claim.unavailable)
					.min_by_key(|pair| order(pair));
				let cheapest = match (available, unavailable) {
					(Some(available), Some(unavailable))
						if was_held(&unavailable.0)
							&& precedence(&unavailable.0.item) < precedence(&available.0.item) =>
					{
						Some(unavailable.clone())
					}
					(Some(available), _) => Some(available.clone()),
					(None, Some(unavailable)) => Some(unavailable.clone()),
					(None, None) => None,
				};

				match cheapest {
					Some((claim, peer)) => {
						let giver = self.peers.get(&peer);
						let local = giver.is_some_and(|giver| giver.port.local);
						let tag = giver.and_then(|giver| giver.tag);
						let source = Source { peer, tag, local };
						let was = self.sources.insert(broadcast.clone(), source);
						let (owner, other, held_owner, held_other) = match claim.marked {
							true => (self.me_marked, self.me, held_marked, held_me),
							false => (self.me, self.me_marked, held_me, held_marked),
						};
						let need_live = held_owner != Some(&claim);
						let need_gone = held_other.is_some();
						if !need_live && !need_gone {
							if was != Some(source) || !self.refused.is_empty() {
								// The source alone moved, which a scoped neighbour must hear of. Or
								// another way to the claim did, which may be the only one to a part
								// of it.
								self.dirty.insert(broadcast.clone());
							} else if let Some(log) = &mut self.log {
								// Another way to the claim did, which only a request follows.
								log.broadcasts.insert(broadcast.clone());
							}
							continue;
						}
						if need_live {
							live.entry(owner)
								.or_default()
								.push((broadcast.clone(), Change::Live(claim)));
						}
						if need_gone {
							gone.entry(other).or_default().push((broadcast.clone(), Change::Lost));
						}
					}
					None => {
						if held_me.is_none() && held_marked.is_none() {
							self.sources.remove(broadcast);
							continue;
						}
						for (id, held) in [(self.me, held_me), (self.me_marked, held_marked)] {
							let Some(was) = held else {
								continue;
							};
							if *cause == Change::Lost {
								dropped.insert((id, broadcast.clone()), was.clone());
							}
							gone.entry(id).or_default().push((broadcast.clone(), cause.clone()));
						}
					}
				}
			}

			// Preserve arrival-before-departure when a claim moves between `me` and
			// `me_marked`, or when a replacement identity takes over the same path on the
			// other claimant. In the common case (no simultaneous opposite-direction
			// move/takeover), ordering the destination claimant first keeps both its live
			// updates and withdrawals in one revision and one ANNOUNCE_FLOOR per claimant.
			let has_path = |list: Option<&Vec<(Broadcast<I>, Change<A>)>>, paths: &BTreeSet<&Path>| {
				list.is_some_and(|changes| changes.iter().any(|((path, _), _)| paths.contains(path)))
			};
			let live_paths = |id: NodeName| -> BTreeSet<&Path> {
				live.get(&id).into_iter().flatten().map(|((path, _), _)| path).collect()
			};
			let marked_first = has_path(gone.get(&self.me), &live_paths(self.me_marked));
			let unmarked_first = has_path(gone.get(&self.me_marked), &live_paths(self.me));

			let step = if marked_first && unmarked_first {
				[self.me, self.me_marked]
					.into_iter()
					.find_map(|id| live.remove(&id).map(|changes| (id, changes, true)))
			} else {
				let order = match marked_first {
					true => [self.me_marked, self.me],
					false => [self.me, self.me_marked],
				};
				order.into_iter().find_map(|id| {
					let mut changes = live.remove(&id).unwrap_or_default();
					if let Some(removed) = gone.remove(&id) {
						changes.extend(removed);
					}
					(!changes.is_empty()).then_some((id, changes, false))
				})
			};

			let Some((id, changes, live_only)) = step else {
				break;
			};

			// Keep in `pending` any broadcast that still needs an update after this step.
			let mut keep = BTreeSet::new();
			for remaining in live.values().chain(gone.values()) {
				for (broadcast, _) in remaining {
					keep.insert(broadcast.clone());
				}
			}
			if !live_only {
				for (broadcast, change) in &changes {
					if *change == Change::Ended {
						self.sources.remove(broadcast);
					} else if *change == Change::Lost
						&& let Some(was) = dropped.remove(&(id, broadcast.clone()))
					{
						let source = self.sources.remove(broadcast);
						self.drop_claim(broadcast.clone(), id, was, source);
					}
				}
			}

			pending.retain(|broadcast, _| keep.contains(broadcast));
			let extra = self.revise_batch(id, changes);
			for (broadcast, cause) in extra {
				pending
					.entry(broadcast)
					.and_modify(|existing| {
						if cause == Change::Ended {
							*existing = Change::Ended;
						}
					})
					.or_insert(cause);
			}
		}
	}

	/// Change the claims this node announces under its identity `id`, at one new revision.
	/// Returns any adopted copies newly held by an end in `changes`.
	#[must_use]
	fn revise_batch(
		&mut self,
		id: NodeName,
		changes: Vec<(Broadcast<I>, Change<A>)>,
	) -> Vec<(Broadcast<I>, Change<A>)> {
		let rev = self.revs.get(&id).copied();
		if rev.is_none() {
			// Its first claim: the route starts, and brings the claim with it.
			self.stale.insert(id);
		}
		let rev = rev.unwrap_or_default() + 1;
		self.revs.insert(id, rev);
		self.known.entry(id).or_default().floor = rev;
		let restated = self.publish(id, changes);
		#[cfg(test)]
		self.history.entry(id).or_default().push(self.known[&id].items.clone());
		restated
	}

	// --- Requests ---

	/// The forwarding node a request for `broadcast` names from here: the closest claim of
	/// its tier (`Self::tier`), as a neighbour asking for its path is shown. `None` fails it
	/// closed while no claim of the tier is available.
	pub fn pick(&self, broadcast: &Broadcast<I>) -> Option<NodeName> {
		self.pick_for(broadcast, None)
	}

	/// Whether [`Self::pick`] fails a request for `broadcast` because no claim of its
	/// known tier is available, as when a newer epoch no route reaches outranks the rest,
	/// rather than because it knows no claim of the tier.
	pub(crate) fn blocks(&self, (path, identity): &Broadcast<I>) -> bool {
		let tier = self.tier(path, identity, ancestors(path).rev());
		let open = Open { path, asker: None };
		!tier.is_empty() && self.resolve(identity, &tier, |_, _| true, Some(open)).is_none()
	}

	/// Rank before excluding the asker's ways, just as for a claim that is unavailable.
	/// The origin can serve any other way of that precedence, even when the closest
	/// claimant leads back to the asker.
	pub(crate) fn blocks_for(&self, broadcast: &Broadcast<I>, keys: &BTreeSet<N>) -> bool {
		let Some(port) = keys.first().and_then(|key| self.peers.get(key)).map(|peer| &peer.port) else {
			return self.blocks(broadcast);
		};
		let (path, identity) = broadcast;
		let tier = self.tier(path, identity, ancestors(path).rev());
		!tier.is_empty()
			&& !tier.iter().any(|(from, at)| {
				self.ways(&(from.clone(), identity.clone())).iter().any(|way| {
					let (via, local) = match way.next {
						Next::Local(via) => (via, self.peers[&via].port.local),
						Next::Via(via) => (via, false),
					};
					precedence(&way.claim.item) == *at
						&& !keys.contains(&via)
						&& !(port.upstream && way.claim.marked)
						&& (!port.view_local || local)
				})
			})
	}

	/// As [`Self::pick`], for a request `asker` sent: the closest claim of the tier among
	/// those `asker` may be told (`Self::tellable`), so a request follows the claim its
	/// sender was shown rather than a closer one it may never follow. One that has a way comes
	/// before a closer one that has none.
	pub(crate) fn pick_for(&self, broadcast: &Broadcast<I>, asker: Option<N>) -> Option<NodeName> {
		if let Standing::Open { origin, .. } = self.standing(broadcast, asker) {
			return Some(origin);
		}
		let (path, identity) = broadcast;
		let tier = self.tier(path, identity, ancestors(path).rev());
		let admit = |origin: NodeName, from: &Path| {
			asker.is_none_or(|asker| self.tellable(asker, origin, &(from.clone(), identity.clone())))
		};
		self.resolve(identity, &tier, admit, None).map(|(origin, ..)| origin)
	}

	/// What a request at `path` naming no Identity chooses among: each Identity claiming the
	/// longest prefix that covers it, of the claims `asker` may follow, with the claimant
	/// [`Self::pick_for`] chooses, or `named` alone if it names a node.
	///
	/// It looks at no more than [`MAX_ANYCAST`] claims, so what one request costs has a bound
	/// however many claim a path.
	pub(super) fn covering(&self, path: &Path, named: Option<NodeName>, asker: Option<N>) -> BTreeMap<I, NodeName> {
		let found = self.covering_claims(path, named, asker).into_iter();
		found
			.filter_map(|(identity, claims)| {
				let origin = named.or_else(|| {
					let tier = self.tier(path, &identity, ancestors(path).rev());
					let tellable = |origin: NodeName, from: &Path| {
						asker.is_none_or(|asker| self.tellable(asker, origin, &(from.clone(), identity.clone())))
					};
					let among = |from| {
						(claims.iter())
							.filter(move |(at, ..)| at == from)
							.map(|(_, origin, claim)| (*origin, *claim))
							.filter(move |(origin, _)| tellable(*origin, from))
					};
					self.resolve_among(&identity, &tier, among, Some(Open { path, asker }))
						.map(|(origin, ..)| origin)
				})?;
				Some((identity, origin))
			})
			.collect()
	}

	/// The claims [`Self::covering`] chooses among.
	fn covering_claims(&self, path: &Path, named: Option<NodeName>, asker: Option<N>) -> Covering<'_, I, A> {
		let mut longest = 0;
		let mut found = BTreeMap::<I, Vec<_>>::new();
		let mut left = MAX_ANYCAST;
		for from in ancestors(path).rev() {
			let depth = from.parts().count() as u64;
			// Every claim filed from here up is of a shorter prefix.
			if !found.is_empty() && depth < longest {
				break;
			}
			for (identity, origins) in self.claimants.get(&from).into_iter().flatten() {
				let broadcast = (from.clone(), identity.clone());
				for &origin in origins {
					// Ahead of any filter, as a claim passed over costs as much.
					let Some(rest) = left.checked_sub(1) else {
						return found;
					};
					left = rest;
					let Some(claim) = self.claim_of(origin, &broadcast) else {
						continue;
					};
					let follows = named.is_none_or(|named| named == origin)
						&& asker.is_none_or(|asker| self.admits(asker, origin, &broadcast));
					let length = depth.saturating_sub(claim.item.above());
					if !follows || (!found.is_empty() && length < longest) {
						continue;
					}
					if length > longest {
						longest = length;
						found.clear();
					}
					(found.entry(identity.clone()).or_default()).push((from.clone(), origin, claim));
				}
			}
		}
		found
	}

	/// How the claim of `origin`'s filed at `broadcast` ranks for a request, lower first.
	/// `None` when no route reaches it.
	pub(super) fn order_of(&self, origin: NodeName, broadcast: &Broadcast<I>) -> Option<ClaimOrder> {
		let claim = self.known.get(&origin)?.items.get(broadcast)?;
		let route = match self.is_self(origin) {
			true => None,
			false => Some(&self.best.get(&origin)?.offer),
		};
		Some(claim_order(claim, route, origin))
	}

	/// The tag `peer` connected under.
	pub(super) fn tag(&self, peer: N) -> Option<u64> {
		self.peers.get(&peer)?.tag
	}

	/// Only the selected neighbour can attest to measurements on its path. A legacy
	/// neighbour may lack them at exactly the revision another neighbour reports them.
	fn measured_copy(&self, origin: NodeName, via: N, broadcast: &Broadcast<I>) -> Option<&Claim<A>> {
		let heard = self.heard.get(&origin)?.get(&via)?;
		let revision = self.known.get(&origin)?.revisions.get(broadcast)?;
		if heard.floor < *revision {
			return None;
		}
		heard.items.get(broadcast)
	}

	fn over_route(&self, origin: NodeName, route: &Best<N>, broadcast: &Broadcast<I>, claim: &Claim<A>) -> Claim<A> {
		let copy = self.measured_copy(origin, route.via, broadcast);
		claim.over_path(&route.offer, copy.and_then(|c| c.hops), copy.and_then(|c| c.min_rtt))
	}

	/// Whether `peer` may be told `origin`'s claim of `broadcast`: one it admits a request
	/// for (`Self::admits`), whose chain, stamped as it leaves this node, stays short of the
	/// longest path, as [`Claim::exported`] requires.
	fn tellable(&self, peer: N, origin: NodeName, broadcast: &Broadcast<I>) -> bool {
		if let Some(route) = self.best.get(&origin)
			&& let Some(hops) = self.measured_copy(origin, route.via, broadcast).and_then(|c| c.hops)
			&& usize::from(hops.saturating_add(route.offer.hops())) > MAX_HOPS
		{
			return false;
		}
		let fits = (self.known.get(&origin))
			.and_then(|known| known.items.get(broadcast))
			.is_none_or(|claim| claim.fits(self.me.relay, self.stamps(origin, claim)));
		fits && self.admits(peer, origin, broadcast)
	}

	/// Whether this node names itself in the chain of `origin`'s `claim` as it tells it across
	/// a grant. Its own names it already where it entered this routing domain.
	fn stamps(&self, origin: NodeName, claim: &Claim<A>) -> bool {
		self.forwards && !(self.is_self(origin) && claim.chain.contains(&self.me.relay))
	}

	/// The filings a request for `identity` at `path` resolves against, among `filings`,
	/// which cover it, kept in their order: of the claims the reader shows there, each
	/// lowered to `path`, those of the best [`precedence`]. Lowered, a claim's Above counts
	/// from `path`, so the claims of the longest prefix covering it lead wherever each is
	/// filed, then the newest run among them, as the draft's Resolution and `model::origin`
	/// rank one tier. The reader shows the claim of the best precedence at each filing,
	/// reachable or not. Callers pass the deepest first, so a tie between filings goes to
	/// the narrower one.
	fn tier(&self, path: &Path, identity: &I, filings: impl Iterator<Item = Path>) -> Tier {
		let depth = path.parts().count();
		let mut tier = Tier::new();
		let mut top = None;
		for from in filings {
			let Some(shown) = self.reader.get(identity.clone(), &from) else {
				continue;
			};
			self.visit();
			let at = precedence(&shown.item);
			let lowered = precedence_at(&shown.item, (depth - from.parts().count()) as u64);
			if top.is_some_and(|top| lowered > top) {
				continue;
			}
			if top != Some(lowered) {
				top = Some(lowered);
				tier.clear();
			}
			tier.push((from, at));
		}
		tier
	}

	/// The claim of `identity` a request resolving against `tier` takes from here, with its
	/// claimant and the filing it stands at: the closest of each filing's, the best of those,
	/// among the claims `admit` lets through by claimant and filing. With `open`, only one
	/// that has a way for such a request.
	fn resolve<'a>(
		&'a self,
		identity: &I,
		tier: &'a Tier,
		admit: impl Fn(NodeName, &Path) -> bool,
		open: Option<Open<'_, N>>,
	) -> Option<(NodeName, &'a Path, &'a Claim<A>)> {
		let admit = &admit;
		let claims = |from: &'a Path| {
			self.claims_of(&(from.clone(), identity.clone()))
				.filter(move |(origin, _)| admit(*origin, from))
		};
		self.resolve_among(identity, tier, claims, open)
	}

	/// As [`Self::resolve`], among the claims `claims` gives of those filed at each path.
	fn resolve_among<'a, C: Iterator<Item = (NodeName, &'a Claim<A>)>>(
		&'a self,
		identity: &I,
		tier: &'a Tier,
		claims: impl Fn(&'a Path) -> C,
		open: Option<Open<'_, N>>,
	) -> Option<(NodeName, &'a Path, &'a Claim<A>)> {
		(tier.iter())
			.filter_map(|(from, at)| {
				let broadcast = (from.clone(), identity.clone());
				let (key, claim) = self.closest_of(&broadcast, claims(from), Some(*at), open)?;
				Some((key, from, claim))
			})
			.min_by_key(|(key, ..)| *key)
			.map(|((.., origin), from, claim)| (origin, from, claim))
	}

	/// The filing of `origin`'s claim a request for `broadcast` naming `origin` from `asker`
	/// follows from here: the deepest of its tier where `origin`'s claim is available and of
	/// the tier's precedence, or else, for another node, the one `Self::named` gives, which
	/// a neighbour may still hold.
	pub fn filed(&self, origin: NodeName, (path, identity): &Broadcast<I>, asker: Option<N>) -> Option<Path> {
		let eligible = self.eligible(origin, path, identity);
		match self.is_self(origin) {
			true => eligible,
			false => eligible.or_else(|| self.named(origin, path, identity, asker)),
		}
		.map(|(from, _)| from)
	}

	/// The deepest filing of the tier a request for `identity` at `path` resolves against
	/// where `origin`'s claim is available and of the tier's precedence, as the reader shows
	/// it: the one a request naming `origin` may take.
	fn eligible(&self, origin: NodeName, path: &Path, identity: &I) -> Option<Broadcast<I>> {
		let known = self.known.get(&origin)?;
		(self.tier(path, identity, ancestors(path).rev()).into_iter()).find_map(|(from, at)| {
			let claim = (from, identity.clone());
			let held = known.items.get(&claim)?;
			let shown = !held.unavailable
				&& precedence(&held.item) == at
				&& !self.stale_copy(&claim, held, Holder::Origin(origin));
			shown.then_some(claim)
		})
	}

	/// The filing of `origin`'s claim of `identity` a request at `path` naming `origin` from
	/// `asker` follows when none of its tier may serve, as for an asker that does not know
	/// the tier whole: of the ones this node knows covering the path, the best lowered to
	/// it, as [`Self::tier`] ranks them, then one known available that a neighbour other
	/// than `asker` holds (see [`Self::leads`]), then one of the best precedence where it is
	/// filed, which [`Self::ways`] serves, then the deepest.
	fn named(&self, origin: NodeName, path: &Path, identity: &I, asker: Option<N>) -> Option<Broadcast<I>> {
		let known = self.known.get(&origin)?;
		let depth = path.parts().count();
		let mut pick: Option<((Precedence, bool, bool), Broadcast<I>)> = None;
		for from in ancestors(path).rev() {
			let by = (depth - from.parts().count()) as u64;
			let claim = (from, identity.clone());
			let Some(held) = known.items.get(&claim) else {
				continue;
			};
			// As `ways` gives a lane: known available, and held by a next hop.
			let stranded = held.unavailable || self.leads(origin, &claim, path, asker).next().is_none();
			let outranked = (self.reader.get(identity.clone(), &claim.0))
				.is_none_or(|shown| precedence(&shown.item) != precedence(&held.item));
			let lowered = (precedence_at(&held.item, by), stranded, outranked);
			if pick.as_ref().is_none_or(|(best, _)| lowered < *best) {
				pick = Some((lowered, claim));
			}
		}
		pick.map(|(_, claim)| claim)
	}

	/// Where a request for `broadcast` naming `origin` goes from here, never back to the
	/// neighbour `asker` that sent it. `None` fails it.
	pub fn step(&self, origin: NodeName, (path, identity): &Broadcast<I>, asker: Option<N>) -> Option<Next<N>> {
		match self.is_self(origin) {
			// As `pick`, a claim of its tier: the neighbour behind this node's own claim there
			// if it is available and of the tier's precedence, and closed while it is
			// unavailable, lost, outranked, or only another node's. Only a claim of the tier's
			// precedence may serve, reachable or not, as in `closest`; among those, this
			// node's own serves whatever its rank.
			true => {
				let claim = self.eligible(origin, path, identity)?;
				self.sources.get(&claim).map(|source| Next::Local(source.peer))
			}
			// The best route whose neighbour holds the claim: one that has yet to hear it
			// would refuse the request. Without a covering claim of `origin` there is no
			// filing to serve it from, so it goes nowhere.
			false => {
				let claim =
					(self.eligible(origin, path, identity)).or_else(|| self.named(origin, path, identity, asker))?;
				self.leads(origin, &claim, path, asker).next()
			}
		}
	}

	/// Whether a request for `broadcast` naming `origin` from `asker`, which [`Self::step`]
	/// has nowhere to send, waits for a way rather than fails: this node routes to `origin`
	/// other than through `asker` and knows its claim available and of its tier's precedence,
	/// so it shows the claim, but no other neighbour's copy holds it yet. A route arrives
	/// before the claims behind it, and a copy that held the claim can leave with its session
	/// while this node's own copy stays, so nothing it shows changes when a way appears: a
	/// request it refused now would never be asked again.
	pub fn awaits(&self, origin: NodeName, (path, identity): &Broadcast<I>, asker: Option<N>) -> bool {
		if self.is_self(origin) {
			return false;
		}
		// Only a claim of its tier's precedence is shown available, as in `closest`. The asker's
		// own copy is no way, so a route only through it leads nowhere.
		(self.eligible(origin, path, identity))
			.is_some_and(|claim| self.leads(origin, &claim, path, asker) == Lead::Soon)
	}

	/// Whether `via`'s copy of `origin`'s claims holds `broadcast` as this node knows it:
	/// available, and of the same precedence. A neighbour routes to `origin` before its claims
	/// reach it, and refuses a request for a claim it has not heard, or heard only unavailable
	/// or in an older revision.
	fn holds(&self, origin: NodeName, via: N, broadcast: &Broadcast<I>) -> bool {
		let Some(known) = (self.known.get(&origin)).and_then(|known| known.items.get(broadcast)) else {
			return false;
		};
		(self.heard.get(&origin))
			.and_then(|offers| offers.get(&via))
			.and_then(|heard| heard.items.get(broadcast))
			.is_some_and(|heard| !heard.unavailable && precedence(&heard.item) == precedence(&known.item))
	}

	/// Every claim of `broadcast` this node knows, with its claimant, reachable or not.
	fn claims_of<'a>(
		&'a self,
		broadcast: &Broadcast<I>,
	) -> impl Iterator<Item = (NodeName, &'a Claim<A>)> + use<'a, N, I, A> {
		let (path, identity) = broadcast;
		let origins = self.claimants.get(path).and_then(|claims| claims.get(identity));
		let broadcast = broadcast.clone();
		(origins.into_iter().flatten())
			.filter_map(move |&origin| self.claim_of(origin, &broadcast).map(|claim| (origin, claim)))
	}

	/// `origin`'s claim of `broadcast`, unless what is held is a copy of one that ended.
	fn claim_of(&self, origin: NodeName, broadcast: &Broadcast<I>) -> Option<&Claim<A>> {
		self.visit();
		let claim = self.known.get(&origin)?.items.get(broadcast)?;
		(!self.stale_copy(broadcast, claim, Holder::Origin(origin))).then_some(claim)
	}

	/// Every claim of `broadcast` a request may follow from here, as `Self::closest`
	/// chooses among them: of the best precedence, available, and reached by a route.
	pub fn ways(&self, broadcast: &Broadcast<I>) -> Vec<Way<N, A>> {
		let closest = self.closest(broadcast).map(|(origin, _)| origin);
		let top = (self.claims_of(broadcast))
			.map(|(_, claim)| precedence(&claim.item))
			.min();
		let mut ways = Vec::new();
		for (origin, claim) in self.claims_of(broadcast) {
			if Some(precedence(&claim.item)) != top || claim.unavailable {
				continue;
			}
			// Every neighbour that gave this node its own claim serves it, so a reader
			// already holds another copy when the one it follows closes. Each leads to
			// the same claimant, so none ranks ahead here: the reader takes the cheapest,
			// and the newest of those, so a peer that reconnects serves the moment its
			// new session gives the claim.
			if self.is_self(origin) {
				for (peer, given) in self.givers.get(broadcast).into_iter().flatten() {
					self.visit();
					if precedence(&given.item) != precedence(&claim.item)
						|| given.unavailable
						|| self.stale_copy(broadcast, given, Holder::Peer(*peer))
						|| self.lead_to(*peer, broadcast, &broadcast.0, None) == Lead::Shut
					{
						continue;
					}
					let mut given = given.clone();
					given.draining |= self.peers.get(peer).is_some_and(Peer::demoted);
					ways.push(Way {
						origin,
						next: Next::Local(*peer),
						claim: given,
						closest: closest == Some(origin),
						// This node restates its own claim from one giver alone, which decides
						// whether the claim is marked.
						exported: self.sources.get(broadcast).is_some_and(|source| source.peer == *peer),
					});
				}
				continue;
			}
			// Every usable route to its claimant whose neighbour has a way to the claim serves
			// it, for the same reason.
			let lead = self.leads(origin, broadcast, &broadcast.0, None).next();
			// Only the best route is sent on to neighbours, as in `Self::offer_for`.
			let best = self.best.get(&origin).map(|best| best.via);
			for route in self.usable(origin) {
				let next = (self.lead_by(origin, &route, broadcast, &broadcast.0, None)).next();
				let Some(next) = next else {
					continue;
				};
				ways.push(Way {
					origin,
					next,
					claim: self.over_route(origin, &route, broadcast, claim),
					closest: closest == Some(origin) && lead == Some(next),
					exported: best == Some(route.via),
				});
			}
		}
		ways
	}

	/// Whether `origin`'s claim of `broadcast` crossed a marked link on its way here: the
	/// claim says so, as one a node took over a marked link does wherever it travels, or
	/// the route to another node's claim crossed one.
	fn crossed_mark(&self, origin: NodeName, broadcast: &Broadcast<I>) -> bool {
		let claim = (self.known.get(&origin))
			.and_then(|known| known.items.get(broadcast))
			.is_some_and(|claim| claim.marked);
		claim || (!self.is_self(origin) && self.marks.contains(&origin))
	}

	/// The claim of `broadcast` a request takes from here, with its claimant: among the
	/// claims of the best precedence, reachable or not, the best rank of the route and the
	/// claim together that has a way.
	fn closest(&self, broadcast: &Broadcast<I>) -> Option<(NodeName, &Claim<A>)> {
		let open = Open {
			path: &broadcast.0,
			asker: None,
		};
		(self.closest_of(broadcast, self.claims_of(broadcast), None, Some(open)))
			.map(|((.., origin), claim)| (origin, claim))
	}

	/// As [`Self::closest`], with its order, among `claims` of precedence `at`, or of the best
	/// precedence there without one. With `open`, only one that has a way for such a request.
	fn closest_of<'a>(
		&'a self,
		broadcast: &Broadcast<I>,
		claims: impl Iterator<Item = (NodeName, &'a Claim<A>)>,
		at: Option<Precedence>,
		open: Option<Open<'_, N>>,
	) -> Option<(ClaimOrder, &'a Claim<A>)> {
		let mut top = at;
		let mut pick: Option<(ClaimOrder, &Claim<A>)> = None;
		for (origin, claim) in claims {
			let precedence = precedence(&claim.item);
			if top.is_some_and(|top| precedence > top) || at.is_some_and(|at| precedence != at) {
				continue;
			}
			// A better precedence outranks whatever was picked, reachable or not.
			if top != Some(precedence) {
				top = Some(precedence);
				pick = None;
			}
			// Its announcer has no way to the publisher, whatever route reaches it.
			if claim.unavailable {
				continue;
			}
			let route = match self.is_self(origin) {
				true => None,
				false => match self.best.get(&origin) {
					Some(best) => Some(&best.offer),
					None => continue,
				},
			};
			let key = claim_order(claim, route, origin);
			if pick.as_ref().is_some_and(|(best, _)| key >= *best) {
				continue;
			}
			if open.is_none_or(|open| self.is_open(origin, broadcast, open.path, open.asker)) {
				pick = Some((key, claim));
			}
		}
		pick
	}

	// --- Readers, endpoints, and scoped neighbours ---

	/// Bring what the reader sees, and what endpoints and scoped neighbours are told, up to
	/// date for every broadcast that may have changed.
	fn refresh(&mut self) {
		let mut dirty = std::mem::take(&mut self.dirty);
		let mut now: BTreeMap<I, BTreeMap<Path, Option<Shown<A>>>> = BTreeMap::new();
		for broadcast in &dirty {
			self.visit();
			let (path, identity) = broadcast;
			let closest = self.closest(broadcast).map(|(_, claim)| claim.item.clone());
			// A copy of a claim its publisher ended claims nothing.
			let claimed = (self.claimants.get(path)).is_some_and(|claims| claims.contains_key(identity))
				&& self.claims_of(broadcast).next().is_some();
			let shown = match claimed {
				true => {
					self.unwait(broadcast);
					let available = closest.is_some();
					if available {
						self.since.remove(broadcast);
					} else {
						// Unavailable since the reader first showed it so, lost or not.
						self.since.entry(broadcast.clone()).or_insert(self.now);
					}
					// Unreachable, it still shows what the claim of the best precedence says.
					let item = closest.or_else(|| {
						(self.claims_of(broadcast))
							.min_by_key(|(origin, claim)| (precedence(&claim.item), *origin))
							.map(|(_, claim)| claim.item.clone())
					});
					Some(item.map(|item| Shown {
						item,
						available,
						presented: false,
					}))
				}
				false if self.ended.contains(broadcast) => {
					self.unwait(broadcast);
					self.since.remove(broadcast);
					Some(None)
				}
				// Lost: shown unavailable for the debounce, in case a claimant returns. The
				// debounce runs from when the reader first showed it unavailable, so a claim
				// a scoped neighbour told unavailable and then lost goes offline about when
				// that neighbour's reader did.
				false => match self.reader.get(identity.clone(), path) {
					Some(_) if self.waiting.contains_key(broadcast) => None,
					Some(was) => {
						let since = self.since.get(broadcast).copied().unwrap_or(self.now);
						let at = since.saturating_add(self.debounce);
						if at <= self.now {
							self.since.remove(broadcast);
							Some(None)
						} else {
							self.since.insert(broadcast.clone(), since);
							let mut item = was.item.clone();
							// The claims it showed: those just lost, the ones with its item
							// first, then by precedence and claimant as an unreachable one is
							// shown. Each neighbour is told the first it may be told.
							let mut gone: Vec<_> = (self.dropped.get(broadcast).into_iter().flat_map(BTreeMap::values))
								.cloned()
								.collect();
							gone.sort_by_key(|gone| {
								(gone.claim.item != item, precedence(&gone.claim.item), gone.claimant)
							});
							// None has its item once a claim replaced the one it showed and went
							// before the reader was shown that.
							if let Some(first) = gone.first() {
								item = first.claim.item.clone();
							}
							if !gone.is_empty() {
								(self.gone.entry(path.clone()).or_default()).insert(identity.clone(), gone);
							}
							self.waiting.insert(broadcast.clone(), at);
							self.deadlines.insert((at, broadcast.clone()));
							Some(Some(Shown {
								item,
								available: false,
								presented: false,
							}))
						}
					}
					None => {
						self.since.remove(broadcast);
						None
					}
				},
			};
			if let Some(shown) = shown {
				now.entry(identity.clone()).or_default().insert(path.clone(), shown);
			}
		}
		let Self { reader, ended, .. } = self;
		for (identity, claims) in now {
			let ended = |claim: &Path| ended.contains(&(claim.clone(), identity.clone()));
			reader.apply(identity.clone(), |_| true, claims, ended);
		}
		for broadcast in &dirty {
			self.raise(broadcast);
		}
		// Who refused a claim need not refuse every prefix that stands on it.
		let every = !self.refused.is_empty() || std::mem::take(&mut self.relented);
		self.relented = false;
		// Export live/shown broadcasts before ended ones so a successor taking over a
		// path in the same batch reaches scoped peers before the predecessor ends.
		let (shown, gone): (Vec<_>, Vec<_>) = dirty
			.iter()
			.partition(|(path, identity)| self.reader.get(identity.clone(), path).is_some());
		for broadcast in shown {
			self.exports(broadcast, every);
		}
		for broadcast in gone {
			self.exports(broadcast, every);
			self.part(broadcast);
		}
		for broadcast in &dirty {
			for below in self.presented_below(broadcast) {
				if !dirty.contains(&below) {
					self.exports(&below, every);
				}
				self.unsure.insert(below);
			}
			self.unsure.insert(broadcast.clone());
		}
		for broadcast in &dirty {
			self.ended.remove(broadcast);
		}
		self.dropped.clear();
		if let Some(log) = &mut self.log {
			log.broadcasts.append(&mut dirty);
		}
	}

	fn unwait(&mut self, broadcast: &Broadcast<I>) {
		if let Some(at) = self.waiting.remove(broadcast) {
			self.deadlines.remove(&(at, broadcast.clone()));
		}
		self.ungone(broadcast);
	}

	fn ungone(&mut self, (path, identity): &Broadcast<I>) {
		if let Some(gone) = self.gone.get_mut(path) {
			gone.remove(identity);
			if gone.is_empty() {
				self.gone.remove(path);
			}
		}
	}

	/// This node's reader no longer shows `broadcast`, so no neighbour owed it is told it again.
	/// If its publisher ended it, each still asking for it hears so, of the claim it held: one
	/// that only finds it missing from what it asked for would take it for lost.
	fn part(&mut self, broadcast: &Broadcast<I>) {
		let ended = self.ended.contains(broadcast);
		for &peer in &self.owing {
			let state = self.peers.get_mut(&peer).expect("a neighbour");
			let Some(claim) = state.owed.remove(broadcast) else {
				continue;
			};
			if !ended || !within_any(&broadcast.0, &state.asks) {
				continue;
			}
			for (change, existed) in [
				(Change::Live(claim), Held::Dropped),
				(Change::Ended, Held::Uniform(true)),
			] {
				let queued = Queued {
					existed,
					..Queued::new(Msg::Announce {
						changes: vec![(broadcast.clone(), change)],
					})
				};
				self.out.push((peer, queued));
			}
		}
	}

	/// Tell each endpoint and scoped neighbour asking for `broadcast` what it shows there. One
	/// asking for several prefixes below it is resolved once, and told at each only where that
	/// changed.
	///
	/// With `every`, each prefix is told what a request there finds now, though it stands on the
	/// same claim: whoever serves it may have refused only some of them.
	fn exports(&mut self, broadcast: &Broadcast<I>, every: bool) {
		let (path, identity) = broadcast;
		// A neighbour asking above the claim is shown it at its own path.
		let above: Vec<N> = (ancestors(path).filter(|above| above != path))
			.filter_map(|above| self.askers.get(&above))
			.flatten()
			.copied()
			.collect();
		// One asking at or below it is shown what covers each of its prefixes.
		let under: Vec<N> = (self.under.get(path).into_iter())
			.flat_map(BTreeMap::keys)
			.copied()
			.collect();
		if above.is_empty() && under.is_empty() {
			return;
		}
		self.rank_all(broadcast);
		for peer in above {
			self.export(peer, path, identity);
		}
		for peer in under {
			self.restand(peer, path, identity, every);
		}
	}

	/// What this node's reader shows of `identity` at `path` changed: resolve again what `peer`
	/// is shown at each filing that reaches, there and below, and tell it at the prefixes
	/// standing on each that changed.
	fn restand(&mut self, peer: N, path: &Path, identity: &I, every: bool) {
		let filings = (self.stands.get(&peer)).and_then(|stands| stands.filings.get(identity));
		let below = (filings.into_iter().flat_map(|filings| within_set(filings, path))).filter(|at| *at != path);
		let filings: Vec<Path> = std::iter::once(path).chain(below).cloned().collect();
		let mut moved: Vec<Path> = Vec::new();
		for at in filings {
			let shown = self.reader.get(identity.clone(), &at).is_some();
			let now = shown.then(|| self.resolve_stand(peer, &at, identity));
			let stands = self.stands.entry(peer).or_default();
			let was = stands.get(&at, identity).cloned();
			// The same, kept as it is so what was told still shares it.
			if was == now {
				continue;
			}
			match &now {
				Some(now) => stands.insert(&at, identity, now.clone()),
				None => stands.remove(&at, identity),
			}
			let quiet = match (was, &now) {
				// Told nowhere, as where every prefix below lies nearer another filing: what has
				// yet to be told of it is told as it stands now.
				(Some(Some(was)), _) => Arc::strong_count(&was) == 1,
				(_, Some(Some(_))) => false,
				// Shown nothing there before or now, as of a claim of its own: only what stands
				// above it reached the prefixes below before, or does now.
				(None, _) => !ancestors(&at)
					.rev()
					.skip(1)
					.any(|above| self.held_stand(peer, &above, identity)),
				(Some(None), _) => {
					let nearest = ancestors(&at)
						.rev()
						.skip(1)
						.find(|above| self.reader.get(identity.clone(), above).is_some());
					nearest.is_none_or(|nearest| self.resolve_stand(peer, &nearest, identity).is_none())
				}
			};
			if quiet {
				continue;
			}
			// In order, so only the last that moved can cover it.
			if !moved.last().is_some_and(|above| at.has_prefix(above)) {
				moved.push(at);
			}
		}
		if every {
			moved = vec![path.clone()];
		}
		for at in moved {
			let prefixes: Vec<Path> = within_set(&self.peers[&peer].asks, &at).cloned().collect();
			for prefix in prefixes {
				self.export(peer, &prefix, identity);
			}
		}
	}

	/// Whether `peer` was resolved to be shown a claim of `identity` at `at`.
	fn held_stand(&self, peer: N, at: &Path, identity: &I) -> bool {
		let stands = self.stands.get(&peer);
		stands.is_some_and(|stands| matches!(stands.get(at, identity), Some(Some(_))))
	}

	/// Tell `peer` what this node shows it of `identity` at `path` now.
	fn export(&mut self, peer: N, path: &Path, identity: &I) {
		self.visit();
		let now = self.shown_to(peer, path, identity);
		let state = self.peers.get_mut(&peer).expect("a neighbour");
		let owed =
			now.is_some() && !state.owed.is_empty() && (state.owed.remove(&(path.clone(), identity.clone()))).is_some();
		let told = state.told.get_mut(path).and_then(|told| told.get_mut(identity));
		let existed = told.is_some();
		let (was, is) = (
			told.as_ref().is_some_and(|told| told.broader()),
			now.as_ref().is_some_and(Told::broader),
		);
		if was != is {
			state.presented = state.presented + usize::from(is) - usize::from(was);
			self.recounted.insert(peer);
		}
		let change = match (told, now) {
			(None, None) => return,
			(Some(told), Some(now)) => {
				// The same claim, perhaps standing for another: nothing to say.
				let same = told.says(&now);
				*told = now;
				if same {
					return;
				}
				Change::Live(told.claim())
			}
			(None, Some(now)) => {
				let claim = now.claim();
				(state.told.entry(path.clone()).or_default()).insert(identity.clone(), now);
				Change::Live(claim)
			}
			(Some(_), None) => {
				let told = state.told.get_mut(path).expect("told");
				let gone = told.remove(identity).expect("told");
				if told.is_empty() {
					state.told.remove(path);
				}
				// It ended only if the publisher of the claim it stood for ended it.
				match self.ended.contains(&(gone.from(path).clone(), identity.clone())) {
					true => Change::Ended,
					false => Change::Lost,
				}
			}
		};
		let changes = vec![((path.clone(), identity.clone()), change)];
		let queued = Queued {
			existed: match owed {
				true => Held::Dropped,
				false => Held::Uniform(existed),
			},
			..Queued::new(Msg::Announce { changes })
		};
		self.out.push((peer, queued));
	}

	/// What `peer` is told of `identity` at `path`: what this node's reader shows of the
	/// claim there, or at a prefix it asks for, of the most specific claim above that the
	/// reader shows, lowered to it.
	fn shown_to(&mut self, peer: N, path: &Path, identity: &I) -> Option<Told<A>> {
		let asks = &self.peers[&peer].asks;
		if !asks.contains(path) {
			// Inside a prefix, the claim filed at the path, which stands for itself.
			if !within_any(path, asks) {
				return None;
			}
			let tier = self.tier(path, identity, std::iter::once(path.clone()));
			let mut claim = self.stands(peer, path, identity, &tier)?.claim;
			// A request there may follow a newer run of a broader claim instead.
			if claim.item.above() > 0 {
				claim.unavailable |= self.is_shut(peer, path, identity)?;
			}
			return Some(Told::Filed(claim));
		}
		// At a prefix it asks for, the claim a request there takes, wherever its tier is filed.
		// The claims covering the prefix rank alike at every prefix they are nearest to, since
		// each one's Above grows by the same segments, so one resolution serves them all.
		let nearest = (ancestors(path).rev()).find(|above| self.reader.get(identity.clone(), above).is_some())?;
		let held = (self.stands.get(&peer)).and_then(|stands| stands.get(&nearest, identity).cloned());
		let stand = match held {
			Some(stand) => stand,
			None => {
				let stand = self.resolve_stand(peer, &nearest, identity);
				let stands = self.stands.entry(peer).or_default();
				stands.insert(&nearest, identity, stand.clone());
				stand
			}
		}?;
		let by = (path.parts().count() - stand.from.parts().count()) as u64;
		let shut = self.is_shut_below(peer, path, &nearest, identity)?;
		Some(Told::Presented { stand, by, shut })
	}

	/// Whether a request from `peer` at `path` has no way now, though `peer` is shown a claim
	/// there. `None` if it never has one, so `peer` is shown none.
	fn is_shut(&self, peer: N, path: &Path, identity: &I) -> Option<bool> {
		match self.standing(&(path.clone(), identity.clone()), Some(peer)) {
			Standing::Open { .. } | Standing::Soon => Some(false),
			Standing::Shut => Some(true),
			Standing::Barred => None,
		}
	}

	/// [`Self::is_shut`], for one shown what stands at `nearest`: whoever has a way there may
	/// have refused what is below it.
	fn is_shut_below(&self, peer: N, path: &Path, nearest: &Path, identity: &I) -> Option<bool> {
		match nearest == path || self.refused.is_empty() {
			true => Some(false),
			false => self.is_shut(peer, path, identity),
		}
	}

	/// What `peer` is shown of `identity` at the prefixes the filing at `at` is nearest to.
	fn resolve_stand(&mut self, peer: N, at: &Path, identity: &I) -> Stood<A> {
		let tier = self.tier(at, identity, ancestors(at).rev());
		// The rank of each claimant there now decides what it is told.
		for (from, _) in &tier {
			self.rank_all(&(from.clone(), identity.clone()));
		}
		self.stands(peer, at, identity, &tier).map(Arc::new)
	}

	/// What `peer` is shown at `path` of the claims of `identity` in `tier`, as filed, if this
	/// node's reader shows one and the closest did not come from `peer`. It is the closest claim
	/// `peer` may be told (`Self::tellable`) while a request at `path` has a way along one; else
	/// the claim of the tier's precedence, unavailable; else, while the reader waits to show it offline, the claim it showed, unavailable. Never a
	/// withdrawal while the reader still shows the claim. A claim that reached this node
	/// over a marked link is never told over another, as a route is never sent, and a
	/// neighbour reading the local view is told only this node's own claims that a local
	/// neighbour gave it.
	fn stands(&self, peer: N, path: &Path, identity: &I, tier: &Tier) -> Option<Stand<A>> {
		let given = |origin: NodeName, from: &Path| {
			let source = self.sources.get(&(from.clone(), identity.clone()));
			source.filter(|_| self.is_self(origin)).copied()
		};
		let tag = self.peers[&peer].tag;
		let same = |source: Source<N>| source.peer == peer || (tag.is_some() && source.tag == tag);
		let source = |origin: NodeName, from: &Path| given(origin, from).is_some_and(same);
		let port = &self.peers[&peer].port;
		// What a local view is not shown: a claim that entered the origin elsewhere.
		let hidden = |source: Option<Source<N>>| port.view_local && !source.is_some_and(|source| source.local);
		// It resolves among the claims `peer` may be told, so a better-ranked copy from
		// elsewhere, or one that crossed a marked link toward an upstream, hides nothing.
		let shown = |origin: NodeName, from: &Path| self.tellable(peer, origin, &(from.clone(), identity.clone()));
		if let Some((origin, from, _)) = self.resolve(identity, tier, shown, None)
			&& source(origin, from)
		{
			return None;
		}
		let open = Open {
			path,
			asker: Some(peer),
		};
		// Each claim carries whether it crossed a marked link on its way here, which
		// `exported` still reads for the debounced claim below.
		let (origin, from, mut claim) = match self.resolve(identity, tier, shown, Some(open)) {
			Some((origin, from, _)) if source(origin, from) => return None,
			Some((origin, from, claim)) if self.is_self(origin) => (origin, from, claim.clone()),
			Some((origin, from, claim)) => (
				origin,
				from,
				self.over_route(origin, &self.best[&origin], &(from.clone(), identity.clone()), claim),
			),
			None => {
				let unreachable = (tier.iter())
					.flat_map(|(from, at)| {
						(self.claims_of(&(from.clone(), identity.clone())))
							.filter(move |(origin, claim)| precedence(&claim.item) == *at && shown(*origin, from))
							.map(move |(origin, claim)| (origin, from, claim))
					})
					.min_by_key(|(origin, ..)| *origin);
				match unreachable {
					Some((origin, from, _)) if source(origin, from) => return None,
					Some((origin, from, claim)) => (
						origin,
						from,
						Claim {
							unavailable: true,
							marked: self.crossed_mark(origin, &(from.clone(), identity.clone())),
							..claim.clone()
						},
					),
					// Lost, and waiting out the debounce: the first of what it showed that
					// `peer` may be told, as `tellable` admits a claim still held.
					None => {
						let (from, gone) = (tier.iter()).find_map(|(from, at)| {
							let gone = self.gone.get(from)?.get(identity)?.iter().find(|gone| {
								precedence(&gone.claim.item) == *at
									&& !hidden(gone.source) && !(port.upstream && gone.claim.marked)
									&& gone.claim.fits(self.me.relay, self.stamps(gone.claimant, &gone.claim))
							})?;
							Some((from, gone))
						})?;
						if gone.source.is_some_and(same) {
							return None;
						}
						(gone.claimant, from, gone.claim.clone())
					}
				}
			}
		};
		// Without a usable route, a remote claim describes only the origin's part of the path.
		if claim.unavailable && !self.is_self(origin) {
			claim.hops = None;
			claim.min_rtt = None;
		}
		let claim = claim.exported(self.me.relay, self.stamps(origin, &claim), port.upstream)?;
		Some(Stand {
			claim,
			from: from.clone(),
		})
	}

	/// `peer` asks for `prefix` from here on.
	fn index(&mut self, prefix: &Path, peer: N) {
		self.askers.entry(prefix.clone()).or_default().insert(peer);
		for above in ancestors(prefix) {
			self.visit();
			*self.under.entry(above).or_default().entry(peer).or_default() += 1;
		}
	}

	/// `peer` no longer asks for `prefix`: what it is shown at a filing none of its prefixes
	/// lie below any more goes, once, however many did.
	fn unask(&mut self, prefix: &Path, peer: N) {
		if let Some(peers) = self.askers.get_mut(prefix) {
			peers.remove(&peer);
			if peers.is_empty() {
				self.askers.remove(prefix);
			}
		}
		for above in ancestors(prefix) {
			self.visit();
			let Some(peers) = self.under.get_mut(&above) else {
				continue;
			};
			let Some(count) = peers.get_mut(&peer) else {
				continue;
			};
			*count -= 1;
			if *count > 0 {
				continue;
			}
			peers.remove(&peer);
			if peers.is_empty() {
				self.under.remove(&above);
			}
			if let Some(stands) = self.stands.get_mut(&peer) {
				stands.clear(&above);
			}
		}
	}

	// --- Accounting ---

	/// Count one visit.
	fn visit(&self) {
		#[cfg(test)]
		self.work.set(self.work.get() + 1);
	}

	/// Count `count` visits.
	#[cfg_attr(not(test), expect(unused_variables, reason = "only tests count work"))]
	fn count(&self, count: usize) {
		#[cfg(test)]
		self.work.set(self.work.get() + count);
	}
}

/// What is held at one path, by Identity.
trait ByIdentity<I> {
	/// Every Identity from `start` on, in order.
	fn identities<'a>(&'a self, start: Bound<&'a I>) -> impl Iterator<Item = &'a I>
	where
		I: 'a;
}

impl<I: Ord, V> ByIdentity<I> for BTreeMap<I, V> {
	fn identities<'a>(&'a self, start: Bound<&'a I>) -> impl Iterator<Item = &'a I>
	where
		I: 'a,
	{
		self.range((start, Bound::Unbounded)).map(|(identity, _)| identity)
	}
}

impl<I: Ord, V> ByIdentity<I> for Few<I, V> {
	fn identities<'a>(&'a self, start: Bound<&'a I>) -> impl Iterator<Item = &'a I>
	where
		I: 'a,
	{
		self.range_from(start).map(|(identity, _)| identity)
	}
}

/// What `map` holds past `after`, by path and Identity, given its entries from that path on.
fn rest<'a, I: Clone + PartialEq + 'a>(
	map: impl Iterator<Item = (&'a Path, &'a (impl ByIdentity<I> + 'a))>,
	after: &'a Option<Broadcast<I>>,
) -> impl Iterator<Item = Broadcast<I>> {
	map.flat_map(move |(path, at)| {
		let from = match after {
			Some((last, identity)) if last == path => Bound::Excluded(identity),
			_ => Bound::Unbounded,
		};
		at.identities(from)
			.map(move |identity| (path.clone(), identity.clone()))
	})
}

/// Whether the rule could have built `changes`: no chain past the longest path, and no
/// claim changed twice.
fn well_built<I: Ord, A>(changes: &[(Broadcast<I>, Change<A>)]) -> bool {
	let mut seen = BTreeSet::new();
	changes.iter().all(|(broadcast, change)| {
		let built = match change {
			Change::Live(claim) => claim.chain.len() < MAX_HOPS,
			Change::Ended | Change::Lost => true,
		};
		built && seen.insert(broadcast)
	})
}

#[cfg(test)]
impl<N: Key, I: Ord + Clone + fmt::Debug, A: Item> Router<N, I, A> {
	/// Whether the simulation has reader events to collect.
	pub fn has_events(&self) -> bool {
		self.reader.has_events()
	}

	/// How many routes, claims, hops, and neighbours this node has visited.
	pub fn work_done(&self) -> usize {
		self.work.get()
	}

	/// Count the routing entries currently retained by this node.
	pub fn kept(&self) -> Kept {
		let heard = || self.heard.values().flat_map(BTreeMap::values);
		Kept {
			routes: heard().count(),
			used: self.best.len(),
			hops: heard().map(|heard| heard.offer.path.len()).sum(),
			sent: self.peers.values().map(|peer| peer.sent.len()).sum(),
			items: self.known.values().map(|known| known.items.len()).sum(),
			heard: heard().map(|heard| heard.items.len()).sum(),
			told: (self.peers.values().flat_map(|peer| peer.told.values()))
				.map(Few::len)
				.sum(),
			pending: self.dead.len(),
			closed: self.closed.len(),
			waiting: self.waiting.len(),
		}
	}

	/// Stop rebuilding every index after each input, for a benchmark's large mesh.
	pub fn unchecked(&mut self) {
		self.checked = false;
	}

	/// The claims this node announced under its identity `id` at each revision, the first
	/// empty.
	pub fn history(&self, id: NodeName) -> Option<&[Claims<I, A>]> {
		self.history.get(&id).map(Vec::as_slice)
	}

	/// How many copies of a forwarding node's claims this node dropped, after each of which
	/// a stale copy may start a claim it saw end.
	pub fn forgets(&self) -> u32 {
		self.forgets
	}

	/// Whether anything waits for [`Self::drain`].
	pub fn pending(&self) -> bool {
		!self.out.is_empty() || !self.stale.is_empty() || !self.fresh.is_empty()
	}

	/// The forwarding nodes some neighbour offers this node a route to.
	pub fn heard(&self) -> Vec<NodeName> {
		self.heard.keys().copied().collect()
	}

	/// The forwarding nodes this node routes to.
	pub fn routes(&self) -> Vec<NodeName> {
		self.best.keys().copied().collect()
	}

	/// Whether it offers a route to itself: it has announced a claim under its own Node ID.
	pub fn announced(&self) -> bool {
		self.revs.contains_key(&self.me)
	}

	/// This node's revision of the claims it announces under its own Node ID, and each of
	/// them as it stands.
	pub fn own(&self) -> (Rev, Claims<I, A>) {
		self.own_as(self.me)
	}

	/// Of the claims it announces under its identity `id`, the revision and each as it
	/// stands.
	pub fn own_as(&self, id: NodeName) -> (Rev, Claims<I, A>) {
		let items = self.known.get(&id).map(|known| known.items.clone());
		(
			self.revs.get(&id).copied().unwrap_or_default(),
			items.unwrap_or_default(),
		)
	}

	/// Every copy of a forwarding node's claims this node holds, with its floor: each
	/// neighbour's, and the merged view.
	pub fn copies(&self) -> Vec<(NodeName, Rev, &Claims<I, A>)> {
		let heard = (self.heard.iter())
			.flat_map(|(origin, offers)| offers.values().map(move |heard| (*origin, heard.floor, &heard.items)));
		let known = (self.known.iter())
			.filter(|(origin, _)| !self.is_self(**origin))
			.map(|(origin, known)| (*origin, known.floor, &known.items));
		heard.chain(known).collect()
	}

	/// What decides this node's future as of its clock, leaving out the indexes,
	/// which follow from the rest, and the work counter. Its reader events
	/// must already be taken.
	pub fn model_state(&self) -> impl Eq + std::hash::Hash + '_
	where
		N: std::hash::Hash,
		I: std::hash::Hash,
		A: std::hash::Hash,
	{
		let Self {
			me,
			me_marked: _,
			forwards,
			debounce,
			now,
			sessions,
			peers,
			routing,
			fresh,
			heard,
			rx_hops: _,
			rx_pairs: _,
			live: _,
			unnamed,
			dead,
			closed,
			loose,
			stale,
			best,
			ways: _,
			marks,
			tx_hops: _,
			sent_to: _,
			known,
			revs,
			givers: _,
			withdrawn,
			copies: _,
			sources,
			claimants: _,
			ranked: _,
			askers: _,
			ended,
			dirty,
			waiting,
			since,
			gone,
			dropped: _,
			deadlines: _,
			refused,
			refusals: _,
			strays: _,
			relented,
			reaches,
			unsure,
			rerouted,
			raised: _,
			reader,
			out,
			log: _,
			work: _,
			history,
			forgets,
			checked: _,
			under: _,
			stands: _,
			recounted: _,
			owing: _,
		} = self;
		// A deadline counts by how far off it is; one due counts as zero.
		let waiting: BTreeMap<&Broadcast<I>, Duration> = (waiting.iter())
			.map(|(broadcast, at)| (broadcast, at.saturating_duration_since(*now)))
			.collect();
		// How long a claim has shown unavailable matters only up to the debounce.
		let since: BTreeMap<&Broadcast<I>, Duration> = (since.iter())
			.map(|(broadcast, at)| (broadcast, now.saturating_duration_since(*at).min(*debounce)))
			.collect();
		// The same of a refusal as of a deadline.
		let refused: BTreeMap<&Broadcast<I>, BTreeMap<&N, Duration>> = (refused.iter())
			.map(|(broadcast, by)| {
				let left = by
					.iter()
					.map(|(peer, until)| (peer, until.saturating_duration_since(*now)));
				(broadcast, left.collect())
			})
			.collect();
		// Only the order the loose floors go in matters, not the count behind it.
		let loose: Vec<&(Id, Id)> = loose.by_age.values().collect();
		(
			(me, forwards, debounce, sessions, peers, routing, fresh, heard, unnamed),
			(dead, closed, loose, stale, best, marks, known, revs),
			(sources, ended, dirty, waiting, since, gone, reader.shown(), out),
			(refused, relented, reaches, unsure, rerouted),
			withdrawn,
			history,
			forgets,
		)
	}

	/// The live copies, read back from every claim held.
	fn live_copies(&self) -> Copies<N, I> {
		let known = (self.known.iter())
			.flat_map(|(origin, known)| (known.items.keys()).map(|broadcast| (broadcast, Holder::Origin(*origin))));
		let given = (self.givers.iter())
			.flat_map(|(broadcast, givers)| givers.keys().map(move |peer| (broadcast, Holder::Peer(*peer))));
		let mut copies = Copies(BTreeMap::new());
		for (broadcast, holder) in known.chain(given) {
			let claim = self.held_by(broadcast, holder).expect("held");
			if let Some(by) = holder.of(claim)
				&& !holder.announced(claim, self.me.relay)
				&& !self.stale_copy(broadcast, claim, holder)
			{
				copies.insert(broadcast, by, holder);
			}
		}
		copies
	}

	/// What `peer` is told of `identity` at `path` and where that is filed, resolved for it
	/// alone rather than shared with its other prefixes.
	fn shown_afresh(&self, peer: N, path: &Path, identity: &I) -> Option<(Claim<A>, Path)> {
		let asks = &self.peers[&peer].asks;
		if !within_any(path, asks) {
			return None;
		}
		let (at, tier) = match asks.contains(path) {
			true => {
				let shown = |at: &Path| self.reader.get(identity.clone(), at).is_some();
				let at = ancestors(path).rev().find(shown)?;
				let tier = self.tier(&at, identity, ancestors(&at).rev());
				(at, tier)
			}
			false => (path.clone(), self.tier(path, identity, std::iter::once(path.clone()))),
		};
		let Stand { claim, from } = self.stands(peer, &at, identity, &tier)?;
		let by = (path.parts().count() - from.parts().count()) as u64;
		let mut claim = claim.lowered(by);
		claim.unavailable |= match asks.contains(path) {
			true => self.is_shut_below(peer, path, &at, identity)?,
			false => claim.item.above() > 0 && self.is_shut(peer, path, identity)?,
		};
		Some((claim, from))
	}

	/// Rebuild every index from what it indexes, and compare.
	fn check(&self) {
		for (peer, state) in &self.peers {
			assert!(state.owed.is_empty() || self.owing.contains(peer), "owing");
			assert!(state.owed.is_empty() || !state.backlog.is_empty(), "owed once told all");
			for (path, identity) in state.owed.keys() {
				let told = state.told.get(path).is_some_and(|told| told.get(identity).is_some());
				assert!(!told, "{peer:?} is owed what it was told at {path}");
				let shown = self.reader.get(identity.clone(), path).is_some();
				assert!(shown, "{peer:?} is owed what is gone at {path}");
			}
		}
		let mut rx_hops: BTreeMap<Hop, BTreeMap<N, BTreeSet<NodeName>>> = BTreeMap::new();
		let mut rx_pairs: BTreeMap<(Id, Id), BTreeSet<(NodeName, N)>> = BTreeMap::new();
		let mut live: BTreeMap<Hop, usize> = BTreeMap::new();
		for (origin, offers) in &self.heard {
			assert!(!offers.is_empty(), "an empty route entry for {origin:?}");
			for (peer, heard) in offers {
				assert!(self.peers[peer].offers.contains(origin), "offers index");
				for hop in heard.offer.path.iter() {
					rx_hops
						.entry(*hop)
						.or_default()
						.entry(*peer)
						.or_default()
						.insert(*origin);
					if !heard.ended {
						*live.entry(*hop).or_default() += 1;
					}
				}
				for (pair, _) in pairs(&heard.offer.path) {
					rx_pairs.entry(pair).or_default().insert((*origin, *peer));
				}
			}
		}
		assert_eq!(self.rx_hops, rx_hops, "heard hops");
		assert_eq!(self.rx_pairs, rx_pairs, "heard pairs");
		let loose: BTreeSet<&(Id, Id)> = self
			.closed
			.keys()
			.filter(|pair| !rx_pairs.contains_key(*pair))
			.collect();
		assert_eq!(self.loose.age.keys().collect::<BTreeSet<_>>(), loose, "loose floors");
		assert_eq!(self.loose.by_age.len(), loose.len(), "loose order");
		assert!(loose.len() <= rx_pairs.len(), "loose floors outnumber the joined pairs");

		assert_eq!(self.live, live, "live hops");
		let mut tx_hops: BTreeMap<Hop, BTreeMap<N, BTreeSet<NodeName>>> = BTreeMap::new();
		let mut sent_to: BTreeMap<NodeName, BTreeSet<N>> = BTreeMap::new();
		let mut givers: BTreeMap<Broadcast<I>, BTreeMap<N, Claim<A>>> = BTreeMap::new();
		let mut askers: BTreeMap<Path, BTreeSet<N>> = BTreeMap::new();
		for (peer, state) in &self.peers {
			let mut projected: BTreeSet<_> = state.asked.keys().cloned().collect();
			for edit in &state.asking {
				for path in &edit.remove {
					assert!(projected.remove(path));
				}
				projected.extend(edit.add.iter().cloned());
			}
			assert_eq!(state.projected, projected, "pending requests");
			for (origin, offer) in &state.sent {
				sent_to.entry(*origin).or_default().insert(*peer);
				for hop in offer.iter().flat_map(|offer| offer.path.iter()) {
					tx_hops
						.entry(*hop)
						.or_default()
						.entry(*peer)
						.or_default()
						.insert(*origin);
				}
			}
			for (path, claims) in &state.given {
				assert!(!claims.is_empty());
				for (id, claim) in claims {
					let mut claim = claim.clone();
					if state.port.cost != 0 {
						claim.min_rtt = rtt(claim.min_rtt, state.port.min_rtt);
					}
					givers
						.entry((path.clone(), id.clone()))
						.or_default()
						.insert(*peer, claim);
				}
			}
			if state.routing().is_none() {
				for prefix in &state.asks {
					askers.entry(prefix.clone()).or_default().insert(*peer);
				}
			}
			assert_eq!(
				self.routing.contains(peer),
				state.routing().is_some() && !state.asks.is_empty(),
				"routing index"
			);
		}
		assert_eq!(self.tx_hops, tx_hops, "sent hops");
		assert_eq!(self.sent_to, sent_to, "sent routes");
		assert_eq!(self.givers, givers, "given claims");
		// Each holder of an ended claim's copy still holds one.
		for (broadcast, held) in &self.withdrawn {
			assert!(!held.is_empty(), "an empty withdrawal");
			for (ended_of, ended) in held {
				assert!(
					!(ended.origins.is_empty() && ended.peers.is_empty()),
					"a withdrawal no copy holds"
				);
				let copy = |by: Of, claim: &Claim<A>| by == *ended_of && claim.item.epoch() <= ended.epoch;
				for origin in &ended.origins {
					let claim = self.known.get(origin).and_then(|known| known.items.get(broadcast));
					assert!(
						claim.is_some_and(|claim| copy(of(claim, *origin), claim)),
						"held by {origin:?}"
					);
				}
				for peer in &ended.peers {
					let claim = givers.get(broadcast).and_then(|claims| claims.get(peer));
					assert!(
						claim.is_some_and(|claim| given_of(claim).is_some_and(|by| copy(by, claim))),
						"held by {peer:?}"
					);
				}
			}
		}
		assert_eq!(self.copies, self.live_copies(), "live copies");
		assert_eq!(self.askers, askers, "askers");
		let mut under: BTreeMap<Path, BTreeMap<N, usize>> = BTreeMap::new();
		for (prefix, peers) in &askers {
			for above in ancestors(prefix) {
				let count = under.entry(above).or_default();
				peers.iter().for_each(|peer| *count.entry(*peer).or_default() += 1);
			}
		}
		assert_eq!(self.under, under, "askers below");
		let mut claimants: BTreeMap<Path, BTreeMap<I, BTreeSet<NodeName>>> = BTreeMap::new();
		for (origin, known) in &self.known {
			if !self.is_self(*origin) {
				let mut inverse: BTreeMap<_, BTreeSet<_>> = BTreeMap::new();
				assert!(known.items.keys().eq(known.revisions.keys()));
				for (name, rev) in &known.revisions {
					inverse.entry(*rev).or_default().insert(name.clone());
				}
				assert_eq!(known.by_revision, inverse);
				let mut different: BTreeMap<_, BTreeSet<_>> = BTreeMap::new();
				for (peer, heard) in &self.heard[origin] {
					for (name, copy) in &heard.items {
						if let Some(shown) = known.items.get(name)
							&& (shown.hops != copy.hops || shown.min_rtt != copy.min_rtt)
						{
							different.entry(*peer).or_default().insert(name.clone());
						}
					}
				}
				assert_eq!(known.different, different);
			}
			for (path, identity) in known.items.keys() {
				let claims = claimants.entry(path.clone()).or_default();
				claims.entry(identity.clone()).or_default().insert(*origin);
			}
		}
		assert_eq!(self.claimants, claimants, "claimants");
		// Every broadcast a claimant's rank decides is ranked, and only ones it claims are.
		let ranked = |broadcast: &Broadcast<I>, origin: &NodeName| {
			(self.ranked.get(origin)).is_some_and(|ranked| ranked.contains(broadcast))
		};
		for (path, claims) in &claimants {
			for (identity, origins) in claims {
				let broadcast = (path.clone(), identity.clone());
				let told = (self.peers.values()).any(|state| {
					let filed = state.told.get(path).and_then(|told| told.get(identity));
					// What an edit moved off it goes without being told again.
					matches!(filed, Some(Told::Filed(_))) && within_any(path, &state.asks)
				});
				let stands = (self.stands.values()).any(|stands| {
					(stands.at.values().filter_map(|at| at.get(identity)?.as_ref())).any(|stand| stand.from == *path)
				});
				if told || stands || origins.len() >= 2 {
					assert!(
						origins.iter().all(|origin| ranked(&broadcast, origin)),
						"unranked {broadcast:?}"
					);
				}
			}
		}
		for (origin, ranked) in &self.ranked {
			assert!(!ranked.is_empty(), "ranked claims");
			let known = self.known.get(origin).map(|known| &known.items);
			assert!(
				(ranked.iter()).all(|broadcast| known.is_some_and(|known| known.contains_key(broadcast))),
				"ranked claims"
			);
		}
		// Rebuilt with what the work count leaves out.
		let work = self.work.get();
		// Each endpoint and scoped neighbour was told what it is shown now, as one that just
		// asked for its prefixes would be: within each, every broadcast at its own path, and at
		// each, every Identity above it.
		fn inside<'a, I: Clone, V>(
			map: &'a BTreeMap<Path, BTreeMap<I, V>>,
			prefix: &'a Path,
		) -> impl Iterator<Item = Broadcast<I>> + 'a {
			(map.get_key_value(prefix).into_iter().chain(below(map, prefix)))
				.flat_map(|(path, at)| at.keys().map(move |identity| (path.clone(), identity.clone())))
		}
		for (peer, state) in &self.peers {
			if state.routing().is_some() {
				continue;
			}
			let mut told: BTreeMap<Path, BTreeMap<I, (Claim<A>, Path)>> = BTreeMap::new();
			for prefix in &state.asks {
				let mut shown: BTreeSet<Broadcast<I>> = inside(&self.claimants, prefix).collect();
				shown.extend(inside(&self.gone, prefix));
				for above in ancestors(prefix).filter(|above| above != prefix) {
					let claimed = self.claimants.get(&above).into_iter().flat_map(BTreeMap::keys);
					let waiting = self.gone.get(&above).into_iter().flat_map(BTreeMap::keys);
					shown.extend(
						claimed
							.chain(waiting)
							.map(|identity| (prefix.clone(), identity.clone())),
					);
				}
				for (path, identity) in shown {
					if let Some(now) = self.shown_afresh(*peer, &path, &identity) {
						told.entry(path).or_default().insert(identity, now);
					}
				}
			}
			let mut was: BTreeMap<Path, BTreeMap<I, (Claim<A>, Path)>> = BTreeMap::new();
			for (path, claims) in &state.told {
				assert!(!claims.is_empty(), "told");
				let claims = claims.iter();
				let claims = claims.map(|(id, told)| (id.clone(), (told.claim(), told.from(path).clone())));
				was.insert(path.clone(), claims.collect());
			}
			if !state.backlog.is_empty() {
				// Whatever it was told so far stands, except where an edit in place moved a prefix
				// and has yet to tell it so.
				let settled = |path: &Path| {
					within_any(path, &state.asks)
						&& !(state.backlog.fills.iter()).any(|fill| match fill.pass {
							Pass::Shed => path.has_prefix(&fill.prefix),
							Pass::Inside | Pass::Above => *path == fill.prefix,
						})
				};
				for (path, claims) in was.iter().filter(|(path, _)| settled(path)) {
					for (identity, was) in claims {
						let now = told.get(path).and_then(|told| told.get(identity));
						assert_eq!(Some(was), now, "what {peer:?} was told at {path}");
					}
				}
				continue;
			}
			assert_eq!(was, told, "what {peer:?} was told");
			let broader = (state.told.values().flat_map(Few::values)).filter(|told| told.broader());
			assert_eq!(
				state.presented,
				broader.count(),
				"what {peer:?} is told above its prefixes"
			);
		}
		for (peer, stands) in &self.stands {
			let mut filings: BTreeMap<I, BTreeSet<Path>> = BTreeMap::new();
			for (at, stands) in &stands.at {
				assert!(!stands.is_empty(), "stands");
				assert!(self.under[at].contains_key(peer), "{peer:?} asks for nothing at {at}");
				for (identity, stand) in stands {
					filings.entry(identity.clone()).or_default().insert(at.clone());
					let tier = self.tier(at, identity, ancestors(at).rev());
					let now = self.stands(*peer, at, identity, &tier);
					assert_eq!(stand.as_deref(), now.as_ref(), "what stands at {at} for {peer:?}");
				}
			}
			assert_eq!(stands.filings, filings, "where {peer:?}'s stands are");
		}
		let origins: BTreeSet<&NodeName> = self.heard.keys().chain(self.ways.keys()).collect();
		for origin in origins {
			let routes: Vec<_> = (self.usable(*origin).iter())
				.map(|mine| (mine.via, mine.offer.rank(), mine.offer.marked))
				.collect();
			let ways = (!routes.is_empty()).then(|| Ways {
				routes,
				best: self.best.get(origin).map(|best| best.via),
			});
			assert_eq!(self.ways.get(origin), ways.as_ref(), "the ways to {origin:?}");
		}
		self.work.set(work);
		let deadlines: BTreeSet<(Instant, Broadcast<I>)> = (self.waiting.iter())
			.map(|(broadcast, at)| (*at, broadcast.clone()))
			.collect();
		assert_eq!(self.deadlines, deadlines, "deadlines");
		let refusals: BTreeSet<(Instant, Broadcast<I>, N)> = (self.refused.iter())
			.flat_map(|(broadcast, by)| by.iter().map(|(peer, until)| (*until, broadcast.clone(), *peer)))
			.collect();
		assert_eq!(self.refusals, refusals, "refusals");
		assert!(self.refused.values().all(|by| !by.is_empty()), "refused by nobody");
		let mut strays: BTreeMap<Broadcast<I>, BTreeMap<N, usize>> = BTreeMap::new();
		for ((path, identity), by) in &self.refused {
			for above in ancestors(path) {
				let peers = strays.entry((above, identity.clone())).or_default();
				by.keys().for_each(|peer| *peers.entry(*peer).or_default() += 1);
			}
		}
		assert_eq!(self.strays, strays, "strays");
		let raised: BTreeSet<(I, Path)> = (self.reader.shown().iter())
			.filter(|(_, shown)| shown.item.above() > 0)
			.map(|(claim, _)| claim.clone())
			.collect();
		assert_eq!(self.raised.filings(), raised, "raised claims");
		for (path, gone) in &self.gone {
			assert!(!gone.is_empty(), "gone");
			for identity in gone.keys() {
				assert!(self.waiting.contains_key(&(path.clone(), identity.clone())), "gone");
			}
		}
		assert!(self.dropped.is_empty(), "dropped");
		for (path, identity) in self.since.keys() {
			let shown = self.reader.get(identity.clone(), path);
			assert!(shown.is_some_and(|shown| !shown.available), "unavailable since");
		}
		for (origin, best) in &self.best {
			assert_eq!(self.marks.contains(origin), best.offer.marked, "marks");
		}
		// A claim is marked exactly when it is filed under the marked identity, whose route
		// is marked, so a marked claim never travels on an unmarked route.
		for (id, marked) in [(self.me, false), (self.me_marked, true)] {
			let items = self.known.get(&id).into_iter().flat_map(|known| known.items.values());
			for claim in items {
				assert_eq!(claim.marked, marked, "a claim under the wrong identity");
			}
		}
		for origin in &self.marks {
			assert!(
				self.best.contains_key(origin) || self.known.contains_key(origin),
				"marks"
			);
		}
		assert!(self.dirty.is_empty(), "refreshed");
	}
}

impl<N: fmt::Debug, I: fmt::Debug, A: fmt::Debug> fmt::Debug for Router<N, I, A> {
	fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
		f.debug_struct("Router")
			.field("me", &self.me)
			.field("best", &self.best)
			.field("closed", &self.closed)
			.finish_non_exhaustive()
	}
}

mod raised;
mod reach;

use raised::Raised;
pub use reach::Standing;
use reach::{Lead, Open};

#[cfg(test)]
mod tests;

#[cfg(kani)]
mod proofs;
