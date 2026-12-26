//! Which claims an end closes, by the session that filed each.
//!
//! [`search`] takes every order in which the sessions of a [`Cast`] start, end, and lose
//! claims, turn draining, and close and reopen, against the rule read off a flat list of
//! claims.

use klaw::{Disabled, Explore, Machine};
use std::cell::Cell;

use super::*;

/// The one publisher's Identity, whose claim of [`ROOM`] every session here carries.
const IDENTITY: u64 = 7;
/// The publisher's own node, first in the chain a client sends.
const PUBLISHER: u64 = 9;
const ROOM: &str = "room";
/// A path beneath, where the claim of [`ROOM`] is presented or filed again.
const SEAT: &str = "room/seat";

thread_local! {
	static HELD_WITNESS: Cell<bool> = const { Cell::new(false) };
}

type R = Router<usize, u64, Run>;

fn at(path: &str) -> Broadcast<u64> {
	(p(path), IDENTITY)
}

/// The claim of [`ROOM`], as it stands at `path`, with `chain`.
fn copy(path: &str, chain: &[u64]) -> Change<Run> {
	let above = p(path).parts().count() as u64 - 1;
	let Change::Live(claim) = chained(chain.to_vec()) else {
		unreachable!("a live claim");
	};
	Change::Live(Claim {
		item: Run { epoch: 0, above },
		..claim
	})
}

/// The origin's own port, by which it files what a client of an older version gives it.
const ORIGIN: usize = 12;

/// Open a client's session, or [`ORIGIN`]: it entered here and exchanges no routes.
fn open_client(router: &mut R, peer: usize) {
	let role = match peer {
		ORIGIN => Role::Endpoint,
		_ => Role::Scoped(vec![p(ROOT)]),
	};
	let port = Port {
		local: true,
		..port(role)
	};
	router.connect(peer, port).unwrap();
	router.recv(peer, Msg::Edited).unwrap();
}

/// Open a session to forwarding node `peer`, which offers a route to itself.
fn open_mesh(router: &mut R, peer: usize) {
	open(router, peer, Role::Routing(node(peer as u64)));
	router.recv(peer, route(peer as u64, peer as u64, 1)).unwrap();
}

fn give(router: &mut R, peer: usize, path: &str, change: Change<Run>) {
	let changes = vec![(at(path), change)];
	router.recv(peer, Msg::Announce { changes }).unwrap();
}

/// Tell `change` to the claims of forwarding node `peer`, at its next revision.
fn tell(router: &mut R, peer: usize, path: &str, change: Change<Run>) {
	let origin = node(peer as u64);
	let floor = router.known.get(&origin).map_or(0, |known| known.floor) + 1;
	let changes = vec![(at(path), change)];
	router.recv(peer, Msg::Claims { origin, changes, floor }).unwrap();
}

fn available(router: &R, path: &str) -> bool {
	(router.shown().get(&(IDENTITY, p(path)))).is_some_and(|shown| shown.available)
}

/// The chain of this node's own claim at `path`.
fn own_chain(router: &R, path: &str) -> Option<Vec<u64>> {
	let (_, own) = router.own();
	own.get(&at(path))
		.map(|claim| claim.chain.iter().map(|id| id.get()).collect())
}

/// The sessions of one search.
#[derive(Clone, Copy, Debug)]
struct Cast {
	/// Each names [`PUBLISHER`] in its chain, whose claim this node then announces.
	clients: &'static [usize],
	/// The clients that may turn draining, as one another replaces does.
	drains: &'static [usize],
	/// Forwarding nodes, each claiming what a grant brought it.
	mesh: &'static [usize],
	/// Relays across a grant, which give this node their copy.
	grants: &'static [usize],
	/// Who announced the claim the mesh and the grants carry: this node (1) for its own
	/// client, one of the mesh for its own, or a relay past every grant.
	announcer: u64,
}

