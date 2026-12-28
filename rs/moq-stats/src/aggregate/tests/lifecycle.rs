//! Simulated nodes join, leave, reconnect, restart and reset at random, and every merged view
//! must match a reference that only knows the counters each node reported.

use futures_util::FutureExt;

use super::*;

/// The counters a node reports, on every track it publishes.
#[derive(Clone, Copy, Debug, Default, PartialEq)]
struct Counts {
	bytes: u64,
	started: u64,
	ended: u64,
}

impl Counts {
	fn open(&self) -> u64 {
		self.started - self.ended
	}

	fn regressed(&self, prev: &Self) -> bool {
		self.bytes < prev.bytes || self.started < prev.started || self.ended < prev.ended
	}

	fn add(self, other: Self) -> Self {
		Self {
			bytes: self.bytes + other.bytes,
			started: self.started + other.started,
			ended: self.ended + other.ended,
		}
	}

	/// The same counters once nothing is open.
	fn closed(self) -> Self {
		Self {
			ended: self.started,
			..self
		}
	}

	fn traffic(&self) -> Traffic {
		let mut traffic = Traffic::default();
		traffic.bytes = self.bytes;
		traffic.announces_started = self.started;
		traffic.announces_ended = self.ended;
		traffic.broadcasts_started = self.started;
		traffic.broadcasts_ended = self.ended;
		traffic.subscriptions_started = self.started;
		traffic.subscriptions_ended = self.ended;
		traffic
	}

	fn presence(&self) -> Presence {
		let mut presence = Presence::default();
		presence.sent_bytes = self.bytes;
		presence.sessions_started = self.started;
		presence.sessions_ended = self.ended;
		presence.subscribers = Some(self.open());
		presence
	}
}

/// What one merged counter must read.
#[derive(Clone, Copy)]
enum Rule {
	/// A counter going down starts another segment, which adds to the ones before.
	Cumulative,
	/// A counter going down restarts it within one node: a path's entry ended.
	PerPath,
}

/// One node's part of a merged counter.
#[derive(Clone, Copy)]
struct Part {
	counts: Counts,
	/// The node's own counters when last read, to tell growth from a reset.
	seen: Counts,
	/// The node left since, so its open pairs read as closed.
	stale: bool,
}

/// The expected value of one merged counter over every node.
struct Expected {
	rule: Rule,
	/// Parts no node will continue.
	retired: Counts,
	parts: [Option<Part>; NODES],
}

impl Expected {
	fn new(rule: Rule) -> Self {
		Self {
			rule,
			retired: Counts::default(),
			parts: [None; NODES],
		}
	}

	fn read(&mut self, node: usize, now: Counts) {
		let part = match self.parts[node] {
			None => now,
			Some(part) if now.regressed(&part.seen) => match self.rule {
				Rule::Cumulative => part.counts.closed().add(now),
				Rule::PerPath => now,
			},
			Some(part) => {
				// Pairs closed by the departure and still open start again.
				let reopened = match part.stale {
					true => part.seen.started.saturating_sub(now.ended),
					false => 0,
				};
				let started = part.counts.started + (now.started - part.seen.started) + reopened;
				Counts {
					bytes: part.counts.bytes + (now.bytes - part.seen.bytes),
					started,
					ended: started - now.open(),
				}
			}
		};
		self.parts[node] = Some(Part {
			counts: part,
			seen: now,
			stale: false,
		});
	}

	fn leave(&mut self, node: usize) {
		if let Some(part) = &mut self.parts[node] {
			part.counts = part.counts.closed();
			part.stale = true;
		}
	}

	/// Whatever `node` reports next is counted from zero.
	fn forget(&mut self, node: usize) {
		if let Some(part) = self.parts[node].take() {
			self.retired = self.retired.add(part.counts.closed());
		}
	}

	fn total(&self) -> Counts {
		let parts = self.parts.iter().flatten().map(|part| part.counts);
		parts.fold(self.retired, Counts::add)
	}
}

const NODES: usize = 3;

type Writer<T> = (moq_json::snapshot::Producer<T>, track::Producer);

