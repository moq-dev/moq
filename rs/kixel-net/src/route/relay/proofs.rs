//! Proves the route and claim steps the router calls are the route algebra's
//! (`rs/kixel-net/verify/route-algebra`) for every input up to a bound, where
//! `tests/algebra.rs` samples them into `Vectors.agda` and `ClaimVectors.agda`.
//!
//! [`extend`] and the `*_key` functions restate `Increasing.agda`'s `extend` and order,
//! and [`RouteLink`] and [`ClaimStep`] the policies of `Route.agda` and `Claim.agda`,
//! over plain numbers: a node is named as `Named.agda` names it, and a cost is a `u128`,
//! which holds any sum of two `u64`s as the algebra's naturals do. Each harness maps the
//! router's values onto the algebra's as the vector generator does and asserts they agree:
//!
//! - A route step is the algebra's on every input, the metric included (`arrive` refuses
//!   a cost past `u64::MAX` exactly where `Route.refuses` does): `own` or `onward`, then
//!   `arrive`, for routes the neighbour learned across up to two nodes; `arrive` at a
//!   receiver holding one floor and one named drain, for routes sent across two with the
//!   drain at either end of the floor or off it, either identity, and across three with
//!   an unmarked drain at its far end; and `arrive` at the hop limit, for routes sent
//!   across 31 and 32.
//! - A claim step is the algebra's except at one boundary: Rust saturates a claim's cost
//!   at [`MAX_COST`] where the algebra always adds, so the costs agree exactly up to
//!   `MAX_COST`, and Rust's is `MAX_COST` past it. `over`, and `exported` then `adopted`,
//!   are proved composed for the publisher's claim and for chains of up to three relays,
//!   and `exported` and `adopted` apart at the chain limit, for chains of 30 and 31.
//! - `order` orders candidates as the algebra's `⊕` does with the sticky tie
//!   `Sticky.Picks` requires, the next hop in use first among candidates of equal rank and
//!   mark; and `claim_order`, led by `precedence`, as `⊕` does, for candidates whose
//!   chains name one to three relays each.
//! - No step panics or improves a rank, a dead hop refusing a route at most, and a
//!   forwarding hop over a port costing at least 1 strictly worsens one; at the hop and
//!   chain limits too.
//!
//! Every length is a constant of its harness: CBMC finishes in minutes only on paths and
//! chains whose lengths it can bound. As the vectors do, the binding leaves out the steps
//! within a domain the algebra's claim path names but Rust's chain does not (the README's
//! "What this does not give"), and checks `Here.dead` only for monotonicity: it refuses
//! nothing the floor does not (`the_floor_refuses_every_dead_hop`).

use std::cmp::{Ordering, Reverse};

use super::*;

/// Whether `a` ranks no better than `b`, lower first. By `cmp`, as every ordering here:
/// Kani 0.68 models `<`, `<=`, `>`, and `>=` on `bool`, and so on a tuple holding one,
/// wrongly, and reports counterexamples that replay clean.
fn no_better<T: Ord>(a: &T, b: &T) -> bool {
	a.cmp(b) != Ordering::Less
}

/// Whether `a` ranks strictly worse than `b`.
fn worse<T: Ord>(a: &T, b: &T) -> bool {
	a.cmp(b) == Ordering::Greater
}

/// Asserts route `out`, `from` taken over a port costing `cost`, ranks no better and is
/// marked if `from` is, and over a port costing at least 1 ranks strictly worse.
fn assert_route_worsened(out: &Offer, from: &Offer, cost: Metric) {
	assert!(no_better(&out.draining, &from.draining) && out.priority <= from.priority && out.cost >= from.cost);
	assert!(no_better(&out.marked, &from.marked));
	assert!(cost == 0 || worse(&out.rank(), &from.rank()));
}

/// Asserts claim `out`, a step from `from`, keeps or worsens its rank, mark, and
/// precedence, and keeps its cost within [`MAX_COST`].
fn assert_claim_kept_or_worse(out: &Claim<Run>, from: &Claim<Run>) {
	assert!(no_better(&out.draining, &from.draining) && out.priority <= from.priority && out.cost >= from.cost);
	assert!(no_better(&out.marked, &from.marked));
	assert!(no_better(&precedence(&out.item), &precedence(&from.item)) && out.cost <= MAX_COST);
}

/// Asserts claim `out`, adopted from `from` over a port costing `cost`, keeps or worsens
/// it, and strictly worsens its rank over a port costing at least 1 unless its cost is
/// [`MAX_COST`] already.
fn assert_claim_adopted(out: &Claim<Run>, from: &Claim<Run>, cost: Metric) {
	assert_claim_kept_or_worse(out, from);
	assert!(cost == 0 || from.cost == MAX_COST || worse(&out.rank(), &from.rank()));
}

/// Asserts claim `out`, `from` exported, keeps its rank, mark, and item.
fn assert_claim_exported(out: &Claim<Run>, from: &Claim<Run>) {
	assert!(out.rank() == from.rank() && out.marked == from.marked && out.item == from.item);
}

// --- The algebra ---

/// A link, near node first, nodes named as `Named.agda` names them.
type Edge = (u64, u64);

/// `Named.relay`.
fn relay_of(node: u64) -> u64 {
	node % 1000
}

/// `Named.mark`.
fn mark_of(node: u64) -> u64 {
	node / 1000
}

/// `Route.metric`.
const METRIC: u128 = u64::MAX as u128;

/// `Route.max-hops`.
const ROUTE_HOPS: usize = 32;

/// `Claim.max-chain`.
const CLAIM_CHAIN: usize = 32;

/// `Increasing.Valid`.
#[derive(Clone, Debug, PartialEq, Eq)]
struct Valid<C, E> {
	lead: C,
	draining: bool,
	penalty: u16,
	cost: u128,
	marked: bool,
	path: Vec<Edge>,
	extra: E,
}

/// `Increasing.Policy`, less the proof obligations.
trait Policy {
	type Lead;
	type Extra;
	fn rise(&self, lead: &Self::Lead) -> Self::Lead;
	fn cost(&self) -> u128;
	fn penalty(&self) -> u16;
	fn drains(&self) -> bool;
	fn marks(&self, edge: Edge, path: &[Edge]) -> bool;
	fn marked(&self) -> bool;
	fn refuses(&self, edge: Edge, v: &Valid<Self::Lead, Self::Extra>) -> bool;
	fn tag(&self, edge: Edge, v: &Valid<Self::Lead, Self::Extra>) -> Self::Extra;
}

type Weight<P> = Valid<<P as Policy>::Lead, <P as Policy>::Extra>;

