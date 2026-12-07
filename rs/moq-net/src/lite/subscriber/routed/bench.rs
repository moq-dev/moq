//! A lite-07 peer's claims arriving on a relay's session, for the `claims` bench.

use std::collections::VecDeque;

use crate::{
	Identity, Path,
	auth::Permit,
	lite::{AnnounceBroadcast as Wire, PathRef},
	route::{
		node::{Attr, Msg},
		relay::Claim,
	},
};

use super::{super::SubscriberConfig, Routed, Subscriber};

/// How the bench's claims are laid out.
#[derive(Clone, Copy, Debug)]
pub enum ClaimShape {
	/// Every claim at one path, each a fresh identity: the claims stack at one prefix.
	Shared,
	/// Each claim at a path of its own.
	Distinct,
}

/// A relay session holding `claims` live claims from a peer that declared no Node ID, with
/// one announce cursor on the origin, as a relay always has. Each [`Self::churn`] ends the
/// oldest claim and starts a fresh one, so the live set keeps its size and a claim's cost
/// shows up as a slope over it.
pub struct ClaimBench {
	routed: Routed,
	subscriber: Subscriber,
	cursor: crate::origin::Routes,
	shape: ClaimShape,
	/// The bytes of each claim's path.
	bytes: usize,
	/// The live Announce IDs, oldest first.
	live: VecDeque<u64>,
	/// The Announce ID the next START takes.
	next: u64,
	_peer: crate::transport::memory::Session,
	_driver: crate::origin::Driver,
}

impl ClaimBench {
	/// Start `claims` claims laid out as `shape`, each at a path of about `bytes` bytes.
	pub fn new(claims: usize, shape: ClaimShape, bytes: usize) -> Self {
		let (local, peer) = crate::transport::memory::pair(Default::default());
		// A relay's origin, which forwards.
		let config = crate::origin::Config {
			proxy: true,
			..Default::default()
		};
		// Never polled: the session's work on the table is synchronous.
		let (origin, driver) = crate::origin::Producer::new(config);
		let cursor = origin.consume().routes();
		let subscriber = Subscriber::new(SubscriberConfig {
			runtime: crate::clock::Deadlines::new(kio::clock::Instant::now()),
			session: crate::driver::Transport::new(local),
			origin,
			recv_bandwidth: None,
			version: crate::lite::Version::Lite07,
			peer_setup: crate::lite::PeerSetup::new(false, crate::transport::Address::Setup),
			cost: None,
			peer_node: crate::NodeId::new(0x7e57_9ee2).expect("non-zero"),
			going_away: Default::default(),
			auth: crate::auth::Link::new(false),
			announces: Default::default(),
			announce_bytes: Default::default(),
			viewers: Default::default(),
		});
		let mut routed = Routed::new(&subscriber, 1, &Permit::default(), None, None).expect("a session files");
		routed.want(Path::empty(), subscriber.origin.snapshot(""));
		let mut this = Self {
			routed,
			subscriber,
			cursor,
			shape,
			bytes,
			live: VecDeque::new(),
			next: 0,
			_peer: peer,
			_driver: driver,
		};
		this.pump();
		for _ in 0..claims {
			this.start();
		}
		this.pump();
		this
	}

	/// End the oldest claim and start a fresh one, serving both into the origin.
	pub fn churn(&mut self) {
		let id = self.live.pop_front().expect("a live claim");
		self.routed
			.receive(Wire::End { id, lost: false })
			.expect("a live claim ends");
		self.start();
		self.pump();
	}

	fn start(&mut self) {
		let path = self.path(self.next);
		let start = Wire::Start {
			suffix: PathRef::literal(path),
			identity: Identity::random(),
			claim: Claim {
				item: Attr { epoch: 0, above: 0 },
				cost: 0,
				priority: i8::MAX,
				draining: false,
				unavailable: false,
				chain: Vec::new(),
				marked: false,
			},
		};
		self.routed.receive(start).expect("the claim starts");
		self.live.push_back(self.next);
		self.next += 1;
		// Each claim is served as it arrives, as the session does between reads.
		self.pump();
	}

	/// The path of claim `n`: about `bytes` bytes, in segments of at most 160, so the longest
	/// path stays within the depth limit.
	fn path(&self, n: u64) -> Path {
		let head = match self.shape {
			ClaimShape::Shared => "claims".to_string(),
			ClaimShape::Distinct => format!("claim{n}"),
		};
		let mut path = head;
		while path.len() + 1 < self.bytes {
			let room = (self.bytes - path.len() - 1).min(160);
			path.push('/');
			path.extend(std::iter::repeat_n('x', room));
		}
		Path::new(&path).expect("a valid path")
	}

	/// Answer what the node asks of the peer at once, serve what it hands the session, and
	/// drain the cursor.
	fn pump(&mut self) {
		let stream = self.routed.stream();
		stream.flush();
		while let Some(msg) = stream.try_wire() {
			if let Msg::Ask(edit) = msg {
				self.routed.ask(edit);
				self.routed.receive(Wire::Ok).expect("the peer answers");
			}
		}
		stream.flush();
		while let Some(output) = stream.try_serve() {
			self.routed.output(&self.subscriber, output);
		}
		while self.cursor.try_next().is_some() {}
	}
}