/// One node's published broadcast.
struct Published {
	route: origin::Route,
	totals: Writer<TotalsFrame>,
	bucket: Writer<BucketFrame>,
	presence: Writer<PresenceFrame>,
	prefix: Writer<PrefixFrame>,
	epoch: Epoch,
}

impl Published {
	fn new(origin: &origin::Producer, node: usize, identity: Identity, epoch: Epoch) -> Self {
		let options = origin::RouteOptions::default().with_identity(identity, 0);
		let route = origin.route(format!(".stats/node/{node}").as_str(), options).unwrap();
		fn writer<T: serde::Serialize>(route: &origin::Route, name: &str) -> Writer<T> {
			let track = route.broadcast().create_track(name, timed()).unwrap();
			let config = moq_json::snapshot::Config::default().with_deltas(false);
			(moq_json::snapshot::Producer::new(track.clone(), config), track)
		}
		let acme = Path::from_static("acme");
		Self {
			totals: writer(&route, TOTALS_TRACK),
			bucket: writer(&route, &crate::bucket_track(acme.clone(), &epoch)),
			presence: writer(&route, &presence_track(acme.clone())),
			prefix: writer(&route, &prefix_track(acme)),
			route,
			epoch,
		}
	}

	fn publish(&mut self, counts: Counts) {
		fn write<T: serde::Serialize>((writer, track): &mut Writer<T>, value: &T) {
			writer.update(value, next_stamp(track)).unwrap();
		}
		let totals = Totals {
			publisher: counts.traffic(),
			sessions: counts.presence(),
			..Default::default()
		};
		let usage = Usage {
			publisher: counts.traffic(),
			..Default::default()
		};

		let prefix = Prefix {
			publisher: counts.traffic(),
			own: usage.clone(),
			children: BTreeMap::from([("room".into(), usage.clone())]),
			..Default::default()
		};
		let bucket = Bucket {
			publisher: counts.traffic(),
			sessions: counts.presence(),
			paths: BTreeMap::from([("acme/room".into(), usage)]),
			labels: BTreeMap::from([("acme".into(), counts.presence())]),
			..Default::default()
		};

		write(&mut self.totals, &BTreeMap::from([(String::new(), totals)]));
		write(
			&mut self.presence,
			&BTreeMap::from([(String::new(), counts.presence())]),
		);
		write(&mut self.prefix, &BTreeMap::from([(String::new(), prefix)]));
		write(
			&mut self.bucket,
			&BucketFrame {
				epoch: self.epoch.clone(),
				tiers: BTreeMap::from([(String::new(), bucket)]),
			},
		);
	}
}

/// A merged view as a reader follows it, checking that no update takes a counter back.
struct View<S: Shape> {
	merged: Merged<S>,
	last: S::Merged,
}

impl<S: Shape> View<S> {
	fn new(merged: Merged<S>) -> Self {
		Self {
			merged,
			last: S::Merged::default(),
		}
	}

	/// Read every update there is, passing each with the one before to `check`.
	fn settle(&mut self, check: impl Fn(&S::Merged, &S::Merged)) {
		while let Some(frame) = kio::wait(|waiter| self.merged.poll_next(waiter)).now_or_never() {
			let frame = frame.unwrap().expect("the origin lives on");
			check(&self.last, &frame);
			self.last = frame;
		}
	}
}

/// A cumulative view never goes back, whichever node resets.
fn grew<V: Mergeable + std::fmt::Debug>(before: &BTreeMap<String, V>, after: &BTreeMap<String, V>) {
	for (key, before) in before {
		let after = after.get(key).expect("a cumulative key stays");
		assert!(!after.regressed(before), "{before:?} -> {after:?}");
	}
}

struct Sim {
	origin: origin::Producer,
	random: u64,
	identities: u64,
	nodes: [Node; NODES],
	views: Views,
	/// Totals, presence and prefix, and a bucket's totals, whose restarts its epoch shows.
	cumulative: Expected,
	bucket: Expected,
	path: Expected,
}

struct Views {
	totals: View<Keyed<Totals>>,
	presence: View<Keyed<Presence>>,
	prefix: View<Keyed<Prefix>>,
	bucket: View<Bucketed>,
}