/// `Increasing.Rule.extend` on a valid route, `None` for `invalid`.
fn extend<P: Policy>(f: &P, (i, j): Edge, v: &Weight<P>) -> Option<Weight<P>> {
	// `(i , j) ⇿ path v`: i is not j, and the path is empty or starts at j.
	let joins = i != j && v.path.first().is_none_or(|&(a, _)| a == j);
	// `i ∈ₚ path v`
	let names = v.path.iter().any(|&(a, b)| a == i || b == i);
	if !joins || names || f.refuses((i, j), v) {
		return None;
	}
	Some(Valid {
		lead: f.rise(&v.lead),
		draining: v.draining || f.drains() || f.marks((i, j), &v.path),
		penalty: f.penalty().max(v.penalty),
		cost: f.cost() + v.cost,
		marked: v.marked || f.marked(),
		path: [(i, j)].into_iter().chain(v.path.iter().copied()).collect(),
		extra: f.tag((i, j), v),
	})
}

/// A session number beside a link. Compared one by one: a `Vec<u64>` compares by
/// `memcmp`, whose byte loop CBMC unwinds eight times per number.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
struct Session(u64);

/// `Route.Link`.
struct RouteLink {
	up: bool,
	cost: u128,
	penalty: u16,
	drains: bool,
	draining: Vec<u64>,
	/// Near relay, far relay, and the highest session closed.
	floors: Vec<(u64, u64, u64)>,
	marked_here: bool,
	marked_there: bool,
	claimed: bool,
	session: u64,
}

impl Policy for RouteLink {
	type Lead = ();
	type Extra = Vec<Session>;

	fn rise(&self, _: &()) {}

	fn cost(&self) -> u128 {
		self.cost
	}

	fn penalty(&self) -> u16 {
		self.penalty
	}

	fn drains(&self) -> bool {
		self.drains
	}

	fn marks(&self, (_, j): Edge, path: &[Edge]) -> bool {
		let mut nodes = [j].into_iter().chain(path.iter().map(|&(_, b)| b));
		nodes.any(|node| self.draining.contains(&node))
	}

	fn marked(&self) -> bool {
		self.marked_here
	}

	fn refuses(&self, _: Edge, v: &Weight<Self>) -> bool {
		let closed = |(&(a, b), &Session(s)): (&Edge, &Session)| {
			(self.floors.iter()).any(|&(near, far, at)| relay_of(a) == near && relay_of(b) == far && s <= at)
		};
		!self.up
			|| (v.path.is_empty() && !self.claimed)
			|| (v.marked && self.marked_there)
			|| ROUTE_HOPS <= v.path.len() + 1
			|| METRIC < self.cost + v.cost
			|| v.path.iter().zip(&v.extra).any(closed)
	}

	fn tag(&self, _: Edge, v: &Weight<Self>) -> Vec<Session> {
		[Session(self.session)]
			.into_iter()
			.chain(v.extra.iter().copied())
			.collect()
	}
}

type Route = Weight<RouteLink>;

/// How `Route.OV` orders a route, lower first.
type RouteKey = (bool, u16, u128, bool, usize, Vec<(u64, u64, u64, u64)>, Vec<Session>);

/// `Route.OV`'s key: lead, draining, penalty, cost, mark, length, then `OP` (each link by
/// its near node and the far node's relay, mark, and name), then the sessions.
fn route_key(v: &Route) -> RouteKey {
	let path = v.path.iter().map(|&(a, b)| (a, relay_of(b), mark_of(b), b)).collect();
	(
		v.draining,
		v.penalty,
		v.cost,
		v.marked,
		v.path.len(),
		path,
		v.extra.clone(),
	)
}

/// `Claim.Precedence`: how far below its own path a claim is shown, and its run.
type Lead = (u64, Option<u64>);

/// `Claim.OC`'s key: the distance, then no run before any, then the newer run.
fn lead_key((above, run): Lead) -> (u64, (u64, Reverse<u64>)) {
	let run = match run {
		None => (0, Reverse(0)),
		Some(n) => (1, Reverse(n)),
	};
	(above, run)
}

/// `Claim.Step`.
struct ClaimStep {
	up: bool,
	cost: u128,
	penalty: u16,
	drains: bool,
	marked_here: bool,
	marked_there: bool,
	adopts: bool,
	lowered: u64,
	run: Option<u64>,
	top: Lead,
	me: u64,
	giver: u64,
}

/// The claimant, relay and mark, and the holder's key for the giver.
type ClaimExtra = ((u64, u64), u64);

impl Policy for ClaimStep {
	type Lead = Lead;
	type Extra = ClaimExtra;

	fn rise(&self, &(above, run): &Lead) -> Lead {
		(above + self.lowered, run.or(self.run))
	}

	fn cost(&self) -> u128 {
		self.cost
	}

	fn penalty(&self) -> u16 {
		self.penalty
	}

	fn drains(&self) -> bool {
		self.drains
	}

	fn marks(&self, _: Edge, _: &[Edge]) -> bool {
		false
	}

	fn marked(&self) -> bool {
		self.marked_here
	}

	fn refuses(&self, _: Edge, v: &Weight<Self>) -> bool {
		!self.up
			|| (v.marked && self.marked_there)
			|| (self.adopts && CLAIM_CHAIN <= v.path.len())
			|| worse(&lead_key(self.rise(&v.lead)), &lead_key(self.top))
	}

	fn tag(&self, _: Edge, v: &Weight<Self>) -> ClaimExtra {
		match self.adopts {
			true => ((self.me, u64::from(v.marked || self.marked_here)), self.giver),
			false => (v.extra.0, 0),
		}
	}
}

type Held = Weight<ClaimStep>;

/// How `Claim`'s `OV` orders a claim, lower first.
type ClaimKey = (
	(u64, (u64, Reverse<u64>)),
	bool,
	u16,
	u128,
	bool,
	usize,
	ClaimExtra,
	Vec<Edge>,
);

/// `Claim`'s `OV` key: lead, draining, penalty, cost, mark, length, then the claimant
/// and giver, then the path.
fn claim_key(v: &Held) -> ClaimKey {
	let lead = lead_key(v.lead);
	(
		lead,
		v.draining,
		v.penalty,
		v.cost,
		v.marked,
		v.path.len(),
		v.extra,
		v.path.clone(),
	)
}

// --- The router's values, as the algebra names them (`tests/algebra.rs`) ---
//
// Every length is a constant of the harness, and the binding reads a path only once it
// is copied into an array of that length: CBMC does not carry a length through an
// `Arc<[_]>` it collected, and every loop over one it cannot bound grows the formula
// past what a harness proves in minutes.

/// The node receiving every route here: relay 1.
const ME: NodeName = NodeName {
	relay: Id::new(1).unwrap(),
	marked: false,
};

/// How `Named.agda` names a Node ID.
fn named(node: NodeName) -> u64 {
	1000 * u64::from(node.marked) + node.relay.get()
}

/// How far a priority sits below the highest.
fn penalty(priority: i8) -> u16 {
	(i16::from(i8::MAX) - i16::from(priority)).unsigned_abs()
}