impl Cast {
	/// The chain of what `who` gives this node.
	fn chain(&self, who: usize) -> Vec<u64> {
		let who = who as u64;
		match self.clients.contains(&(who as usize)) {
			true => vec![PUBLISHER],
			false if who == self.announcer => vec![who, PUBLISHER],
			false if self.announcer == PUBLISHER => vec![PUBLISHER, who],
			// Out of the announcer's domain by relay 8.
			false => vec![self.announcer, PUBLISHER, 8, who],
		}
	}
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
enum Step {
	Start(usize, &'static str),
	End(usize, &'static str),
	Lose(usize, &'static str),
	GoAway(usize),
	/// The session closes, and its peer dials again.
	Reopen(usize),
}

/// The real router, and the claims standing as a flat list.
#[derive(Clone)]
struct World {
	cast: Cast,
	router: R,
	/// Every claim held, by session, and whether an end holds it back.
	claims: BTreeMap<(usize, &'static str), bool>,
	draining: BTreeSet<usize>,
}

impl World {
	fn new(cast: Cast) -> Self {
		let mut router = R::new(node(1), debounce(HOP));
		cast.clients.iter().for_each(|&peer| open_client(&mut router, peer));
		cast.mesh.iter().for_each(|&peer| open_mesh(&mut router, peer));
		let role = Role::Scoped(vec![p(ROOT)]);
		(cast.grants.iter()).for_each(|&peer| open(&mut router, peer, role.clone()));
		router.drain();
		Self {
			cast,
			router,
			claims: BTreeMap::new(),
			draining: BTreeSet::new(),
		}
	}

	/// What decides the router's future here. Its clock never moves, a claim's value follows
	/// from its session and path, and revisions do not matter.
	fn key(&self) -> impl Eq + std::hash::Hash + '_ {
		let router = &self.router;
		(
			(&self.claims, &self.draining),
			(&router.withdrawn, &router.copies, &router.sources, &router.ended),
			(router.shown(), router.gone.keys().collect::<Vec<_>>()),
		)
	}

	fn client_at(&self, path: &'static str) -> bool {
		(self.cast.clients.iter()).any(|&peer| self.claims.contains_key(&(peer, path)))
	}

	/// Whether this node's own claim at `path` is the one a grant gave: it stands, and every
	/// client that gives one is draining, which ranks last.
	fn granted(&self, path: &'static str) -> bool {
		(self.cast.grants.iter()).any(|&peer| self.claims.get(&(peer, path)) == Some(&false))
			&& (self.cast.clients.iter())
				.all(|peer| self.draining.contains(peer) || !self.claims.contains_key(&(*peer, path)))
	}

	fn change(&mut self, who: usize, path: &'static str, change: Change<Run>) {
		match self.cast.mesh.contains(&who) {
			true => tell(&mut self.router, who, path, change),
			false => give(&mut self.router, who, path, change),
		}
	}

	/// `announcer`'s claim ended at `path`, by a forwarding node or, with none, by this one:
	/// every copy of it there and beneath is held back, but what the announcer itself holds,
	/// and but where whoever ended it still files the claim beneath.
	fn close(&mut self, by: Option<usize>, path: &'static str, announcer: u64) {
		let filed = path == ROOM
			&& match by {
				Some(who) => self.claims.get(&(who, SEAT)) == Some(&false),
				None if announcer == 1 => self.client_at(SEAT),
				None => self.granted(SEAT),
			};
		let cast = self.cast;
		for (&(who, at), held) in &mut self.claims {
			let beneath = at == path || (path == ROOM && !filed);
			let copy = !cast.clients.contains(&who) && cast.announcer == announcer && who as u64 != announcer;
			*held |= beneath && copy;
		}
	}

	fn apply(&mut self, step: Step) {
		match step {
			Step::Start(who, path) => {
				self.change(who, path, copy(path, &self.cast.chain(who)));
				self.claims.insert((who, path), false);
			}
			Step::End(who, path) => {
				self.change(who, path, Change::Ended);
				let held = self.claims.remove(&(who, path)).expect("held");
				let last = !self.client_at(path)
					&& !(self.cast.grants.iter()).any(|&peer| self.claims.get(&(peer, path)) == Some(&false));
				match held {
					// The late end of a copy held back says nothing new.
					true => {}
					false if self.cast.mesh.contains(&who) => self.close(Some(who), path, self.cast.announcer),
					false if !last => {}
					false if self.cast.clients.contains(&who) => self.close(None, path, 1),
					false => self.close(None, path, self.cast.announcer),
				}
			}
			Step::Lose(who, path) => {
				self.change(who, path, Change::Lost);
				self.claims.remove(&(who, path));
			}
			Step::GoAway(who) => {
				self.router.goaway(who);
				self.draining.insert(who);
			}
			Step::Reopen(who) => {
				// Finishing what it says takes the same with it as closing.
				let mut finished = self.router.clone();
				finished.retract(who);
				self.router.disconnect(who);
				let left = |router: &Router<usize, u64, Run>| {
					(
						(router.withdrawn.clone(), router.copies.clone(), router.sources.clone()),
						(router.shown().clone(), router.gone.clone(), router.own()),
					)
				};
				assert_eq!(left(&finished), left(&self.router));
				self.claims.retain(|(at, _), _| *at != who);
				self.draining.remove(&who);
				match self.cast.clients.contains(&who) {
					true => open_client(&mut self.router, who),
					false => open(&mut self.router, who, Role::Scoped(vec![p(ROOT)])),
				}
			}
		}
		self.router.drain();
		// Nothing here asks what this node announced before.
		self.router.history.values_mut().for_each(Vec::clear);
	}
}

impl PartialEq for World {
	fn eq(&self, other: &Self) -> bool {
		self.key() == other.key()
	}
}

impl Eq for World {}

impl std::hash::Hash for World {
	fn hash<H: std::hash::Hasher>(&self, state: &mut H) {
		self.key().hash(state);
	}
}

impl fmt::Debug for World {
	fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
		write!(f, "{:?}, draining {:?}", self.claims, self.draining)
	}
}

impl Machine for World {
	type Event = Step;
	type Output = ();

	fn step(&mut self, step: Step, _: &mut Vec<()>) -> Result<(), Disabled> {
		self.apply(step);
		Ok(())
	}

	fn invariant(&self) -> Result<(), &'static str> {
		let held = |held| self.claims.iter().any(|(&(_, at), &is)| at == SEAT && is == held);
		if held(true) && held(false) {
			HELD_WITNESS.with(|witness| witness.set(true));
		}
		for path in [ROOM, SEAT] {
			let mut stands = false;
			for (&(who, at), &held) in &self.claims {
				if at != path {
					continue;
				}
				stands |= !held;
				let served = (self.router.ways(&super::copies::at(path)).iter())
					.any(|way| matches!(way.next, Next::Local(peer) | Next::Via(peer) if peer == who));
				if self.cast.clients.contains(&who) && !served {
					return Err("a client's claim goes unserved before it ended it");
				}
				if held && served {
					return Err("a copy of an ended claim is served");
				}
			}
			if available(&self.router, path) != stands {
				return Err(match stands {
					true => "a claim that stands is hidden",
					false => "a claim with nothing standing is shown",
				});
			}
		}
		for path in [ROOM, SEAT] {
			let own = own_chain(&self.router, path);
			if self.client_at(path) && !self.granted(path) && own != Some(vec![1, PUBLISHER]) {
				return Err("this node does not announce its client's claim");
			}
		}
		Ok(())
	}
}

impl Explore for World {
	fn events(&self, out: &mut Vec<Step>) {
		let Cast {
			clients,
			drains,
			mesh,
			grants,
			announcer: _,
		} = self.cast;
		for &who in clients.iter().chain(mesh).chain(grants) {
			for path in [ROOM, SEAT] {
				match self.claims.contains_key(&(who, path)) {
					true => out.extend([Step::End(who, path), Step::Lose(who, path)]),
					false => out.push(Step::Start(who, path)),
				}
			}
			if !mesh.contains(&who) {
				out.push(Step::Reopen(who));
			}
			if drains.contains(&who) && !self.draining.contains(&who) {
				out.push(Step::GoAway(who));
			}
		}
	}

