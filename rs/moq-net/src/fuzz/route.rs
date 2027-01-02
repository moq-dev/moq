//! Route nodes, relays, followers, and askers for the mesh benches.

use super::*;

/// Take everything queued on `streams`, returning how many messages and serve changes
/// there were.
fn route_drain<'a>(streams: impl IntoIterator<Item = &'a crate::route::node::Stream>) -> usize {
	(streams.into_iter())
		.map(|stream| {
			std::iter::from_fn(|| stream.try_wire()).count() + std::iter::from_fn(|| stream.try_serve()).count()
		})
		.sum()
}

/// One origin's lite-07 route node answering announce streams, for the routes bench.
pub struct RouteNode {
	node: crate::route::Node,
	streams: Vec<crate::route::node::Stream>,
	identity: crate::Identity,
}

impl RouteNode {
	/// A node holding `claims` claims of its own under `live/`, answering one session
	/// per prefix in `streams`, each already sent its initial set.
	pub fn new(claims: usize, streams: &[&str]) -> Self {
		let node = crate::route::Node::new(route_id(1), true, route_clock());
		let identity = crate::Identity::random();
		for i in 0..claims {
			let path = Path::new(&format!("live/{i}")).unwrap();
			let live = crate::route::relay::Change::Live(route_claim(0, 0));
			node.own(Default::default(), (path, identity.clone()), live);
		}
		let streams = (streams.iter().enumerate())
			.map(|(i, prefix)| {
				let stream = node.connect(i as u64 + 1, route_leaf()).unwrap();
				stream.recv(route_ask(Path::new(prefix).unwrap())).unwrap();
				stream.flush();
				stream
			})
			.collect();
		let node = Self {
			node,
			streams,
			identity,
		};
		node.drain();
		node
	}

	/// Start or withdraw the node's own claim at `path`.
	pub fn own(&self, path: &str, start: bool) {
		let change = match start {
			true => crate::route::relay::Change::Live(route_claim(0, 0)),
			false => crate::route::relay::Change::Ended,
		};
		let broadcast = (Path::new(path).unwrap(), self.identity.clone());
		self.node.own(Default::default(), broadcast, change);
	}

	/// Take every output queued on the streams, returning how many there were.
	pub fn drain(&self) -> usize {
		route_drain(&self.streams)
	}
}

/// A relay's lite-07 route node hearing one origin's claims on the sessions to it, and
/// telling them to the sessions that ask, for the routes bench.
pub struct RouteRelay {
	// Dropped first: a stream disconnects from its node on drop.
	receive: Vec<crate::route::node::Stream>,
	answer: Vec<crate::route::node::Stream>,
	#[expect(dead_code, reason = "held so the streams keep a node to talk to")]
	node: crate::route::Node,
	identity: crate::Identity,
	claims: usize,
	/// The origin's revision as the first session last heard it.
	rev: u64,
	/// The one-claim changes the first session heard that the second has yet to: each
	/// revision and the claim it changed.
	behind: std::collections::VecDeque<(u64, usize)>,
}

impl RouteRelay {
	/// The origin's identity as the relay hears it.
	const ORIGIN: u64 = 1;

	/// A relay that already heard the origin's `claims` claims under `live/` on each of
	/// `streams` sessions, and told them to each of `answers` sessions.
	fn new(claims: usize, streams: usize, answers: usize) -> Self {
		let node = crate::route::Node::new(route_id(2), true, route_clock());
		let answer = (0..answers as u64)
			.map(|i| {
				let stream = node.connect(i + 1, route_leaf()).unwrap();
				stream.recv(route_ask(Path::empty())).unwrap();
				stream.flush();
				stream
			})
			.collect();
		let identity = crate::Identity::random();
		let rev = claims as u64;
		let origin = route_id(Self::ORIGIN);
		let receive = (0..streams as u64)
			.map(|i| {
				let port = route_port(crate::route::relay::Role::Routing(origin));
				let receive = node.connect(answers as u64 + i + 1, port).unwrap();
				// The peer answered what the node asks it for.
				receive.recv(crate::route::node::Msg::Edited).unwrap();
				let offer = crate::route::relay::Offer {
					min_rtt: None,
					path: [crate::route::relay::Hop {
						node: origin,
						session: 0,
					}]
					.into(),
					draining: false,
					priority: i8::MAX,
					cost: 0,
					marked: false,
				};
				let route = crate::route::node::Msg::Route {
					origin,
					offer: Some(offer),
				};
				receive.recv(route).unwrap();
				let changes = (0..claims).map(|i| (i, route_claim(0, 0))).collect();
				Self::hear(&receive, &identity, changes, rev);
				receive
			})
			.collect();
		let relay = Self {
			receive,
			answer,
			node,
			identity,
			claims,
			rev,
			behind: Default::default(),
		};
		relay.drain();
		relay
	}

	/// A relay hearing the origin's `claims` claims on one session.
	pub fn heard(claims: usize) -> Self {
		Self::new(claims, 1, 1)
	}