/// The hops of a path that crosses `N` nodes, failing the proof where it does not.
fn hops<const N: usize>(path: &[Hop]) -> [Hop; N] {
	path.try_into().unwrap()
}

/// `offer`, along `hops`, as the node holding it holds it, its own hop last: its path
/// from that node to the one it leads to, each link with the session its nearer end
/// holds it on.
fn weight<const N: usize>(hops: &[Hop; N], offer: &Offer) -> Route {
	Valid {
		lead: (),
		draining: offer.draining,
		penalty: penalty(offer.priority),
		cost: offer.cost.into(),
		marked: offer.marked,
		path: (1..N)
			.rev()
			.map(|at| (named(hops[at].node), named(hops[at - 1].node)))
			.collect(),
		extra: (1..N).rev().map(|at| Session(hops[at].session)).collect(),
	}
}

/// The algebra's route for `offer`, which crosses `N` nodes, as the receiver holds it
/// with its own hop on `session` after them: `H` is `N + 1`.
fn at_me<const N: usize, const H: usize>(offer: &Offer, session: u64) -> Route {
	const {
		assert!(H == N + 1);
	}
	let path: [Hop; N] = hops(&offer.path);
	let me = Hop { node: ME, session };
	weight(
		&std::array::from_fn::<_, H, _>(|at| path.get(at).copied().unwrap_or(me)),
		offer,
	)
}

/// What a neighbour holds for one forwarding node.
enum Holds {
	/// Its route to itself.
	Own,
	/// Its marked identity's route.
	Marked,
	/// A route it learned, as it holds it.
	Learned(Offer),
}

/// A routing neighbour of the receiver.
struct Neighbour {
	node: NodeName,
	/// Its session to its next hop.
	session: u64,
	holds: Holds,
	/// It announces a claim under its own Node ID.
	claimed: bool,
}

impl Neighbour {
	/// What it sends the receiver over a link it marked when `upstream`, as the router does.
	fn sent(&self, upstream: bool) -> Option<Offer> {
		match &self.holds {
			Holds::Own if !self.claimed => None,
			Holds::Own => Offer::own(self.node, self.node, upstream),
			Holds::Marked => Offer::own(self.node, marked_id(self.node), upstream),
			Holds::Learned(best) => best.onward(self.node, self.session, ME, upstream),
		}
	}

	/// Its route as the algebra holds it, before its own send filters: the trivial route,
	/// that route over the free, marked link from its marked identity, or the route it
	/// learned with its own hop.
	fn route(&self) -> Offer {
		let own = Hop {
			node: self.node,
			session: 0,
		};
		let trivial = |path: Vec<Hop>, marked| Offer {
			min_rtt: None,
			path: path.into(),
			draining: false,
			priority: i8::MAX,
			cost: 0,
			marked,
		};
		match &self.holds {
			Holds::Own => trivial(vec![own], false),
			Holds::Marked => trivial(
				vec![
					Hop {
						node: marked_id(self.node),
						session: 0,
					},
					own,
				],
				true,
			),
			Holds::Learned(best) => {
				let hop = Hop {
					node: self.node,
					session: self.session,
				};
				Offer {
					path: best.path.iter().copied().chain([hop]).collect(),
					..best.clone()
				}
			}
		}
	}
}

/// The receiver's side of the link to a neighbour.
struct Link {
	port: Port,
	/// The neighbour sent GOAWAY.
	draining: bool,
	/// The neighbour marked the link.
	marked_there: bool,
	/// The receiver's session on the link.
	session: u64,
}

/// What the receiver holds: at most one floor and one named drain, and no dead hop or
/// one.
struct State {
	floor: Option<((Id, Id), u64)>,
	drain: Option<NodeName>,
	closed: BTreeMap<(Id, Id), u64>,
	dead: BTreeMap<Hop, NodeName>,
	draining: BTreeSet<NodeName>,
}

impl State {
	fn here(&self) -> Here<'_> {
		Here {
			closed: &self.closed,
			dead: &self.dead,
			draining: &self.draining,
		}
	}
}

/// The route `neighbour` sends across `N` nodes over `link`, as the receiver takes it.
fn cross<const N: usize>(state: &State, link: &Link, neighbour: &Neighbour) -> Option<Offer> {
	let sent = neighbour.sent(link.marked_there)?;
	// The same route, its path copied into one CBMC knows the length of.
	let sent = Offer {
		path: Arc::from(hops::<N>(&sent.path)),
		..sent
	};
	state.here().arrive(&link.port, link.draining, &sent)
}

/// The algebra's link from the receiver to `neighbour`.
fn route_link(state: &State, link: &Link, neighbour: &Neighbour) -> RouteLink {
	let floors = state.floor.map(|((near, far), at)| (near.get(), far.get(), at));
	RouteLink {
		up: true,
		cost: link.port.cost.into(),
		penalty: penalty(link.port.priority),
		drains: link.draining,
		draining: state.drain.map(named).into_iter().collect(),
		floors: floors.into_iter().collect(),
		marked_here: link.port.upstream,
		marked_there: link.marked_there,
		claimed: neighbour.claimed,
		session: link.session,
	}
}

/// The algebra's step for the route `neighbour` holds across `N` nodes.
fn route_step<const N: usize>(state: &State, link: &Link, neighbour: &Neighbour) -> Option<Route> {
	let route = neighbour.route();
	let edge = (named(ME), named(neighbour.node));
	extend(
		&route_link(state, link, neighbour),
		edge,
		&weight(&hops::<N>(&route.path), &route),
	)
}

// --- Bounded inputs ---

/// A relay in `lo..=hi`.
fn any_relay(lo: u64, hi: u64) -> Id {
	let relay: u64 = kani::any();
	kani::assume((lo..=hi).contains(&relay));
	Id::new(relay).unwrap()
}

fn any_node(lo: u64, hi: u64) -> NodeName {
	NodeName {
		relay: any_relay(lo, hi),
		marked: kani::any(),
	}
}

/// `N` hops among relays `1..=relays`, any of them marked.
fn any_path<const N: usize>(relays: u64) -> Vec<Hop> {
	(0..N)
		.map(|_| Hop {
			node: any_node(1, relays),
			session: kani::any(),
		})
		.collect()
}

/// `N` distinct unmarked relays from 10 up, each hop on session 1.
fn long_path<const N: usize>() -> Vec<Hop> {
	(0..N as u64)
		.map(|at| Hop {
			node: NodeName::new(Id::new(10 + at).unwrap()),
			session: 1,
		})
		.collect()
}

fn any_offer(path: Vec<Hop>) -> Offer {
	Offer {
		min_rtt: kani::any(),
		path: path.into(),
		draining: kani::any(),
		priority: kani::any(),
		cost: kani::any(),
		marked: kani::any(),
	}
}