impl Views {
	fn new(agg: &Consumer) -> Self {
		let acme = Path::from_static("acme");
		Self {
			totals: View::new(agg.totals().inner),
			presence: View::new(agg.presence(acme.clone()).inner),
			prefix: View::new(agg.prefix(acme.clone()).inner),
			bucket: View::new(agg.bucket(acme).inner),
		}
	}

	/// Let everything published arrive.
	async fn settle(&mut self) {
		for _ in 0..10 {
			tokio::task::yield_now().await;
			self.totals.settle(grew);
			self.presence.settle(grew);
			self.prefix.settle(grew);
			self.bucket.settle(|_, _| {});
		}
	}
}

#[derive(Default)]
struct Node {
	published: Option<Published>,
	/// Reached over a wire that names no identity, so each announcement mints one.
	minted: bool,
	counts: Counts,
	/// When it left, until it is announced again.
	left: Option<Instant>,
}

impl Sim {
	fn new(seed: u64) -> Self {
		let origin = produce_origin();
		let agg = Consumer::new(origin.consume(), Config::new().with_grace(GRACE)).unwrap();
		Self {
			random: seed.wrapping_mul(0x9e37_79b9_7f4a_7c15) | 1,
			identities: 0,
			nodes: std::array::from_fn(|node| Node {
				minted: node % 2 == 1,
				..Default::default()
			}),
			views: Views::new(&agg),
			cumulative: Expected::new(Rule::Cumulative),
			bucket: Expected::new(Rule::Cumulative),
			path: Expected::new(Rule::PerPath),
			origin,
		}
	}

	fn below(&mut self, limit: u64) -> u64 {
		self.random ^= self.random << 13;
		self.random ^= self.random >> 7;
		self.random ^= self.random << 17;
		(self.random >> 32) % limit
	}

	/// Tell every reference what happened.
	fn each(&mut self, tell: impl Fn(&mut Expected)) {
		tell(&mut self.cumulative);
		tell(&mut self.bucket);
		tell(&mut self.path);
	}

	/// Announce `node` anew: a process that just started, or the same one over a new session.
	fn announce(&mut self, node: usize, epoch: Option<Epoch>) {
		self.identities += 1;
		let restarted = epoch.is_none();
		let epoch = epoch.unwrap_or_else(|| format!("run-{}", self.identities).parse().unwrap());
		let identity = match self.nodes[node].minted {
			true => moq_net::fuzz::minted_identity(),
			false => format!("node-{}", self.identities).parse().unwrap(),
		};
		self.each(|expected| expected.leave(node));
		// A named identity is a node of its own, and a new epoch is a run of its own. A minted
		// one continues the path's node until its counters say otherwise.
		if !self.nodes[node].minted {
			self.each(|expected| expected.forget(node));
		} else if restarted {
			self.bucket.forget(node);
			self.path.forget(node);
			// The restart shows only in counters going down, which folds the earlier run.
			let counts = self.nodes[node].counts;
			let seen = self.cumulative.parts[node].map(|part| part.seen);
			if seen.is_some_and(|seen| counts.regressed(&seen)) {
				self.cumulative.forget(node);
			}
		}
		self.nodes[node].published = None;
		self.nodes[node].published = Some(Published::new(&self.origin, node, identity, epoch));
		self.publish(node);
	}

	fn publish(&mut self, node: usize) {
		let counts = self.nodes[node].counts;
		self.nodes[node].left = None;
		self.nodes[node].published.as_mut().unwrap().publish(counts);
		self.each(|expected| expected.read(node, counts));
	}

	/// Count more traffic, opening and closing pairs.
	fn grow(&mut self, node: usize) {
		let (bytes, opened) = (self.below(50), self.below(4));
		let ended = self.nodes[node].counts.open() + opened;
		let ended = self.below(ended + 1);
		let counts = &mut self.nodes[node].counts;
		*counts = counts.add(Counts {
			bytes,
			started: opened,
			ended,
		});
	}