	/// A relay hearing the origin's `claims` claims on one session and answering
	/// `answers` sessions.
	pub fn held(claims: usize, answers: usize) -> Self {
		Self::new(claims, 1, answers)
	}

	/// A relay hearing the origin's `claims` claims on two sessions, the second `lag`
	/// one-claim changes behind the first.
	pub fn lagging(claims: usize, lag: usize) -> Self {
		let mut relay = Self::new(claims, 2, 1);
		for _ in 0..lag {
			relay.advance();
		}
		relay.drain();
		relay
	}

	/// `stream` hears the origin change the claims `changes` names, up to `rev`.
	fn hear(
		stream: &crate::route::node::Stream,
		identity: &crate::Identity,
		changes: Vec<(usize, crate::route::node::Claim)>,
		rev: u64,
	) {
		let changes = (changes.into_iter())
			.map(|(i, claim)| {
				let path = Path::new(&format!("live/{i}")).unwrap();
				((path, identity.clone()), crate::route::relay::Change::Live(claim))
			})
			.collect();
		let claims = crate::route::node::Msg::Claims {
			origin: route_id(Self::ORIGIN),
			changes,
			floor: rev,
		};
		stream.recv(claims).unwrap();
		stream.flush();
	}

	/// Hear the first `changes` claims change at once, returning how many outputs the
	/// relay queued: what it serves into its origin, and what it tells its sessions.
	pub fn change(&mut self, changes: usize) -> usize {
		self.rev += 1;
		let changes = (0..changes).map(|i| (i, route_claim(0, self.rev))).collect();
		Self::hear(&self.receive[0], &self.identity, changes, self.rev);
		self.drain()
	}

	/// The first claim restarts at another epoch, then back at the one every other
	/// claim shares, the relay confirming each, returning how many outputs it queued.
	pub fn restart(&mut self) -> usize {
		self.confirm(1) + self.confirm(0)
	}

	/// The first claim changes to `epoch`, and the relay confirms serving it.
	fn confirm(&mut self, epoch: u64) -> usize {
		self.rev += 1;
		Self::hear(
			&self.receive[0],
			&self.identity,
			vec![(0, route_claim(epoch, 0))],
			self.rev,
		);
		let serves: Vec<_> = std::iter::from_fn(|| self.receive[0].try_serve()).collect();
		for serve in &serves {
			if let crate::route::node::Output::Serve {
				origin, path, identity, ..
			} = serve
			{
				self.receive[0].serving(*origin, &(path.clone(), identity.clone()), true);
			}
		}
		serves.len() + self.drain()
	}

	/// The first session hears the origin's next revision, which changes one claim.
	fn advance(&mut self) {
		self.rev += 1;
		let i = self.rev as usize % self.claims;
		let changes = vec![(i, route_claim(0, self.rev))];
		Self::hear(&self.receive[0], &self.identity, changes, self.rev);
		self.behind.push_back((self.rev, i));
	}

	/// Each session hears its next one-claim change, the second still lagging, returning
	/// how many outputs the relay queued.
	pub fn step(&mut self) -> usize {
		self.advance();
		let (rev, i) = self.behind.pop_front().expect("the second session lags");
		Self::hear(&self.receive[1], &self.identity, vec![(i, route_claim(0, rev))], rev);
		self.drain()
	}

	fn drain(&self) -> usize {
		route_drain(self.receive.iter().chain(&self.answer))
	}
}

/// A lite-07 route node asking one peer for many prefixes, as a viewer session holding
/// many announce prefixes does, for the routes bench.
pub struct RouteFollower {
	#[expect(dead_code, reason = "held so the stream keeps a node to talk to")]
	node: crate::route::Node,
	stream: crate::route::node::Stream,
	identity: crate::Identity,
	prefixes: usize,
	claims: usize,
	/// The next prefix [`Self::refollow`] replaces.
	next: usize,
}

impl RouteFollower {
	/// A node asking for `prefixes` prefixes `live/{k}`, each holding `claims` claims.
	pub fn new(prefixes: usize, claims: usize) -> Self {
		let node = crate::route::Node::new(route_id(2), true, route_clock());
		let stream = node.connect(1, route_leaf()).unwrap();
		let follower = Self {
			node,
			stream,
			identity: crate::Identity::random(),
			prefixes,
			claims,
			next: 0,
		};
		for k in 0..prefixes {
			follower.follow(k);
		}
		follower.drain();
		follower
	}

	fn prefix(k: usize) -> Path {
		Path::new(&format!("live/{k}")).unwrap()
	}