fn any_port() -> Port {
	Port {
		min_rtt: kani::any(),
		cost: kani::any(),
		priority: kani::any(),
		upstream: kani::any(),
		local: false,
		view_local: false,
		reach: true,
		role: Role::Endpoint,
	}
}

fn any_link() -> Link {
	Link {
		port: any_port(),
		draining: kani::any(),
		marked_there: kani::any(),
		session: kani::any(),
	}
}

/// A receiver that knows nothing closed or draining.
fn empty_state() -> State {
	State {
		floor: None,
		drain: None,
		closed: BTreeMap::new(),
		dead: BTreeMap::new(),
		draining: BTreeSet::new(),
	}
}

/// A neighbour among relays 2 to 4 that holds `holds`.
fn any_neighbour(holds: Holds) -> Neighbour {
	let neighbour = Neighbour {
		node: NodeName::new(any_relay(2, 4)),
		session: kani::any(),
		holds,
		claimed: kani::any(),
	};
	// A path names a marked identity only as the node it leads to, followed by its node.
	kani::assume(marked_well(&neighbour.route().path));
	neighbour
}

// --- Routes ---
//
// A lookup in a map CBMC cannot bound costs it more than the rest of a step, so the
// route steps split in two. `own` and `onward` at the neighbour, then `arrive`, are the
// algebra's at a receiver that knows nothing closed or draining; and `arrive` is the
// algebra's at one holding a floor and a named drain (`arrivals_as_the_algebra` says
// which), for every route `onward` sends, one that names no relay of the receiver's. A
// floor or a named drain only refuses or drains in both, so together they cover the step
// over every link, at a receiver holding at most one floor and one named drain; more of
// either is left out.

/// `own` or `onward` at `neighbour`, which sends a route across `N` nodes, then `arrive`
/// at a receiver that knows nothing closed or draining, is the algebra's `extend` over
/// every link; `H` is `N + 1`.
fn steps_as_the_algebra<const N: usize, const H: usize>(neighbour: Neighbour) -> Option<Offer> {
	let (state, link) = (empty_state(), any_link());
	let router = cross::<N>(&state, &link, &neighbour);
	kani::cover!(router.is_some());
	let taken = router.as_ref().map(|offer| at_me::<N, H>(offer, link.session));
	assert!(taken == route_step::<N>(&state, &link, &neighbour));
	router
}

#[kani::proof]
#[kani::unwind(3)]
fn own_routes_step_as_the_algebra() {
	steps_as_the_algebra::<1, 2>(any_neighbour(Holds::Own));
}

#[kani::proof]
#[kani::unwind(4)]
fn marked_routes_step_as_the_algebra() {
	steps_as_the_algebra::<2, 3>(any_neighbour(Holds::Marked));
}

/// A route the neighbour learned across `L` nodes, any of them the receiver or marked,
/// and sends across `N`, which is `L + 1`.
fn learned_routes_step_as_the_algebra<const L: usize, const N: usize, const H: usize>() {
	steps_as_the_algebra::<N, H>(any_neighbour(Holds::Learned(any_offer(any_path::<L>(5)))));
}

#[kani::proof]
#[kani::unwind(4)]
fn one_hop_routes_step_as_the_algebra() {
	learned_routes_step_as_the_algebra::<1, 2, 3>();
}

#[kani::proof]
#[kani::unwind(5)]
fn two_hop_routes_step_as_the_algebra() {
	learned_routes_step_as_the_algebra::<2, 3, 4>();
}

/// `arrive` takes a route sent across `N` distinct relays, every hop on session 1, only
/// below the hop limit and the metric, where the algebra's `extend` refuses one whose
/// path at the neighbour, `N - 1` links, would grow to `max-hops`. CBMC cannot carry a
/// path this long through `onward` and the binding in minutes, so the limit is proved on
/// `arrive` alone, the one step that checks it, and the shorter harnesses prove the steps
/// composed.
fn arrivals_at_the_hop_limit<const N: usize>() {
	let path: [Hop; N] = hops(&long_path::<N>());
	let sent = Offer {
		path: Arc::from(path),
		..any_offer(Vec::new())
	};
	let (state, port) = (empty_state(), any_port());
	let router = state.here().arrive(&port, kani::any(), &sent);
	let refused = ROUTE_HOPS <= (N - 1) + 1 || METRIC < u128::from(port.cost) + u128::from(sent.cost);
	assert!(router.is_some() == !refused);
	if let Some(out) = router {
		assert!(hops::<N>(&out.path) == path);
		assert_route_worsened(&out, &sent, port.cost);
	}
}

#[kani::proof]
#[kani::unwind(34)]
fn routes_below_the_hop_limit_arrive() {
	arrivals_at_the_hop_limit::<{ MAX_HOPS - 1 }>();
}

#[kani::proof]
#[kani::unwind(34)]
fn routes_at_the_hop_limit_are_refused() {
	arrivals_at_the_hop_limit::<MAX_HOPS>();
}

/// `arrive` is the algebra's `extend` at a receiver holding one floor and one named
/// drain, for a route sent across `N` nodes among relays 2 to 5 that names no relay of
/// the receiver's, as `onward` sends; `H` is `N + 1`. The router names no node draining, but
/// [`Here::draining`] stays public, so its rule stays proved. It never improves the route's rank,
/// and over a port costing at least 1 it strictly worsens it.
///
/// The floor joins relays 2 and 3, at any session, and the drain names relay `DRAIN`,
/// its marked identity when `MARKED`. `arrive` and `extend` read a path's relays only by
/// equality with the floor's, the drain's, and the receiver's, so a drain naming relay 2,
/// 3, or 4 stands for one naming the floor's near relay, its far one, or one the floor
/// does not join, each of the path's nodes being one of theirs, either identity, or one
/// neither names. Each is a constant: a floor or a drain symbolic in its relay or identity
/// runs CBMC out of memory.
fn arrivals_as_the_algebra<const N: usize, const H: usize, const DRAIN: u64, const MARKED: bool>() {
	let path: [Hop; N] = std::array::from_fn(|_| Hop {
		node: any_node(2, 5),
		session: kani::any(),
	});
	kani::assume(marked_well(&path));
	let sent = Offer {
		path: Arc::from(path),
		..any_offer(Vec::new())
	};
	let floor = ((Id::new(2).unwrap(), Id::new(3).unwrap()), kani::any());
	let drain = NodeName {
		relay: Id::new(DRAIN).unwrap(),
		marked: MARKED,
	};
	let mut state = State {
		floor: Some(floor),
		drain: Some(drain),
		..empty_state()
	};
	state.closed.insert(floor.0, floor.1);
	state.draining.insert(drain);
	let link = Link {
		marked_there: false,
		..any_link()
	};

	let router = state.here().arrive(&link.port, link.draining, &sent);
	kani::cover!(router.is_some());
	if let Some(out) = &router {
		assert_route_worsened(out, &sent, link.port.cost);
	}
	let neighbour = Neighbour {
		node: path[N - 1].node,
		session: path[N - 1].session,
		holds: Holds::Own,
		claimed: true,
	};
	let edge = (named(ME), named(neighbour.node));
	let algebra = extend(&route_link(&state, &link, &neighbour), edge, &weight(&path, &sent));
	assert!(router.as_ref().map(|offer| at_me::<N, H>(offer, link.session)) == algebra);
	// Freeing the maps proves nothing here, and costs CBMC more than the rest.
	std::mem::forget(state);
}