	fn quiet(&self) -> Result<(), &'static str> {
		Ok(())
	}
}

/// Search every state `cast` can reach.
fn search(cast: Cast) {
	let init = World::new(cast);
	// A copy is held back beside whatever still stands, so the rules are not vacuous.
	HELD_WITNESS.with(|witness| witness.set(false));
	let report = klaw::checker(init).check().unwrap();
	assert!(HELD_WITNESS.with(Cell::get), "{cast:?}");
	eprintln!("{cast:?}: {report:?}");
}

/// A client's claim stands, served, until its own session lets it go, whatever its chain
/// names and whatever else ends, and so while one session takes over from another.
#[test]
#[cfg_attr(miri, ignore = "searches thousands of states")]
fn every_order_of_a_replacement_keeps_what_each_session_filed() {
	search(Cast {
		clients: &[10, 11],
		drains: &[10],
		mesh: &[2],
		grants: &[20],
		announcer: PUBLISHER,
	});
}

/// The copies the mesh and its grants bring leave together, beside a client's claim that
/// stands.
#[test]
#[cfg_attr(miri, ignore = "searches thousands of states")]
fn every_order_of_ends_holds_back_only_their_copies() {
	search(Cast {
		clients: &[10],
		drains: &[],
		mesh: &[2, 4],
		grants: &[20],
		announcer: PUBLISHER,
	});
}

/// Copies of a client's claim that left by one grant and came back by another end with it,
/// and never end it.
#[test]
#[cfg_attr(miri, ignore = "searches thousands of states")]
fn every_order_of_a_claim_that_came_back_keeps_the_clients() {
	search(Cast {
		clients: &[10, ORIGIN],
		drains: &[10],
		mesh: &[2, 4],
		grants: &[],
		announcer: 1,
	});
}

/// So too for another relay's client: what that relay holds stands until it ends it.
#[test]
#[cfg_attr(miri, ignore = "searches thousands of states")]
fn every_order_of_copies_keeps_what_their_announcer_holds() {
	search(Cast {
		clients: &[],
		drains: &[],
		mesh: &[2, 4],
		grants: &[20, 21],
		announcer: 2,
	});
}

/// The relay that takes a client's claim names itself first, ahead of a chain that refuses
/// loops as any does, and names itself no second time as it tells the claim on.
#[test]
fn a_relay_announces_what_its_clients_give_it() {
	let mut router = R::new(node(1), debounce(HOP));
	open_client(&mut router, 10);
	open(&mut router, 20, Role::Scoped(vec![p(ROOT)]));
	let ask = Edit {
		remove: Vec::new(),
		add: vec![p(ROOT)],
	};
	router.recv(20, Msg::Ask(ask)).unwrap();
	open_mesh(&mut router, 2);
	router.follow();
	let told = |router: &mut R| {
		let told = router.shown_to(20, &p(ROOM), &IDENTITY)?;
		Some(told.claim().chain.iter().map(|id| id.get()).collect::<Vec<_>>())
	};

	give(&mut router, 10, ROOM, copy(ROOM, &[PUBLISHER, 8]));
	assert_eq!(own_chain(&router, ROOM), Some(vec![1, PUBLISHER, 8]));
	assert_eq!(told(&mut router), Some(vec![1, PUBLISHER, 8]));

	assert_eq!(router.changes().looped, 0);
	give(&mut router, 10, ROOM, copy(ROOM, &[PUBLISHER, 1]));
	assert_eq!((own_chain(&router, ROOM), router.changes().looped), (None, 1), "looped");
	let longest: Vec<u64> = (100..).take(MAX_HOPS - 2).collect();
	give(&mut router, 10, ROOM, copy(ROOM, &longest));
	assert_eq!(own_chain(&router, ROOM).unwrap().len(), MAX_HOPS - 1);
	assert!(told(&mut router).is_some(), "told on at that length");
	let longer: Vec<u64> = (100..).take(MAX_HOPS - 1).collect();
	give(&mut router, 10, ROOM, copy(ROOM, &longer));
	assert_eq!(
		(own_chain(&router, ROOM), router.changes().looped),
		(None, 1),
		"too long"
	);

	// One that came back is told as the loop it is.
	tell(&mut router, 2, ROOM, copy(ROOM, &[1, PUBLISHER, 8, 2]));
	let told = told(&mut router).unwrap();
	assert_eq!(told, [1, PUBLISHER, 8, 2, 1]);
}

/// A node that forwards nothing reads from relays, which name each claim's announcer.
#[test]
fn an_endpoint_keeps_the_announcer_its_relays_name() {
	let mut router = R::new(node(1), debounce(HOP));
	router.endpoint();
	for relay in [10, 11] {
		open_client(&mut router, relay);
		give(&mut router, relay, ROOM, copy(ROOM, &[PUBLISHER, relay as u64]));
	}
	assert_eq!(own_chain(&router, ROOM).unwrap()[0], PUBLISHER);
}

/// What one input cost `router`.
fn cost(router: &mut R, input: impl FnOnce(&mut R)) -> usize {
	let work = router.work_done();
	input(router);
	router.drain();
	router.work_done() - work
}

/// A client files one claim at many paths beneath the one it ends, each its own. Neither its
/// relay nor another looks at them.
#[test]
fn an_end_costs_nothing_for_the_clients_other_filings() {
	type Give = fn(&mut R, usize, &str, Change<Run>);
	let ways: [(usize, Give, &[u64]); 2] = [(10, give, &[PUBLISHER]), (2, tell, &[2, PUBLISHER])];
	for (peer, give, chain) in ways {
		let costs = [1, 16, 256].map(|filings| {
			let mut router = R::new(node(1), debounce(HOP));
			open_client(&mut router, 10);
			open_mesh(&mut router, 2);
			give(&mut router, peer, ROOM, copy(ROOM, chain));
			for index in 0..filings {
				let path = format!("{ROOM}/{index}");
				give(&mut router, peer, &path, copy(&path, chain));
			}
			router.drain();
			let cost = cost(&mut router, |router| give(router, peer, ROOM, Change::Ended));
			assert_eq!(router.shown().len(), filings, "each filing stands");
			cost
		});
		assert!(costs.iter().all(|cost| *cost == costs[0]), "{peer}: {costs:?}");
	}
}

/// An end costs the copies it holds back, and once held they cost a later one nothing.
#[test]
fn an_end_costs_the_copies_it_closes_once() {
	let costs = [16, 32, 64].map(|copies| {
		let mut router = R::new(node(1), debounce(HOP));
		open_mesh(&mut router, 2);
		open_mesh(&mut router, 4);
		for index in 0..copies {
			let path = format!("{ROOM}/{index}");
			tell(&mut router, 4, &path, copy(&path, &[PUBLISHER, 4]));
		}
		router.drain();
		[0, 1].map(|_| {
			tell(&mut router, 2, ROOM, copy(ROOM, &[PUBLISHER, 2]));
			let cost = cost(&mut router, |router| tell(router, 2, ROOM, Change::Ended));
			assert!(router.shown().is_empty(), "every copy is held back");
			cost
		})
	});
	for pair in costs.windows(2) {
		assert!(pair[1][0] <= 5 * pair[0][0] / 2, "faster than linear: {costs:?}");
		assert_eq!(pair[0][1], pair[1][1], "held copies cost nothing: {costs:?}");
	}
}

/// An end that spares deeper filings of the same claim, by whoever ended it, costs no more
/// than those filings.
#[test]
fn an_end_costs_the_filings_of_its_claim_it_spares() {
	let costs = [16, 32, 64].map(|filings| {
		let mut router = R::new(node(1), debounce(HOP));
		open_mesh(&mut router, 2);
		let chain = [PUBLISHER, 8, 2];
		tell(&mut router, 2, ROOM, copy(ROOM, &chain));
		for index in 0..filings {
			let path = format!("{ROOM}/{index}");
			tell(&mut router, 2, &path, copy(&path, &chain));
		}
		router.drain();
		let cost = cost(&mut router, |router| tell(router, 2, ROOM, Change::Ended));
		assert_eq!(router.shown().len(), filings, "each filing stands");
		cost
	});
	assert!(
		costs.windows(2).all(|pair| pair[1] <= 5 * pair[0] / 2),
		"faster than linear: {costs:?}"
	);
}

/// A claim whose chain comes to name the node that holds it leaves the live copies, which
/// the router checks against a rebuild after each input.
#[test]
fn a_claim_that_comes_to_name_its_announcer_is_no_copy() {
	let mut router = R::new(node(1), debounce(HOP));
	open_mesh(&mut router, 2);
	tell(&mut router, 2, SEAT, copy(SEAT, &[]));
	assert!(!router.copies.0.is_empty());
	tell(&mut router, 2, SEAT, copy(SEAT, &[2, PUBLISHER]));
	assert!(router.copies.0.is_empty());
}