	async fn step(&mut self) {
		let node = self.below(NODES as u64) as usize;
		let live = self.nodes[node].published.is_some() && self.nodes[node].left.is_none();
		match (self.below(8), live) {
			(0, true) => {
				self.nodes[node].published.as_ref().unwrap().route.withdraw();
				self.nodes[node].left = Some(kio::clock::now());
				self.each(|expected| expected.leave(node));
			}
			// The process restarts, whether or not its old route was withdrawn first.
			(1, _) => {
				self.nodes[node].counts = Counts::default();
				self.grow(node);
				self.announce(node, None);
			}
			// A minted node is reached anew, its counters intact.
			(2, _) if self.nodes[node].minted && self.nodes[node].published.is_some() => {
				let epoch = self.nodes[node].published.as_ref().unwrap().epoch.clone();
				self.grow(node);
				self.announce(node, Some(epoch));
			}
			// The same process counts from zero again, as a track held anew does.
			(3, true) => {
				self.nodes[node].counts = Counts::default();
				self.grow(node);
				self.publish(node);
			}
			(_, true) => {
				self.grow(node);
				self.publish(node);
			}
			// The same identity comes back, still serving what it last wrote.
			(_, false) if self.nodes[node].published.is_some() => {
				self.nodes[node].published.as_ref().unwrap().route.announce().unwrap();
				self.publish(node);
			}
			(_, false) => {
				self.grow(node);
				self.announce(node, None);
			}
		}
		self.settle().await;

		// Mostly well within the grace, sometimes past it. Nothing polls until the next step, so
		// a node's own return can be what finds its grace over.
		let secs = [1, 5, 20, 61][self.below(4) as usize];
		tokio::time::advance(Duration::from_secs(secs)).await;
		for node in 0..NODES {
			let left = self.nodes[node].left;
			if left.is_some_and(|left| kio::clock::now().saturating_duration_since(left) >= GRACE) {
				self.each(|expected| expected.forget(node));
			}
		}
	}

	/// Let everything published arrive, then compare every view with its reference.
	async fn settle(&mut self) {
		self.views.settle().await;

		let live: Vec<Counts> = self
			.nodes
			.iter()
			.filter(|node| node.published.is_some() && node.left.is_none())
			.map(|node| node.counts)
			.collect();
		let gauge = live.iter().copied().fold(Counts::default(), Counts::add);

		let want = self.cumulative.total();
		let totals = self.views.totals.last.get("").cloned().unwrap_or_default();
		assert_eq!(totals.publisher, want.traffic(), "totals");
		assert_eq!(totals.sessions, want.presence(), "sessions");
		let presence = self.views.presence.last.get("").copied().unwrap_or_default();
		assert_eq!(presence, want.presence(), "presence");
		let prefix = self.views.prefix.last.get("").cloned().unwrap_or_default();
		assert_eq!(prefix.publisher, want.traffic(), "prefix");
		assert_eq!(prefix.own.publisher, want.traffic(), "prefix's own broadcast");
		let children: Vec<_> = prefix.children.values().map(|usage| usage.publisher).collect();
		let live_children: Vec<_> = live.first().map(|_| gauge.traffic()).into_iter().collect();
		assert_eq!(children, live_children, "only live nodes' children");

		let bucket = self.views.bucket.last.get("").cloned().unwrap_or_default();
		assert_eq!(bucket.publisher, self.bucket.total().traffic(), "bucket totals");
		assert_eq!(bucket.sessions, self.bucket.total().presence(), "bucket sessions");
		let path = bucket.paths.get("acme/room").cloned().unwrap_or_default();
		assert_eq!(path.publisher, self.path.total().traffic(), "path");
		let label = bucket.labels.get("acme").copied().unwrap_or_default();
		assert_eq!(label, gauge.presence(), "a label counts live sessions");

		// Only a node still in its grace is remembered.
		let left = self.views.totals.merged.nodes.values().filter_map(|node| node.departed);
		assert!(
			left.into_iter()
				.all(|left| left.saturating_add(GRACE) > kio::clock::now())
		);
	}
}

