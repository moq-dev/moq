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

/// The first segment of the path stacked claims share.
const SHARED: &str = "claims";

/// The region [`ClaimBench::interests`] lie in.
const WANTED: &str = "w";

/// How the bench's claims are laid out.
#[derive(Clone, Copy, Debug)]
pub enum ClaimShape {
	/// Every claim at one path, each a fresh identity: the claims stack at one prefix.
	Shared,
	/// Each claim at a path of its own.
	Distinct,
	/// As [`Self::Shared`], read by a second cursor rooted at the path they stack at, as a
	/// lite-06 session's announce cursor is, which presents them all at its root.
	Rooted,
	/// As [`Self::Rooted`], with one more claim, never churned, at a prefix above that path:
	/// the rooted cursor ranks the stacked claims against it too.
	RootedCovered,
}

/// A relay session holding `claims` live claims from a peer that declared no Node ID, with
/// one announce cursor on the origin, as a relay always has, plus one rooted at the stacked path
/// for [`ClaimShape::Rooted`] and [`ClaimShape::RootedCovered`]. Each [`Self::churn`] ends the
/// oldest claim and starts a fresh one, so the live set keeps its size and a claim's cost
/// shows up as a slope over it.
pub struct ClaimBench {
	routed: Routed,
	subscriber: Subscriber,
	cursor: crate::origin::Routes,
	/// The cursor rooted at the stacked path, for [`ClaimShape::Rooted`] and
	/// [`ClaimShape::RootedCovered`].
	rooted: Option<crate::origin::Routes>,
	shape: ClaimShape,
	/// The bytes of each claim's path.
	bytes: usize,
	/// The live Announce IDs, oldest first.
	live: VecDeque<u64>,
	/// The Announce ID the next START takes.
	next: u64,
	/// The identity of the newest claim.
	last: Option<Identity>,
	_peer: crate::transport::memory::Session,
	_driver: crate::origin::Driver,
}

impl ClaimBench {
	/// One token moving a region both directions of a lite-07 session read.
	pub fn consumers(tokens: usize, root: bool) -> impl FnMut() {
		let mut tokens = crate::auth::TokenBench::new(tokens, "x", true);
		let mut answer = crate::lite::GrantBench::listen(tokens.link.clone());
		let mut bench = Self::new(0, ClaimShape::Shared, 16);
		let path = Path::new("x").unwrap();
		if !root {
			bench.routed.update([
				crate::discovery::Change::Close(Path::empty()),
				crate::discovery::Change::Open(path.clone(), bench.subscriber.origin.snapshot(path.clone())),
			]);
			bench.pump();
		}
		let mut refresh = move |tokens: &crate::auth::TokenBench, widened: bool| {
			let first = bench.routed.next_prefix;
			answer.refresh();
			bench.routed.poll_permit(&tokens.link, &kio::Waiter::noop()).unwrap();
			bench.pump();
			for prefix in first..bench.routed.next_prefix {
				bench.routed.receive(Wire::Synced { prefix }).unwrap();
			}
			bench.routed.release();
			assert_eq!(bench.routed.asking.contains(&path), widened);
		};
		refresh(&tokens, false);
		let mut widened = false;
		move || {
			tokens.regrant();
			widened = !widened;
			refresh(&tokens, widened);
		}
	}

	/// Resolve the stacked path as a front does on a wake.
	pub fn reader(&self) -> Identity {
		self.subscriber.origin.reader_identity(&Self::shared(self.bytes))
	}

	/// Whether the newest claim at the stacked path serves a path there that the origin may be
	/// asked for, as an answer judges each claim it tells a lite-07 peer.
	pub fn serves(&self) -> bool {
		let identity = self.last.as_ref().expect("a claim started");
		(self.subscriber.origin.consume()).serves(&Self::shared(self.bytes), identity, None) != Some(false)
	}

	/// Narrow then restore our limit without disturbing any stacked claim.
	pub fn limit(&mut self) {
		let limit = Permit::limited(crate::Prefix::try_from(SHARED).unwrap().into());
		self.routed.limit(&limit).unwrap();
		self.routed.limit(&Permit::default()).unwrap();
	}

	/// Hold `count` interests the peer's grant shows, each asked of it as a prefix of its own,
	/// while the peer changes the grant elsewhere.
	pub fn interests(count: usize) -> Self {
		let mut bench = Self::new(0, ClaimShape::Shared, 16);
		bench.routed.limit(&Self::wanted(false)).unwrap();
		bench.pump();
		let origin = &bench.subscriber.origin;
		bench.routed.update(
			std::iter::once(crate::discovery::Change::Close(Path::empty())).chain((0..count).map(|i| {
				// Short, so as many as fit one ANNOUNCE_REQUEST are each asked whole.
				let path = Path::new(&format!("{WANTED}/{i:x}")).unwrap();
				crate::discovery::Change::Open(path.clone(), origin.snapshot(path))
			})),
		);
		bench.pump();
		bench
	}

	/// Grant then revoke a region no reader wants, beside the one the interests lie in.
	pub fn grant(&mut self) {
		self.routed.limit(&Self::wanted(true)).unwrap();
		self.routed.limit(&Self::wanted(false)).unwrap();
	}