#[kani::proof]
#[kani::unwind(4)]
fn routes_arrive_by_a_drain_off_the_floor_as_the_algebra() {
	arrivals_as_the_algebra::<2, 3, 4, false>();
}

#[kani::proof]
#[kani::unwind(4)]
fn routes_arrive_by_a_marked_drain_off_the_floor_as_the_algebra() {
	arrivals_as_the_algebra::<2, 3, 4, true>();
}

#[kani::proof]
#[kani::unwind(4)]
fn routes_arrive_by_a_drain_at_the_near_end_as_the_algebra() {
	arrivals_as_the_algebra::<2, 3, 2, false>();
}

#[kani::proof]
#[kani::unwind(4)]
fn routes_arrive_by_a_marked_drain_at_the_near_end_as_the_algebra() {
	arrivals_as_the_algebra::<2, 3, 2, true>();
}

#[kani::proof]
#[kani::unwind(4)]
fn routes_arrive_by_a_drain_at_the_far_end_as_the_algebra() {
	arrivals_as_the_algebra::<2, 3, 3, false>();
}

#[kani::proof]
#[kani::unwind(4)]
fn routes_arrive_by_a_marked_drain_at_the_far_end_as_the_algebra() {
	arrivals_as_the_algebra::<2, 3, 3, true>();
}

/// A longer path, by an unmarked drain at the floor's far end.
#[kani::proof]
#[kani::unwind(5)]
fn three_hop_routes_arrive_as_the_algebra() {
	arrivals_as_the_algebra::<3, 4, 3, false>();
}

/// No route step panics or improves a rank, and a forwarding hop, `onward` then `arrive`
/// over a port costing at least 1, strictly worsens one, a dead hop refusing it at most.
#[kani::proof]
#[kani::unwind(4)]
fn a_route_hop_strictly_worsens_a_route() {
	let me = any_node(1, 4);
	let origin = if kani::any() { marked_id(me) } else { me };
	let upstream: bool = kani::any();
	if let Some(own) = Offer::own(me, origin, upstream) {
		// The trivial route: the least rank there is.
		assert!(own.rank() == (false, Reverse(i8::MAX), 0) && own.marked == origin.marked);
	}

	let path: [Hop; 2] = hops(&any_path::<2>(4));
	let offer = Offer {
		path: Arc::from(path),
		..any_offer(Vec::new())
	};
	let (session, to): (u64, NodeName) = (kani::any(), any_node(1, 4));
	let sent = offer.onward(me, session, to, upstream);
	if let Some(sent) = &sent {
		let [first, second, last] = hops(&sent.path);
		assert!(sent.rank() == offer.rank() && sent.marked == offer.marked);
		assert!([first, second] == path && last == Hop { node: me, session });
	}

	let mut state = empty_state();
	let dead = Hop {
		node: any_node(1, 4),
		session: kani::any(),
	};
	state.dead.insert(dead, any_node(1, 4));
	let (port, draining) = (any_port(), kani::any());
	let hop = sent.and_then(|sent| state.here().arrive(&port, draining, &sent));
	kani::cover!(hop.is_some());
	if let Some(hop) = hop {
		assert_route_worsened(&hop, &offer, port.cost);
	}
	std::mem::forget(state);
}

/// `order` is the algebra's order between two neighbours' routes heard across `A` and
/// `B` nodes (`A1` and `B1` are one more) with the sticky tie `Sticky.Picks` requires:
/// rank and mark, then the route from the next hop in use, then the fixed order `⊕`
/// chooses by, which alone orders them with no next hop in use.
fn routes_order_as_the_algebra<const A: usize, const A1: usize, const B: usize, const B1: usize>() {
	fn candidate(path: Vec<Hop>) -> (Best<u64>, u64) {
		let offer = any_offer(path);
		(
			Best {
				via: kani::any(),
				offer,
			},
			kani::any(),
		)
	}
	let ((a, at_a), (b, at_b)) = (candidate(any_path::<A>(4)), candidate(any_path::<B>(4)));
	// No two candidates at one node share a neighbour.
	kani::assume(hops::<A>(&a.offer.path)[A - 1].node != hops::<B>(&b.offer.path)[B - 1].node);
	let current: Option<u64> = kani::any();
	// `Sticky.key`, the rank and mark, then whether the route is from the next hop in use.
	let sticky = |v: Route, via| {
		(
			(v.draining, v.penalty, v.cost, v.marked),
			Reverse(current == Some(via)),
			route_key(&v),
		)
	};
	let (route_a, route_b) = (at_me::<A, A1>(&a.offer, at_a), at_me::<B, B1>(&b.offer, at_b));
	let fixed = route_key(&route_a).cmp(&route_key(&route_b));
	let algebra = sticky(route_a, a.via).cmp(&sticky(route_b, b.via));
	// The next hop in use reverses the fixed order somewhere: either way round, as the
	// unequal lengths fix which one the fixed order prefers.
	kani::cover!(fixed != algebra);
	assert!(order(&a, current).cmp(&order(&b, current)) == algebra);
}

#[kani::proof]
#[kani::unwind(4)]
fn routes_of_one_length_order_as_the_algebra() {
	routes_order_as_the_algebra::<2, 3, 2, 3>();
}

#[kani::proof]
#[kani::unwind(4)]
fn routes_of_two_lengths_order_as_the_algebra() {
	routes_order_as_the_algebra::<1, 2, 2, 3>();
}

// --- Claims ---

/// What the proof names the publisher and the broadcast it publishes (`Claim.agda`).
const PUBLISHER: u64 = 2;
const BROADCAST: u64 = 1;

/// Attributes with an epoch and a distance, as a restarted publisher's claims, or a
/// broader claim presented at a narrower path, carry.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct Run {
	epoch: u64,
	above: u64,
}

impl Item for Run {
	fn lowered(&self, by: u64) -> Self {
		Self {
			above: self.above + by,
			..*self
		}
	}

	fn above(&self) -> u64 {
		self.above
	}

	fn epoch(&self) -> u64 {
		self.epoch
	}
}

/// How a node holds a claim.
#[derive(Clone, Copy)]
enum Kind {
	/// The publisher's own.
	Published,
	/// The node's own, taken from a giver it keys so.
	Own { giver: u64 },
	/// Another node's of its routing domain, over its route there.
	Over { origin: NodeName },
}