	/// Ask for prefix `k`, which the peer answers with its initial set.
	fn follow(&self, k: usize) {
		let prefix = Self::prefix(k);
		let edit = crate::route::relay::Edit {
			remove: Vec::new(),
			add: vec![prefix.clone()],
		};
		self.stream.ask(edit).unwrap();
		self.stream.recv(crate::route::node::Msg::Edited).unwrap();
		let changes = (0..self.claims)
			.map(|j| {
				let path = Path::new(&format!("live/{k}/{j}")).unwrap();
				let live = crate::route::relay::Change::Live(route_claim(0, 0));
				((path, self.identity.clone()), live)
			})
			.collect();
		let announce = crate::route::node::Msg::Announce { changes };
		self.stream.recv(announce).unwrap();
		self.stream.recv(crate::route::node::Msg::Synced(prefix)).unwrap();
		self.stream.flush();
	}

	/// Stop asking for one prefix and ask for it again, returning how many outputs the
	/// node queued.
	pub fn refollow(&mut self) -> usize {
		let k = self.next % self.prefixes;
		self.next += 1;
		let edit = crate::route::relay::Edit {
			remove: vec![Self::prefix(k)],
			add: Vec::new(),
		};
		self.stream.ask(edit).unwrap();
		// Answered first, so the node lets go of the prefix before hearing it again.
		self.stream.recv(crate::route::node::Msg::Edited).unwrap();
		self.stream.flush();
		self.follow(k);
		self.drain()
	}

	/// Close the session.
	pub fn teardown(self) {
		drop(self.stream);
	}

	fn drain(&self) -> usize {
		route_drain([&self.stream])
	}
}

/// One origin's lite-07 route node answering a stream that asks for many prefixes beneath the
/// same claims, for the routes bench.
pub struct RouteAsker {
	// Dropped first: a stream disconnects from its node on drop.
	stream: crate::route::node::Stream,
	/// Another relay, which claims what the node's own first claim does, dearer.
	far: crate::route::node::Stream,
	node: crate::route::Node,
	identities: Vec<crate::Identity>,
	/// Bumped by each change, so none repeats the last.
	rev: u64,
}

impl RouteAsker {
	/// The far relay's identity, and the least it charges.
	const FAR: u64 = 9;
	const DEARER: u64 = 1 << 32;

	/// A node holding `claims` claims of its own at one path, each of its own identity, whose
	/// stream asks for nothing yet.
	pub fn new(claims: usize) -> Self {
		let node = crate::route::Node::new(route_id(1), true, route_clock());
		let identities: Vec<_> = (0..claims).map(|_| crate::Identity::random()).collect();
		let far = route_id(Self::FAR);
		let port = route_port(crate::route::relay::Role::Routing(far));
		let relay = node.connect(1, port).unwrap();
		relay.recv(crate::route::node::Msg::Edited).unwrap();
		let hop = crate::route::relay::Hop { node: far, session: 0 };
		let offer = crate::route::relay::Offer {
			min_rtt: None,
			path: [hop].into(),
			draining: false,
			priority: i8::MAX,
			cost: 0,
			marked: false,
		};
		let route = crate::route::node::Msg::Route {
			origin: far,
			offer: Some(offer),
		};
		relay.recv(route).unwrap();
		let stream = node.connect(2, route_leaf()).unwrap();
		let mut asker = Self {
			stream,
			far: relay,
			node,
			identities,
			rev: 0,
		};
		for claim in 0..claims {
			asker.own(claim);
		}
		asker.outbid();
		asker
	}

	fn above() -> Path {
		Path::new("room/live").unwrap()
	}

	/// The node's own claim `claim` changes.
	fn own(&mut self, claim: usize) {
		self.rev += 1;
		let live = crate::route::relay::Change::Live(route_claim(0, self.rev));
		let broadcast = (Self::above(), self.identities[claim].clone());
		self.node.own(Default::default(), broadcast, live);
	}

	/// The stream asks for `prefixes` prefixes beneath every claim and reads what answers it,
	/// returning how many messages did.
	pub fn ask(&mut self, prefixes: usize) -> usize {
		let add = (0..prefixes).map(|i| Path::new(&format!("room/live/{i}")).unwrap());
		let edit = crate::route::relay::Edit {
			remove: Vec::new(),
			add: add.collect(),
		};
		self.stream.recv(crate::route::node::Msg::Ask(edit)).unwrap();
		self.stream.flush();
		route_drain([&self.stream])
	}

	/// The node's first claim changes, returning how many messages tell the stream so.
	pub fn reclaim(&mut self) -> usize {
		self.own(0);
		route_drain([&self.far]);
		route_drain([&self.stream])
	}

	/// The far relay's claim of the first broadcast changes, returning how many messages tell the
	/// stream so.
	pub fn outbid(&mut self) -> usize {
		self.rev += 1;
		let live = crate::route::relay::Change::Live(route_claim(0, Self::DEARER + self.rev));
		let claims = crate::route::node::Msg::Claims {
			origin: route_id(Self::FAR),
			changes: vec![((Self::above(), self.identities[0].clone()), live)],
			floor: self.rev,
		};
		self.far.recv(claims).unwrap();
		self.far.flush();
		route_drain([&self.far]);
		route_drain([&self.stream])
	}

	/// Close the stream.
	pub fn leave(self) {
		drop(self.stream);
	}
}