	/// A grant of the region the interests lie in, and with `elsewhere`, of the stacked path's.
	fn wanted(elsewhere: bool) -> Permit {
		let regions = [WANTED].into_iter().chain(elsewhere.then_some(SHARED));
		Permit::granting(regions.map(|region| crate::Prefix::try_from(region).unwrap()).collect())
	}

	/// Start `claims` claims laid out as `shape`, each at a path of about `bytes` bytes.
	pub fn new(claims: usize, shape: ClaimShape, bytes: usize) -> Self {
		Self::build(claims, shape, bytes, &[])
	}

	/// One claim at the stacked path, shown one segment beneath where it was made, on a session
	/// whose origin is limited to that path and `paths` exact paths beneath it, so the claim is
	/// filed at every one of them.
	pub fn nested(paths: usize) -> Self {
		let shared = Self::shared(16);
		let exact: Vec<Path> = std::iter::once(shared.clone())
			.chain((0..paths).map(|n| shared.join(&Path::new(&format!("{n:x}")).unwrap()).unwrap()))
			.collect();
		let mut bench = Self::build(0, ClaimShape::Shared, 16, &exact);
		bench.claim(shared, 1);
		bench.pump();
		bench
	}

	/// [`Self::new`], on an origin limited to the `exact` paths when there are any.
	fn build(claims: usize, shape: ClaimShape, bytes: usize, exact: &[Path]) -> Self {
		let (local, peer) = crate::transport::memory::pair(Default::default());
		// A relay's origin, which forwards.
		let config = crate::origin::Config {
			proxy: true,
			..Default::default()
		};
		// Never polled: the session's work on the table is synchronous.
		let (origin, driver) = crate::origin::Producer::new(config);
		let cursor = origin.consume().routes();
		let rooted = match shape {
			ClaimShape::Shared | ClaimShape::Distinct => None,
			ClaimShape::Rooted | ClaimShape::RootedCovered => {
				let root = Self::shared(bytes);
				Some(
					// Serving, as a lite-06 session's cursor is, so it sees the claims covering
					// its root too.
					(origin.consume().scope(&root, &crate::Prefixes::all()))
						.expect("the stacked path is in scope")
						.serving()
						.routes(),
				)
			}
		};
		let origin = match exact.is_empty() {
			true => origin,
			false => origin.scope_exact("", exact).expect("the exact paths are in scope"),
		};
		let subscriber = Subscriber::new(SubscriberConfig {
			link: None,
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
			tracks: Default::default(),
			viewers: Default::default(),
		});
		let mut routed = Routed::new(&subscriber, 1, &Permit::default(), None, None).expect("a session files");
		routed.update([crate::discovery::Change::Open(
			Path::empty(),
			subscriber.origin.snapshot(""),
		)]);
		let mut this = Self {
			routed,
			subscriber,
			cursor,
			rooted,
			shape,
			bytes,
			live: VecDeque::new(),
			next: 0,
			last: None,
			_peer: peer,
			_driver: driver,
		};
		this.pump();
		if let ClaimShape::RootedCovered = shape {
			// A claim at the stacked path's first segment, which covers it.
			let above = Path::new(SHARED).expect("a valid path");
			this.announce(above);
			this.live.pop_back();
		}
		for _ in 0..claims {
			this.start();
		}
		this.pump();
		this
	}

	/// Change the oldest claim's cost, which keeps it filed where it is, serving the change into
	/// the origin.
	pub fn reprice(&mut self) {
		let id = *self.live.front().expect("a live claim");
		let mut claim = self.routed.claims[&id].claim.clone();
		claim.cost ^= 1;
		self.routed
			.receive(Wire::Change { id, claim })
			.expect("a live claim changes");
		self.pump();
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
		self.announce(self.path(self.next));
	}

	/// Start a claim at `path` as the next Announce ID, live until churned.
	fn announce(&mut self, path: Path) {
		self.claim(path, 0);
	}

	/// [`Self::announce`], for a claim shown `above` segments beneath where it was made.
	fn claim(&mut self, path: Path, above: u64) {
		let identity = Identity::random();
		self.last = Some(identity.clone());
		let start = Wire::Start {
			suffix: PathRef::literal(path),
			identity,
			claim: Claim {
				min_rtt: None,
				hops: None,
				item: Attr::new(0).with_above(above),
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
		match self.shape {
			ClaimShape::Distinct => Self::padded(format!("claim{n}"), self.bytes),
			ClaimShape::Shared | ClaimShape::Rooted | ClaimShape::RootedCovered => Self::shared(self.bytes),
		}
	}

	/// The path stacked claims share.
	fn shared(bytes: usize) -> Path {
		Self::padded(SHARED.to_string(), bytes)
	}

	/// `head`, padded to about `bytes` bytes in segments of at most 160.
	fn padded(mut path: String, bytes: usize) -> Path {
		while path.len() + 1 < bytes {
			let room = (bytes - path.len() - 1).min(160);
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
			self.routed.output(output);
		}
		while self.cursor.try_next().is_some() {}
		if let Some(rooted) = &mut self.rooted {
			while rooted.try_next().is_some() {}
		}
	}
}