/// A claim as a node holds it.
struct Holding {
	holder: NodeName,
	/// As it stands at the holder.
	claim: Claim<Run>,
	kind: Kind,
}

impl Holding {
	/// Its claimant, and the holder's key for its giver.
	fn extra(&self) -> (NodeName, u64) {
		match self.kind {
			Kind::Published => (self.holder, 0),
			Kind::Own { giver } => (
				NodeName {
					marked: self.claim.marked,
					..self.holder
				},
				giver,
			),
			Kind::Over { origin } => (origin, 0),
		}
	}

	/// The relays that handed it on, from the holder to the publisher and its broadcast:
	/// the holder, where it holds another node's claim, then its chain of `C` relays
	/// backward. `N` is their count.
	fn nodes<const C: usize, const N: usize>(&self) -> [u64; N] {
		let chain: [Id; C] = self.claim.chain[..].try_into().unwrap();
		let holder = match self.kind {
			Kind::Over { .. } => Some(self.holder.relay.get()),
			Kind::Published | Kind::Own { .. } => None,
		};
		assert!(N == usize::from(holder.is_some()) + C + 2);
		std::array::from_fn(|at| {
			let at = match holder {
				Some(holder) if at == 0 => return holder,
				Some(_) => at - 1,
				None => at,
			};
			match at.checked_sub(C) {
				None => chain[C - 1 - at].get(),
				Some(0) => PUBLISHER,
				Some(_) => BROADCAST,
			}
		})
	}

	/// The algebra's claim as its holder holds it, along a chain of `C` relays that names
	/// `N` nodes.
	fn weight<const C: usize, const N: usize>(&self) -> Held {
		let nodes = self.nodes::<C, N>();
		let (claimant, giver) = self.extra();
		let claim = &self.claim;
		Valid {
			lead: (claim.item.above, Some(claim.item.epoch)),
			draining: claim.draining,
			penalty: penalty(claim.priority),
			cost: claim.cost.into(),
			marked: claim.marked,
			path: (1..N).map(|at| (nodes[at - 1], nodes[at])).collect(),
			extra: ((claimant.relay.get(), u64::from(claimant.marked)), giver),
		}
	}
}

/// One way a claim steps into a node.
enum Way {
	/// `from` tells the node the claim across a grant, or as its endpoint.
	Adopt {
		from: Holding,
		/// The giver marked the link.
		marked_there: bool,
		/// How far below the claim's path the node is shown it.
		by: u64,
		/// The node's port to the giver.
		port: Port,
		/// The giver sent GOAWAY.
		draining: bool,
		/// The node's key for the giver.
		giver: u64,
	},
	/// The node takes the claim of `from`, an announcer of its routing domain, over its
	/// route there.
	Over { from: Holding, route: Offer },
}

/// A claim stepping into node `to`, which knows of a claim of precedence `top`.
struct Taken {
	to: NodeName,
	way: Way,
	top: Precedence,
}

impl Taken {
	fn from(&self) -> &Holding {
		match &self.way {
			Way::Adopt { from, .. } | Way::Over { from, .. } => from,
		}
	}

	/// The claim as the router takes it, or `None` where it is refused: as `closest`
	/// passes over one below the best precedence it knows.
	fn taken(&self) -> Option<Holding> {
		let held = match &self.way {
			Way::Adopt {
				from,
				marked_there,
				by,
				port,
				draining,
				giver,
			} => {
				// An endpoint tells its own claim as it is; a relay exports it, lowered. The
				// router lowers it once exported, but `lowered` changes only the item, which
				// `exported` never reads, and every copy of a chain grown by a push costs CBMC
				// far more than the last.
				let told = match from.kind {
					Kind::Published => from.claim.clone(),
					_ => from
						.claim
						.lowered(*by)
						.exported(from.holder.relay, true, *marked_there)?,
				};
				let mut claim = told.adopted(self.to.relay, true, port)?;
				// As `restate` takes it from a giver that sent GOAWAY.
				claim.draining |= draining;
				Holding {
					holder: self.to,
					claim,
					kind: Kind::Own { giver: *giver },
				}
			}
			Way::Over { from, route } => Holding {
				holder: self.to,
				claim: from.claim.over(route),
				kind: Kind::Over { origin: from.extra().0 },
			},
		};
		(precedence(&held.claim.item).cmp(&self.top) != Ordering::Greater).then_some(held)
	}

	/// The algebra's result for a claim whose chain names `C` relays and `N` nodes, its
	/// cost saturated at `MAX_COST` as Rust's is: the one boundary where the two differ.
	fn algebra<const C: usize, const N: usize>(&self) -> Option<Held> {
		let (above, Reverse(epoch)) = self.top;
		let step = match &self.way {
			Way::Adopt {
				marked_there,
				by,
				port,
				draining,
				giver,
				..
			} => ClaimStep {
				up: port.cost == 0 || self.from().claim.hops.is_none_or(|hops| hops < 32),
				cost: port.cost.into(),
				penalty: penalty(port.priority),
				drains: *draining,
				marked_here: port.upstream,
				marked_there: *marked_there,
				adopts: true,
				lowered: *by,
				run: None,
				top: (above, Some(epoch)),
				me: self.to.relay.get(),
				giver: *giver,
			},
			Way::Over { route, .. } => ClaimStep {
				up: true,
				cost: route.cost.into(),
				penalty: penalty(route.priority),
				drains: route.draining,
				marked_here: route.marked,
				marked_there: false,
				adopts: false,
				lowered: 0,
				run: None,
				top: (above, Some(epoch)),
				me: self.to.relay.get(),
				giver: 0,
			},
		};
		let from = self.from();
		let edge = (self.to.relay.get(), from.nodes::<C, N>()[0]);
		let mut held = extend(&step, edge, &from.weight::<C, N>())?;
		held.cost = held.cost.min(MAX_COST.into());
		Some(held)
	}
}

/// `N` distinct relays among `3..=relays`.
fn any_chain<const N: usize>(relays: u64) -> Vec<Id> {
	let chain: [Id; N] = std::array::from_fn(|_| any_relay(3, relays));
	for at in 0..N {
		kani::assume(!chain[..at].contains(&chain[at]));
	}
	chain.into()
}

/// A claim with `chain`, its cost within the metric as every claim's is.
fn any_claim(chain: Vec<Id>) -> Claim<Run> {
	let item = Run {
		epoch: kani::any(),
		above: kani::any(),
	};
	kani::assume(item.above <= 4);
	let claim = Claim {
		min_rtt: kani::any(),
		hops: kani::any(),
		item,
		cost: kani::any(),
		priority: kani::any(),
		draining: kani::any(),
		unavailable: false,
		chain,
		marked: kani::any(),
	};
	kani::assume(claim.cost <= MAX_COST);
	kani::assume(claim.hops.is_none_or(|n| n <= 32));
	claim
}