#[tokio::test(start_paused = true)]
async fn every_view_matches_what_its_nodes_reported() {
	for seed in 1..=12 {
		let mut sim = Sim::new(seed);
		for _ in 0..40 {
			sim.step().await;
		}
		for node in &mut sim.nodes {
			node.published = None;
		}
		tokio::task::yield_now().await;
		sim.views.totals.settle(grew);
		tokio::time::advance(GRACE).await;
		sim.views.totals.settle(grew);
		assert!(sim.views.totals.merged.nodes.is_empty(), "every departed node folded");
	}
}

/// Real producers join, leave, and restart while the old identity is still announced: what
/// they counted stays, what they held open closes, and nothing counts twice.
#[tokio::test(start_paused = true)]
async fn views_follow_real_producers_through_a_leave_and_a_restart() {
	let origin = produce_origin();
	let mut views = Views::new(&Consumer::new(origin.consume(), Config::new()).unwrap());
	// Per view: bytes, then the pairs started and still open.
	let mut check = async |bytes: u64, nodes: u64, live: u64, children: &[(&str, u64)]| {
		// A held track is served the drain after the request reaches its node.
		for _ in 0..4 {
			drive_tick().await;
			views.settle().await;
		}
		let totals = &views.totals.last[""];
		let prefix = &views.prefix.last[""];
		let bucket = &views.bucket.last[""];
		for traffic in [totals.publisher, prefix.publisher, bucket.publisher] {
			assert_eq!(traffic.bytes, bytes);
			assert_eq!(traffic.subscriptions_started, nodes);
			assert_eq!(traffic.active_subscriptions(), live);
		}
		for sessions in [totals.sessions, bucket.sessions, views.presence.last[""]] {
			assert_eq!((sessions.sessions_started, sessions.active()), (nodes, live));
		}
		let label = bucket.labels["acme"];
		assert_eq!((label.sessions_started, label.active()), (live, live), "a gauge");
		let read: Vec<_> = prefix
			.children
			.iter()
			.map(|(name, child)| (name.as_str(), child.publisher.bytes))
			.collect();
		assert_eq!(read, children);
	};

	let node_a = node_producer(&origin, "a");
	let _a = feed(&node_a, "acme/room", 100).await;
	check(100, 1, 1, &[("room", 100)]).await;
	let node_b = node_producer(&origin, "b");
	let b = feed(&node_b, "acme/other", 40).await;
	check(140, 2, 2, &[("other", 40), ("room", 100)]).await;

	drop((b, node_b));
	check(140, 2, 1, &[("room", 100)]).await;

	let restarted = node_producer(&origin, "a");
	let _restarted = feed(&restarted, "acme/room", 30).await;
	check(170, 3, 1, &[("room", 30)]).await;
}

/// A node whose reader failed while it is still announced keeps its part of the total, and its
/// own entry however long that lasts: only a node that left is forgotten.
#[tokio::test(start_paused = true)]
async fn a_failed_reader_keeps_its_node_while_announced() {
	let origin = produce_origin();
	let mut views = Views::new(&Consumer::new(origin.consume(), Config::new().with_grace(GRACE)).unwrap());
	let epoch = bucket_epoch();
	let counts = Counts {
		bytes: 100,
		started: 2,
		ended: 1,
	};
	let mut node = Published::new(&origin, 0, "node".parse().unwrap(), epoch);
	node.publish(counts);
	views.settle().await;
	assert_eq!(views.totals.last[""].publisher, counts.traffic());

	// Its tracks drop unfinished under the live route.
	let Published {
		route,
		totals,
		bucket,
		presence,
		prefix,
		..
	} = node;
	drop((totals, bucket, presence, prefix));
	views.settle().await;
	tokio::time::advance(GRACE * 2).await;
	views.settle().await;
	assert_eq!(views.totals.last[""].publisher, counts.closed().traffic());
	assert_eq!(
		views.bucket.last[""].paths["acme/room"].publisher,
		counts.closed().traffic()
	);
	assert_eq!(views.totals.merged.nodes.len(), 1);
	assert_eq!(views.bucket.merged.nodes.len(), 1);
	assert!(views.totals.merged.retired.is_empty());
	drop(route);
}