/// What the publisher announces.
fn published() -> Holding {
	Holding {
		holder: NodeName::new(Id::new(PUBLISHER).unwrap()),
		claim: Claim {
			min_rtt: Some(0),
			hops: Some(0),
			item: Run {
				epoch: kani::any(),
				above: 0,
			},
			cost: 0,
			priority: i8::MAX,
			draining: false,
			unavailable: false,
			chain: Vec::new(),
			marked: false,
		},
		kind: Kind::Published,
	}
}

/// Relay `holder`'s own claim, its chain `before` and then `holder`.
fn own<const B: usize>(holder: NodeName, before: [Id; B]) -> Holding {
	kani::assume(!before.contains(&holder.relay));
	let chain = before.into_iter().chain([holder.relay]).collect();
	Holding {
		holder,
		claim: any_claim(chain),
		kind: Kind::Own { giver: kani::any() },
	}
}

/// Relay `giver`'s claim of `origin`'s, announced in its domain, its chain `before` and
/// then `origin`: one that left the giver's domain and came back is the case the proof
/// leaves out.
fn over<const B: usize>(giver: NodeName, origin: NodeName, before: [Id; B]) -> Holding {
	kani::assume(origin.relay != giver.relay && !before.contains(&origin.relay) && !before.contains(&giver.relay));
	let chain = before.into_iter().chain([origin.relay]).collect();
	Holding {
		holder: giver,
		claim: any_claim(chain),
		kind: Kind::Over {
			origin: NodeName {
				marked: kani::any(),
				..origin
			},
		},
	}
}

/// `N` distinct relays among `3..=relays`, as an array.
fn any_before<const N: usize>(relays: u64) -> [Id; N] {
	any_chain::<N>(relays).try_into().unwrap()
}

/// The best precedence a node knows of.
fn any_top() -> Precedence {
	let above: u64 = kani::any();
	kani::assume(above <= 5);
	(above, Reverse(kani::any()))
}

/// `from` telling `to` its claim, across a grant or as its endpoint.
fn adopt(to: NodeName, from: Holding) -> Taken {
	kani::assume(from.holder.relay != to.relay);
	let endpoint = matches!(from.kind, Kind::Published);
	let by: u64 = kani::any();
	kani::assume(by <= 1 && !(endpoint && by > 0));
	Taken {
		to,
		way: Way::Adopt {
			from,
			marked_there: !endpoint && kani::any(),
			by,
			port: any_port(),
			draining: kani::any(),
			giver: kani::any(),
		},
		top: any_top(),
	}
}

/// The route to `from`'s holder, an announcer of `to`'s domain that `to` takes the claim
/// of: no node within a domain checks the chain, so the receiver on it is the case the
/// proof leaves out.
fn route_to(to: NodeName, from: &Holding) -> Offer {
	kani::assume(from.holder.relay != to.relay && !from.claim.chain.contains(&to.relay));
	Offer {
		path: [Hop {
			node: from.holder,
			session: 0,
		}]
		.into(),
		..any_offer(Vec::new())
	}
}

/// The router takes the claim as the algebra's `extend` does, up to the saturated cost:
/// `C` and `N` count the relays and nodes the giver's chain names, `C2` and `N2` the
/// taker's.
fn claim_steps_as_the_algebra<const C: usize, const N: usize, const C2: usize, const N2: usize>(
	taken: &Taken,
) -> Option<Holding> {
	let router = taken.taken();
	kani::cover!(router.is_some());
	assert!(router.as_ref().map(Holding::weight::<C2, N2>) == taken.algebra::<C, N>());
	router
}

/// Any relay among `3..=6` but `to`.
fn any_other(to: NodeName) -> NodeName {
	let node = NodeName::new(any_relay(3, 6));
	kani::assume(node != to);
	node
}

#[kani::proof]
#[kani::unwind(4)]
fn published_claims_step_as_the_algebra() {
	let to = NodeName::new(any_relay(3, 6));
	claim_steps_as_the_algebra::<0, 2, 1, 3>(&adopt(to, published()));
}

#[kani::proof]
#[kani::unwind(6)]
fn own_claims_step_as_the_algebra() {
	let to = NodeName::new(any_relay(3, 6));
	let from = own(any_other(to), any_before::<1>(6));
	claim_steps_as_the_algebra::<2, 4, 3, 5>(&adopt(to, from));
}

#[kani::proof]
#[kani::unwind(7)]
fn domain_claims_step_as_the_algebra() {
	let to = NodeName::new(any_relay(3, 6));
	let from = over(any_other(to), NodeName::new(any_relay(3, 6)), any_before::<1>(6));
	claim_steps_as_the_algebra::<2, 5, 4, 6>(&adopt(to, from));
}

#[kani::proof]
#[kani::unwind(6)]
fn claims_step_over_a_domain_as_the_algebra() {
	let to = NodeName::new(any_relay(3, 6));
	let from = own(any_other(to), any_before::<1>(6));
	let route = route_to(to, &from);
	let taken = Taken {
		to,
		way: Way::Over { from, route },
		top: any_top(),
	};
	claim_steps_as_the_algebra::<2, 4, 2, 5>(&taken);
}

/// A claim whose chain names `C` distinct relays from 10 up, each a fresh copy: CBMC
/// cannot carry a chain this long through the copies `exported`, `lowered`, and
/// `adopted` each make, so at the limit the two refusals are proved apart, and the short
/// harnesses prove them composed.
fn long_claim<const C: usize>() -> Claim<Run> {
	any_claim((0..C as u64).map(|at| Id::new(10 + at).unwrap()).collect())
}

/// `adopted` by relay 3, which the chain does not name, refuses where the algebra does: a
/// chain of `C` relays as told it is a path of `C + 1` links at its giver, the giver last
/// on it or the exporter stamping it, and the algebra refuses one of `max-chain` or more.
fn adoptions_at_the_chain_limit<const C: usize>() {
	let (claim, port) = (long_claim::<C>(), any_port());
	let me = Id::new(3).unwrap();
	let adopted = claim.adopted(me, true, &port);
	let physical = port.cost == 0 || claim.hops.is_none_or(|n| n < 32);
	assert!(adopted.is_some() == (C + 1 < CLAIM_CHAIN && physical));
	if let Some(out) = adopted {
		assert!(out.chain.len() == C + 1 && out.chain[C] == me && out.chain[C - 1] == claim.chain[C - 1]);
		assert_claim_adopted(&out, &claim, port.cost);
	}
}

#[kani::proof]
#[kani::unwind(34)]
fn claims_below_the_chain_limit_are_adopted() {
	adoptions_at_the_chain_limit::<{ MAX_HOPS - 2 }>();
}

#[kani::proof]
#[kani::unwind(34)]
fn claims_at_the_chain_limit_are_refused() {
	adoptions_at_the_chain_limit::<{ MAX_HOPS - 1 }>();
}

/// `exported` by the last relay on a chain of `C`, or by relay 3, which it does not name,
/// refuses no claim the adopter would take: only one whose chain, stamped, reaches the
/// longest path, or a marked one told over a marked link.
fn exports_at_the_chain_limit<const C: usize>() {
	let claim = long_claim::<C>();
	let (last, upstream) = (kani::any::<bool>(), kani::any::<bool>());
	let me = if last { claim.chain[C - 1] } else { Id::new(3).unwrap() };
	let told = usize::from(!last) + C;
	let exported = claim.exported(me, true, upstream);
	assert!(exported.is_some() == (told < MAX_HOPS && !(upstream && claim.marked)));
	if let Some(out) = exported {
		assert!(out.chain.len() == told && out.chain[told - 1] == me);
		assert_claim_exported(&out, &claim);
	}
}

#[kani::proof]
#[kani::unwind(34)]
fn claims_below_the_chain_limit_are_exported() {
	exports_at_the_chain_limit::<{ MAX_HOPS - 2 }>();
}

#[kani::proof]
#[kani::unwind(34)]
fn claims_at_the_chain_limit_are_exported_by_their_last_relay() {
	exports_at_the_chain_limit::<{ MAX_HOPS - 1 }>();
}

/// A candidate at `to`, its own claim adopted from a giver or one of its domain over its
/// route there, its chain `B` relays and then the claimant's: how the router keys it, as
/// `restate` and then `closest` do, and the algebra's claim. `C` is `B + 1`, and `N` and
/// `N1` the nodes its chain names as its own claim and over a route.
fn candidate_of<const B: usize, const C: usize, const N: usize, const N1: usize>(
	to: NodeName,
	own_claim: bool,
) -> ((Precedence, ClaimOrder, u64), Held) {
	if own_claim {
		let held = own(to, any_before::<B>(6));
		let (owner, giver) = held.extra();
		let key = (
			precedence(&held.claim.item),
			claim_order(&held.claim, None, owner),
			giver,
		);
		return (key, held.weight::<C, N>());
	}
	let from = own(any_other(to), any_before::<B>(6));
	let route = route_to(to, &from);
	let (origin, _) = from.extra();
	let key = (
		precedence(&from.claim.item),
		claim_order(&from.claim, Some(&route), origin),
		0,
	);
	let held = Holding {
		holder: to,
		claim: from.claim.over(&route),
		kind: Kind::Over { origin },
	};
	(key, held.weight::<C, N1>())
}

/// A candidate as [`candidate_of`] builds it, its chain naming one to three relays.
fn candidate(to: NodeName, own_claim: bool) -> ((Precedence, ClaimOrder, u64), Held) {
	match kani::any::<u8>() {
		0 => candidate_of::<0, 1, 3, 4>(to, own_claim),
		1 => candidate_of::<1, 2, 4, 5>(to, own_claim),
		_ => candidate_of::<2, 3, 5, 6>(to, own_claim),
	}
}

/// `claim_order`, led by `precedence`, is the algebra's order between two candidates at
/// one node that differ in claimant or giver, as one claimant has one claim of a
/// broadcast and one holder takes it from a giver once, their chains of any length up to
/// three relays each.
fn claims_order_as_the_algebra(own_a: bool, own_b: bool) {
	let to = NodeName::new(any_relay(3, 6));
	let ((key_a, held_a), (key_b, held_b)) = (candidate(to, own_a), candidate(to, own_b));
	kani::assume(held_a.extra != held_b.extra);
	kani::cover!(held_a.path.len() != held_b.path.len());
	assert!(key_a.cmp(&key_b) == claim_key(&held_a).cmp(&claim_key(&held_b)));
}

#[kani::proof]
#[kani::unwind(7)]
fn own_claims_order_as_the_algebra() {
	claims_order_as_the_algebra(true, true);
}

#[kani::proof]
#[kani::unwind(7)]
fn own_and_domain_claims_order_as_the_algebra() {
	claims_order_as_the_algebra(true, false);
}

#[kani::proof]
#[kani::unwind(7)]
fn domain_claims_order_as_the_algebra() {
	claims_order_as_the_algebra(false, false);
}

/// No claim step panics or improves a claim: `over`, `exported`, `adopted`, and
/// `lowered` keep its rank, mark, and precedence or worsen them, over every cost up to
/// `MAX_COST` and every port down to a free local one, and keep its cost within it.
#[kani::proof]
#[kani::unwind(5)]
fn a_claim_step_never_improves_a_claim() {
	let claim = any_claim(any_chain::<2>(6));
	let (me, forwards, upstream): (Id, bool, bool) = (any_relay(3, 6), kani::any(), kani::any());
	// The chain gains at most `me`, at its end.
	let grows = |out: &Claim<Run>| {
		let len = out.chain.len();
		(len == 2 || (len == 3 && out.chain[2] == me)) && out.chain[..2] == claim.chain[..2]
	};

	let route = any_offer(any_path::<1>(6));
	let joined = claim.over(&route);
	assert_claim_kept_or_worse(&joined, &claim);
	assert!(joined.chain == claim.chain);

	let by: u64 = kani::any();
	kani::assume(by <= 4);
	assert_claim_kept_or_worse(&claim.lowered(by), &claim);

	if let Some(out) = claim.exported(me, forwards, upstream) {
		assert_claim_exported(&out, &claim);
		assert!(grows(&out));
	}
	let port = any_port();
	let adopted = claim.adopted(me, forwards, &port);
	let fits = port.cost == 0 || claim.hops.is_none_or(|n| n < 32);
	assert_eq!(adopted.is_some(), takes(&claim.chain, me, forwards) && fits);
	kani::cover!(claim.hops == Some(32) && port.cost > 0 && takes(&claim.chain, me, forwards));
	kani::cover!(claim.hops == Some(31) && port.cost > 0 && adopted.is_some());
	if let Some(out) = &adopted {
		assert_eq!(out.hops, claim.hops.map(|n| n + u8::from(port.cost != 0)));
		let expected = match (claim.min_rtt, port.min_rtt) {
			(rtt, _) if port.cost == 0 => rtt,
			(Some(a), Some(b)) => Some((u128::from(a) + u128::from(b)).min(u128::from(MAX_COST)) as u64),
			_ => None,
		};
		assert_eq!(out.min_rtt, expected);
		assert_eq!(
			out.rank(),
			Claim {
				hops: None,
				min_rtt: None,
				..out.clone()
			}
			.rank()
		);
	}
	kani::cover!(
		adopted
			.as_ref()
			.is_some_and(|out| out.cost == MAX_COST && claim.cost < MAX_COST)
	);
	if let Some(out) = adopted {
		assert_claim_adopted(&out, &claim, port.cost);
		assert!(grows(&out));
	}
}
