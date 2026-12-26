#![cfg(feature = "async")]

//! The cases a 2026-11-15 audit of lite-07's route layer found neither a model nor a test
//! for, on real sessions with time mocked.
//!
//! Every case reads like an application: a publisher writes one group of one frame every
//! [`CADENCE`], and a [`Reader`] on a relay follows the path, reads each group, and
//! follows again when its broadcast ends. What a failure costs is its [`Report`]: the
//! longest the reader went without a new group past the cadence, and whatever it missed,
//! read twice, or read from another publisher's stream within one broadcast. The PR that
//! added these reports each number; nothing here judges how long is too long.

mod contest;
mod domains;
mod failures;
mod ingest;

use crate::path_routes::{DEBOUNCE, HOLD, cut, land, lite07};
use crate::route_change::{produce_origin, timed};
use crate::support;
use crate::support::{
	EveryRange, lite07,
	mock::{BidiSpan, MockSession},
};
use moq_net::frame::Frame;

use std::collections::{BTreeMap, BTreeSet};
use std::sync::{
	Arc,
	atomic::{AtomicBool, Ordering},
};
use std::time::Duration;

use futures_channel::mpsc;
use moq_net::{Identity, Prefix, Prefixes, Timestamp, Version, group, origin, track};
use support::harness::{MockConnectOptions, MockPair, connect_mock};

/// How often a publisher writes a group.
pub(super) const CADENCE: Duration = Duration::from_millis(100);

/// The path every case publishes.
pub(super) const PATH: &str = "live";

/// The track every case reads.
const TRACK: &str = "video";

/// How a link between two relays is configured.
#[derive(Clone, Copy, Debug)]
pub(super) struct Join {
	/// What the dialer prices the link at.
	pub cost: u64,
	/// How the dialer marks the link.
	pub link: origin::Link,
	/// The acceptor confines the dialer, a cluster peer or a client as this says, so the
	/// session carries claims across a scoped grant rather than routes.
	pub scoped: Option<origin::Link>,
}

impl Join {
	/// A routing link between peers at `cost`.
	pub fn peer(cost: u64) -> Self {
		Self {
			cost,
			link: origin::Link::Peer,
			scoped: None,
		}
	}
}

/// One session between two relays.
struct Link {
	/// The dialer, then the acceptor.
	ends: [usize; 2],
	cost: u64,
	pair: MockPair,
	/// What the dialer and the acceptor count.
	stats: [moq_net::stats::Registry; 2],
}

/// One direction of one session. Subscribe IDs and first-write order are local to it.
#[derive(Clone)]
struct Traffic {
	from: usize,
	to: usize,
	frames: Vec<(String, BidiSpan)>,
	spans: Vec<(Vec<u8>, BidiSpan)>,
}

impl Traffic {
	fn record(from: usize, to: usize, publisher: &MockSession, subscriber: &MockSession) -> Self {
		let requests = subscriber.bidi_spans(lite07::SUBSCRIBE_STREAM);
		let mut spans = BTreeMap::new();
		for (request, span) in &requests {
			if let Some(id) = lite07::subscribe_id(request) {
				assert!(spans.insert(id, *span).is_none(), "mesh subscriber reused ID {id}");
			}
		}
		let mut frames = Vec::new();
		for stream in publisher.uni_writes(lite07::GROUP_STREAM) {
			for frame in groups(&stream) {
				let id = lite07::subscribe_id(&stream).expect("GROUP with a frame has a header");
				frames.push((frame, spans[&id]));
			}
		}
		Self {
			from,
			to,
			frames,
			spans: requests
				.into_iter()
				.map(|(request, span)| (subscribe_track(&request), span))
				.collect(),
		}
	}
}

/// Relays by index and the sessions between them.
pub(super) struct Mesh {
	pub relays: Vec<origin::Producer>,
	links: Vec<Link>,
	closed: Vec<Traffic>,
}

impl Mesh {
	/// `count` relays, numbered from hop 100 so endpoints keep the low hops.
	pub fn new(count: usize) -> Self {
		Self {
			relays: (0..count as u64).map(|i| produce_origin(100 + i)).collect(),
			links: Vec::new(),
			closed: Vec::new(),
		}
	}

	/// Relay `a` dials relay `b` over lite-07, configured by `join`.
	pub async fn join(&mut self, a: usize, b: usize, join: Join) {
		let dialer = self.relays[a].clone().with_link(join.link);
		let acceptor = self.relays[b].clone();
		let acceptor = match join.scoped {
			None => acceptor.with_link(origin::Link::Peer),
			Some(link) => {
				let grant = Prefixes::from(Prefix::try_from(PATH).unwrap());
				acceptor.with_link(link).scope("", &grant).unwrap()
			}
		};
		let mut options = MockConnectOptions::new(lite07());
		options.client_publish = Some(dialer.consume().with_hidden(true));
		options.client_subscribe = Some(dialer);
		options.server_publish = Some(acceptor.consume().with_hidden(true));
		options.server_subscribe = Some(acceptor);
		options.cost = Some(join.cost);
		let stats = [(); 2].map(|()| moq_net::stats::Registry::new(Default::default()));
		let session = |registry: &moq_net::stats::Registry| {
			let info = moq_net::stats::SessionInfo::new(moq_net::Path::from_static("mesh"));
			registry.tier(Default::default()).session(info)
		};
		options.client_stats = session(&stats[0]);
		options.server_stats = session(&stats[1]);
		let pair = connect_mock(options).await;
		pair.client_transport.record_bidi_writes();
		pair.server_transport.record_bidi_writes();
		self.links.push(Link {
			ends: [a, b],
			cost: join.cost,
			pair,
			stats,
		});
	}

	/// The session between `a` and `b`, either way round.
	pub fn link(&self, a: usize, b: usize) -> &MockPair {
		let link = (self.links.iter())
			.find(|link| link.ends == [a, b] || link.ends == [b, a])
			.unwrap_or_else(|| panic!("no link {a}-{b}"));
		&link.pair
	}

	/// Relay `relay`'s end of its session with `other`.
	pub fn session(&self, relay: usize, other: usize) -> &moq_net::Session {
		let pair = self.link(relay, other);
		let dialed = self.links.iter().any(|link| link.ends == [relay, other]);
		if dialed { &pair.client } else { &pair.server }
	}

	/// Close the session between `a` and `b` at both ends, and forget it.
	pub fn cut(&mut self, a: usize, b: usize) {
		self.close(|link| link.ends == [a, b] || link.ends == [b, a]);
	}

	/// Relay `relay` dies: every session it holds closes at once.
	pub fn kill(&mut self, relay: usize) {
		self.close(|link| link.ends.contains(&relay));
	}

	/// Close every session `which` picks at both ends, keeping what it carried.
	fn close(&mut self, which: impl Fn(&Link) -> bool) {
		let (closed, open) = std::mem::take(&mut self.links).into_iter().partition(which);
		self.links = open;
		for link in closed {
			cut(&link.pair);
			self.closed.extend(Self::carried(&link));
		}
	}

	/// Match each Group Stream to the SUBSCRIBE the other end sent.
	fn carried(link: &Link) -> [Traffic; 2] {
		let [a, b] = link.ends;
		let client = &link.pair.client_transport;
		let server = &link.pair.server_transport;
		[
			Traffic::record(a, b, client, server),
			Traffic::record(b, a, server, client),
		]
	}

	/// The relays at the far end of each link `relay` holds.
	pub fn neighbours(&self, relay: usize) -> Vec<usize> {
		(self.links.iter())
			.filter_map(|link| match link.ends {
				[a, b] if a == relay => Some(b),
				[a, b] if b == relay => Some(a),
				_ => None,
			})
			.collect()
	}

	/// What each relay pays to reach `from` over the routing links up now: Dijkstra over
	/// the link costs, `None` where nothing reaches.
	pub fn distances(&self, from: usize) -> Vec<Option<u64>> {
		let mut distance = vec![None; self.relays.len()];
		let mut queue = std::collections::BinaryHeap::from([std::cmp::Reverse((0, from))]);
		while let Some(std::cmp::Reverse((cost, relay))) = queue.pop() {
			if distance[relay].is_some() {
				continue;
			}
			distance[relay] = Some(cost);
			for link in &self.links {
				let next = match link.ends {
					[a, b] if a == relay => b,
					[a, b] if b == relay => a,
					_ => continue,
				};
				if distance[next].is_none() {
					queue.push(std::cmp::Reverse((cost + link.cost, next)));
				}
			}
		}
		distance
	}

	/// How many frames crossed from relay `from` to `to` on the session between them, with how
	/// many `from` counts as sent and `to` as received.
	pub fn counted(&self, from: usize, to: usize) -> [u64; 3] {
		let link = (self.links.iter())
			.find(|link| link.ends == [from, to] || link.ends == [to, from])
			.unwrap();
		let crossed = (Self::carried(link).iter())
			.filter(|traffic| traffic.from == from)
			.map(|traffic| traffic.frames.len() as u64)
			.sum();
		let frames = |relay: usize, side| {
			let at = usize::from(link.ends[1] == relay);
			(link.stats[at].snapshot().traffic().iter())
				.filter(|(_, role, _)| *role == side)
				.map(|(.., traffic)| traffic.frames)
				.sum()
		};
		use moq_net::stats::Role;
		[crossed, frames(from, Role::Publisher), frames(to, Role::Subscriber)]
	}

	/// Every group that crossed one direction of a link more than once, over every session
	/// between the two relays so far, as `(from, to, group, times)`. A group is known by its
	/// frame, `{tag}:{key}`, in the group streams the sending relay opened.
	/// Only an explicit subscriber cancellation before the next request on the same
	/// session makes a repeat independent. Group delivery itself can be reordered.
	pub fn doubled(&self) -> Vec<(usize, usize, String, usize)> {
		let traffic: Vec<_> = self
			.closed
			.iter()
			.cloned()
			.chain(self.links.iter().flat_map(Self::carried))
			.collect();
		let mut times = BTreeMap::<_, Vec<_>>::new();
		for (session, carried) in traffic.iter().enumerate() {
			for (frame, span) in &carried.frames {
				times
					.entry((carried.from, carried.to, frame.clone()))
					.or_default()
					.push((session, *span));
			}
		}
		(times.into_iter())
			.filter_map(|((from, to, group), mut copies)| {
				copies.sort_unstable_by_key(|(_, span)| span.start);
				let doubled = copies.windows(2).any(|pair| {
					let (a, old) = &pair[0];
					let (b, new) = &pair[1];
					if a != b {
						return true;
					}
					let Some((track, _)) = traffic[*a].spans.iter().find(|(_, span)| span == old) else {
						return true;
					};
					let Some(mut live) = old.cancelled else {
						return true;
					};
					loop {
						let mut extended = false;
						for (candidate_track, candidate) in &traffic[*a].spans {
							if candidate_track != track || candidate == new || candidate.start >= live {
								continue;
							}
							let Some(end) = candidate.cancelled.or(candidate.ended) else {
								return true;
							};
							if end > live {
								live = end;
								extended = true;
							}
						}
						if !extended {
							break;
						}
					}
					live > new.start
				});
				doubled.then_some((from, to, group, copies.len()))
			})
			.collect()
	}
}

/// The SUBSCRIBE body after its ID, which identifies its broadcast and track while ignoring the
/// per-session ID that changes on every replacement.
fn subscribe_track(request: &[u8]) -> Vec<u8> {
	let fallback = || {
		let mut rest = request;
		let Some((size, used)) = read_varint(rest) else {
			return request.to_vec();
		};
		rest = rest
			.get(used..)
			.and_then(|rest| rest.get(..size as usize))
			.unwrap_or_default();
		let Some((_, used)) = read_varint(rest) else {
			return request.to_vec();
		};
		rest[used..].to_vec()
	};
	let mut rest = request;
	let Some((size, used)) = read_varint(rest) else {
		return fallback();
	};
	rest = rest
		.get(used..)
		.and_then(|rest| rest.get(..size as usize))
		.unwrap_or_default();
	let Some((_, used)) = read_varint(rest) else {
		return fallback();
	};
	rest = &rest[used..];
	let Some((broadcast, rest2)) = read_bytes(rest) else {
		return fallback();
	};
	rest = rest2;
	let Some((identity, rest2)) = read_bytes(rest) else {
		return fallback();
	};
	rest = rest2.get(1..).unwrap_or_default();
	let Some((node, used)) = read_varint(rest) else {
		return fallback();
	};
	rest = &rest[used..];
	if node != 0 {
		rest = rest.get(1..).unwrap_or_default();
	}
	let Some((track, rest2)) = read_bytes(rest) else {
		return fallback();
	};
	rest = rest2;
	let Some((count, used)) = read_varint(rest) else {
		return fallback();
	};
	rest = &rest[used..];
	for _ in 0..count {
		if rest.len() < 2 {
			return fallback();
		}
		rest = &rest[2..];
		for end in [false, true] {
			let Some((kind, used)) = read_varint(rest) else {
				return fallback();
			};
			rest = &rest[used..];
			let values = match (kind, end) {
				(0, _) => 0,
				(1, _) => 1,
				(2, _) => 2,
				(3, false) => 2,
				(4, false) => 3,
				_ => return fallback(),
			};
			for _ in 0..values {
				let Some((_, used)) = read_varint(rest) else {
					return fallback();
				};
				rest = &rest[used..];
			}
		}
	}
	let Some(meta) = rest.first() else {
		return fallback();
	};
	let mut key = Vec::new();
	for component in [broadcast, identity, track, std::slice::from_ref(meta)] {
		key.extend_from_slice(&(component.len() as u64).to_be_bytes());
		key.extend_from_slice(component);
	}
	key
}

fn read_varint(input: &[u8]) -> Option<(u64, usize)> {
	let mut rest = input;
	let value = lite07::varint(&mut rest)?;
	Some((value, input.len() - rest.len()))
}

fn read_bytes(input: &[u8]) -> Option<(&[u8], &[u8])> {
	let (size, used) = read_varint(input)?;
	let body = input.get(used..used + size as usize)?;
	Some((body, &input[used + body.len()..]))
}

/// The groups `stream` carries, each known by its [`Feed`] frame's `{tag}:{key}`.
fn groups(stream: &[u8]) -> BTreeSet<String> {
	let digits = |from: usize| (stream[from..].iter()).take_while(|byte| byte.is_ascii_digit()).count();
	let mut found = BTreeSet::new();
	for start in 0..stream.len() {
		if start > 0 && stream[start - 1].is_ascii_uppercase() {
			continue;
		}
		let tag = (stream[start..].iter())
			.take_while(|byte| byte.is_ascii_uppercase())
			.count();
		let key = start + tag + 1;
		if tag == 0 || stream.get(key - 1) != Some(&b':') || digits(key) == 0 {
			continue;
		}
		let end = key + digits(key);
		if stream.get(end) == Some(&b':') && digits(end + 1) > 0 {
			found.insert(String::from_utf8_lossy(&stream[start..end]).into_owned());
		}
	}
	found
}

/// An endpoint publishing [`PATH`] with one [`TRACK`], pushed to relays as a client.
pub(super) struct Source {
	pub origin: origin::Producer,
	pub route: origin::Route,
	pub track: track::Producer,
}

impl Source {
	/// Publish [`PATH`] on a fresh origin `hop`, under `identity` at epoch 0 when given, or a
	/// minted one.
	pub fn new(hop: u64, identity: Option<&Identity>) -> Self {
		Self::on(produce_origin(hop), PATH, identity)
	}

	/// Publish `path` on `origin`, under `identity` at epoch 0 when given.
	pub fn on(origin: origin::Producer, path: &str, identity: Option<&Identity>) -> Self {
		let mut options = origin::RouteOptions::hidden();
		if let Some(identity) = identity {
			options = options.with_identity(identity.clone(), 0);
		}
		let route = origin.route(path, options).unwrap();
		let track = route.broadcast().create_track(TRACK, timed()).unwrap();
		route.announce().unwrap();
		Self { origin, route, track }
	}

	/// Push everything this source publishes to `relay` over `version`, priced `cost`.
	pub async fn push(&self, relay: &origin::Producer, version: Version, cost: u64) -> MockPair {
		let mut options = MockConnectOptions::new(version);
		options.client_publish = Some(self.origin.consume());
		options.server_subscribe = Some(relay.clone());
		options.cost = Some(cost);
		connect_mock(options).await
	}
}

/// A writer adding a group to its tracks every [`CADENCE`] until dropped.
pub(super) struct Feed {
	stop: Arc<AtomicBool>,
}

impl Feed {
	/// Write group `k` at `k` cadences from now, a frame tagged `tag:k`, to every one of
	/// `tracks`: one encoder, or synchronized encoders writing the same bytes.
	pub fn start(tracks: Vec<track::Producer>, tag: &'static str) -> Self {
		Self::grouped(tracks, tag, 1)
	}

	/// [`Self::start`] with `frames` frames to a group, each tagged as a group of its own is.
	pub fn grouped(tracks: Vec<track::Producer>, tag: &'static str, frames: u64) -> Self {
		let stop = Arc::new(AtomicBool::new(false));
		let stopped = stop.clone();
		kio::clock::sim::spawn(async move {
			let mut key = 0u64;
			let mut open: Vec<Option<group::Producer>> = tracks.iter().map(|_| None).collect();
			while !stopped.load(Ordering::Relaxed) {
				let start = key * CADENCE.as_millis() as u64;
				for (track, open) in tracks.iter().zip(&mut open) {
					let frame = Frame::new(
						Timestamp::from_millis(start).unwrap(),
						payload(tag, key, kio::clock::now()),
					);
					let group = match open.take() {
						Some(mut group) => {
							group.write_frame(frame).unwrap();
							group
						}
						None => track.append_group(frame).unwrap(),
					};
					match (key + 1) % frames {
						0 => drop(group.finish().unwrap()),
						_ => *open = Some(group),
					}
				}
				key += 1;
				kio::clock::sleep(CADENCE).await;
			}
		});
		Self { stop }
	}
}

impl Drop for Feed {
	fn drop(&mut self) {
		self.stop.store(true, Ordering::Relaxed);
	}
}

/// A frame naming its writer, its group, and when it was written.
fn payload(tag: &str, key: u64, written: kio::clock::Instant) -> Vec<u8> {
	let micros = written.saturating_duration_since(kio::clock::Instant::ZERO).as_micros();
	format!("{tag}:{key}:{micros}").into_bytes()
}

/// One frame a reader got.
#[derive(Clone, Debug)]
pub(super) struct Got {
	pub at: kio::clock::Instant,
	/// Which broadcast the reader was on, counting from 1: a new one is a restart.
	pub run: usize,
	pub identity: Option<Identity>,
	pub key: u64,
	pub tag: String,
	/// When the publisher wrote it.
	pub written: kio::clock::Instant,
}

/// An application reading [`PATH`] on one node, following the next broadcast whenever
/// its track ends.
pub(super) struct Reader {
	rx: mpsc::UnboundedReceiver<Got>,
	got: Vec<Got>,
}

impl Reader {
	pub fn new(node: &origin::Producer) -> Self {
		let (tx, rx) = mpsc::unbounded();
		let consumer = node.consume();
		kio::clock::sim::spawn(async move {
			let mut follow = consumer.follow(PATH, None).unwrap();
			let mut run = 0;
			loop {
				let broadcast = match follow.available().await {
					Ok(Some(broadcast)) => broadcast,
					// Offline: the next call waits for whatever serves next.
					Ok(None) => continue,
					// Nothing here refuses, so the origin closed.
					Err(_) => return,
				};
				run += 1;
				let identity = broadcast.info().identity.clone();
				// From the live edge, and never skipping a group however late. Oldest first, so a
				// backlog held across a failure reads in key order, as the report counts it.
				let prefs = track::Subscription::default()
					.with_ranges([track::Range::from(track::Start::LATEST)])
					.ordered(track::Order::Ascending);
				let Ok(mut sub) = broadcast.track(TRACK).unwrap().subscribe(prefs).await else {
					continue;
				};
				let mut joined = false;
				while let Ok(Some(mut group)) = sub.recv_group().await {
					if !std::mem::replace(&mut joined, true) {
						let from = track::Range::from(track::Start::Time(group.start));
						let pinned = track::Subscription::default().with_ranges([from]);
						if sub.update(pinned.ordered(track::Order::Ascending)).is_err() {
							break;
						}
					}
					while let Ok(Some(frame)) = group.read_frame().await {
						let text = String::from_utf8(frame.payload.to_vec()).unwrap();
						let [tag, key, micros] = text.splitn(3, ':').collect::<Vec<_>>()[..] else {
							panic!("a frame this module wrote: {text}");
						};
						let micros = Duration::from_micros(micros.parse().unwrap());
						let got = Got {
							at: kio::clock::now(),
							run,
							identity: identity.clone(),
							key: key.parse().unwrap(),
							tag: tag.to_string(),
							written: kio::clock::Instant::ZERO.saturating_add(micros),
						};
						if tx.unbounded_send(got).is_err() {
							return;
						}
					}
				}
			}
		});
		Self { rx, got: Vec::new() }
	}

	/// Every frame read so far.
	pub fn got(&mut self) -> &[Got] {
		while let Ok(got) = self.rx.try_recv() {
			self.got.push(got);
		}
		&self.got
	}

	/// What the reader saw from `since` on.
	pub fn report(&mut self, since: kio::clock::Instant) -> Report {
		let now = kio::clock::now();
		let got = self.got().to_vec();
		let mut report = Report::default();
		let before = got.iter().rev().find(|got| got.at < since);
		report.runs.extend(before.map(|got| got.run));
		let first = before.map(|got| got.run);
		let mut last = before.map_or(since, |got| got.at);
		let mut longest = Duration::ZERO;
		for got in got.iter().filter(|got| got.at >= since) {
			longest = longest.max(got.at.saturating_duration_since(last));
			// A restart reads the new broadcast's backlog, which says nothing of the failure.
			if first.is_none_or(|run| run == got.run) {
				report.lag = report.lag.max(got.at.saturating_duration_since(got.written));
			}
			last = got.at;
			report.after += 1;
		}
		longest = longest.max(now.saturating_duration_since(last));
		report.stall = longest.saturating_sub(CADENCE);
		report
			.runs
			.extend(got.iter().filter(|got| got.at >= since).map(|got| got.run));
		let settled = now.checked_sub(HOLD + DEBOUNCE).unwrap_or(since).max(since);
		report.current = got.iter().any(|got| got.written >= settled);
		for pair in got.windows(2) {
			let [before, after] = [&pair[0], &pair[1]];
			if before.run != after.run {
				continue;
			}
			match after.key.cmp(&(before.key + 1)) {
				std::cmp::Ordering::Less => report.repeated.push(after.key),
				std::cmp::Ordering::Greater => report.missed.extend(before.key + 1..after.key),
				std::cmp::Ordering::Equal => {}
			}
			if before.tag != after.tag || before.identity != after.identity {
				report.spliced.push(after.key);
			}
		}
		report
	}

	/// The tag of the last frame read.
	pub fn tag(&mut self) -> Option<String> {
		self.got().last().map(|got| got.tag.clone())
	}
}

/// What a reader saw across a failure.
#[derive(Clone, Debug, Default)]
pub(super) struct Report {
	/// The longest it went without a new group, past the cadence.
	pub stall: Duration,
	/// The longest a group read since took from its publisher, within the broadcast it had.
	pub lag: Duration,
	/// Frames read since the failure.
	pub after: usize,
	/// It read a group written after the last failure. Every case reports right after
	/// [`quiesce`](crate::path_routes::quiesce) following its last failure, so this is a
	/// group written in the [`HOLD`] and [`DEBOUNCE`] before the report.
	pub current: bool,
	/// The broadcasts it read from the last before the failure on: more than one is a restart.
	pub runs: BTreeSet<usize>,
	/// Groups skipped within one broadcast.
	pub missed: Vec<u64>,
	/// Groups read again within one broadcast.
	pub repeated: Vec<u64>,
	/// Groups read within one broadcast from another publisher or Identity.
	pub spliced: Vec<u64>,
}

impl Report {
	/// Read on across the failure in one broadcast, every group once and from one stream.
	pub fn seamless(&self) -> bool {
		self.current && self.runs.len() == 1 && self.clean()
	}

	/// Nothing missed, repeated, or spliced within a broadcast.
	pub fn clean(&self) -> bool {
		self.missed.is_empty() && self.repeated.is_empty() && self.spliced.is_empty()
	}
}

/// A route a node shows at [`PATH`].
#[derive(Clone, Debug, PartialEq, Eq)]
pub(super) struct Shown {
	pub available: bool,
	pub cost: u64,
	pub identity: Identity,
}

/// What `node` shows at [`PATH`] now, or `None` when it shows nothing.
pub(super) async fn shown(node: &origin::Producer) -> Option<Shown> {
	shown_at(node, PATH).await
}

/// What `node` shows at `path` now, or `None` when it shows nothing.
pub(super) async fn shown_at(node: &origin::Producer, path: &str) -> Option<Shown> {
	let mut routes = node.consume().routes();
	land().await;
	let mut shown = None;
	while let Some(event) = routes.try_next() {
		if event.announce.prefix.as_str() != path {
			continue;
		}
		let route = &event.announce.route;
		shown = match event.kind {
			origin::RouteKind::Start | origin::RouteKind::Update | origin::RouteKind::Restart => Some(Shown {
				available: route.available(),
				cost: route.cost().value(),
				identity: route.identity().clone(),
			}),
			origin::RouteKind::End | origin::RouteKind::Offline => None,
			kind => panic!("unexpected route kind {kind:?}"),
		};
	}
	shown
}

/// One change a node showed at [`PATH`].
#[derive(Clone, Debug, PartialEq, Eq)]
pub(super) struct Seen {
	pub kind: support::Kind,
	pub available: bool,
	pub identity: Identity,
	pub at: kio::clock::Instant,
}

/// Every change a node shows at [`PATH`] past what it shows now.
pub(super) struct Watch {
	rx: mpsc::UnboundedReceiver<Seen>,
}

impl Watch {
	pub async fn new(node: &origin::Producer) -> Self {
		let mut routes = node.consume().routes();
		let (tx, rx) = mpsc::unbounded();
		kio::clock::sim::spawn(async move {
			while let Some(event) = routes.next().await {
				if event.announce.prefix.as_str() != PATH {
					continue;
				}
				let kind = match event.kind {
					origin::RouteKind::Start => support::Kind::Start,
					origin::RouteKind::Update => support::Kind::Update,
					origin::RouteKind::Restart => support::Kind::Restart,
					origin::RouteKind::End => support::Kind::End,
					origin::RouteKind::Offline => support::Kind::Offline,
					kind => panic!("unexpected route kind {kind:?}"),
				};
				let seen = Seen {
					kind,
					available: event.announce.route.available(),
					identity: event.announce.route.identity().clone(),
					at: kio::clock::now(),
				};
				if tx.unbounded_send(seen).is_err() {
					break;
				}
			}
		});
		let mut watch = Self { rx };
		land().await;
		watch.seen();
		watch
	}

	/// What the node showed since the last call.
	pub fn seen(&mut self) -> Vec<Seen> {
		std::iter::from_fn(|| self.rx.try_recv().ok()).collect()
	}
}

/// Bufferbloat on `pair`: its queue deepens evenly to `peak` over as long, then overflows,
/// and the session drops.
pub(super) async fn bloat(pair: &MockPair, peak: Duration) {
	const STEPS: u32 = 10;
	for step in 1..=STEPS {
		pair.client_transport.set_latency(peak * step / STEPS);
		kio::clock::sleep(peak / STEPS).await;
	}
	cut(pair);
}

/// Each reader's [`Report`] from `since` on, all printed under `case` before any is judged.
pub(super) fn reports(readers: &mut [Reader], since: kio::clock::Instant, case: &str) -> Vec<Report> {
	let reports: Vec<_> = readers.iter_mut().map(|reader| reader.report(since)).collect();
	for (i, report) in reports.iter().enumerate() {
		measured(&format!("{case}, reader R{i}"), report);
	}
	reports
}

/// Print a case's measurements, which the PR reports.
pub(super) fn measured(case: &str, report: &Report) {
	eprintln!(
		"measured {case}: stall {:?}, lag {:?}, runs {:?}, missed {:?}, repeated {:?}, spliced {:?}",
		report.stall, report.lag, report.runs, report.missed, report.repeated, report.spliced
	);
}

/// A ring of `count` relays, each linked to the next at cost 1.
pub(super) async fn ring(count: usize) -> Mesh {
	let mut mesh = Mesh::new(count);
	for i in 0..count {
		mesh.join(i, (i + 1) % count, Join::peer(1)).await;
	}
	mesh
}

/// A reader on every relay of `mesh`, each past its first group.
pub(super) async fn readers(mesh: &Mesh) -> Vec<Reader> {
	let readers = mesh.relays.iter().map(Reader::new).collect();
	kio::clock::sleep(CADENCE * 10).await;
	readers
}

/// Exercise the wire log with just the headers and frame labels the audit reads.
/// Send the groups in reverse order, after both requests have gone out.
#[kio::test]
async fn live_overlapping_duplicate_subscriptions_stay_doubled() {
	use moq_net::StreamError;
	use moq_net::transport::poll::{RecvStream as _, SendStream as _, Session as _};

	for (overlap, reset) in [
		(true, StreamError::Cancel),
		(false, StreamError::Internal),
		(false, StreamError::Cancel),
	] {
		let (publisher, subscriber) = support::mock::create_mock_session_pair(Default::default());
		subscriber.record_bidi_writes();
		let (mut first, _recv) = subscriber.open_bi(Default::default()).await.unwrap();
		let (mut second, _recv2) = subscriber.open_bi(Default::default()).await.unwrap();
		first.write(&[lite07::SUBSCRIBE_STREAM, 1, 1]).await.unwrap();
		if !overlap {
			first.reset(reset.to_code());
		}
		second.write(&[lite07::SUBSCRIBE_STREAM, 1, 2]).await.unwrap();
		if overlap {
			first.reset(reset.to_code());
		}
		for id in [2, 1] {
			let mut group = publisher.open_uni(Default::default()).await.unwrap();
			group.write(&[lite07::GROUP_STREAM, 2, id, 0]).await.unwrap();
			group.write(b"P:0:0").await.unwrap();
		}
		let mut mesh = Mesh::new(0);
		mesh.closed.push(Traffic::record(1, 2, &publisher, &subscriber));
		if overlap || reset != StreamError::Cancel {
			assert_eq!(mesh.doubled(), [(1, 2, "P:0".into(), 2)]);
		} else {
			assert_eq!(mesh.doubled(), []);
		}
	}

	// A third subscription must keep a duplicate visible when the middle subscription
	// kept demand live between the first cancellation and the repeated stream.
	let (publisher, subscriber) = support::mock::create_mock_session_pair(Default::default());
	subscriber.record_bidi_writes();
	let (mut first, _recv) = subscriber.open_bi(Default::default()).await.unwrap();
	let (mut middle, _recv2) = subscriber.open_bi(Default::default()).await.unwrap();
	first.write(&[lite07::SUBSCRIBE_STREAM, 1, 1]).await.unwrap();
	middle.write(&[lite07::SUBSCRIBE_STREAM, 1, 2]).await.unwrap();
	first.reset(StreamError::Cancel.to_code());
	let (mut last, _recv3) = subscriber.open_bi(Default::default()).await.unwrap();
	last.write(&[lite07::SUBSCRIBE_STREAM, 1, 3]).await.unwrap();
	for id in [1, 3] {
		let mut group = publisher.open_uni(Default::default()).await.unwrap();
		group.write(&[lite07::GROUP_STREAM, 2, id, 0]).await.unwrap();
		group.write(b"P:0:0").await.unwrap();
	}
	let mut mesh = Mesh::new(0);
	mesh.closed.push(Traffic::record(1, 2, &publisher, &subscriber));
	assert_eq!(mesh.doubled(), [(1, 2, "P:0".into(), 2)]);

	// A later subscription after demand reached zero is an independent request.
	let (publisher, subscriber) = support::mock::create_mock_session_pair(Default::default());
	subscriber.record_bidi_writes();
	let (mut first, _recv) = subscriber.open_bi(Default::default()).await.unwrap();
	first.write(&[lite07::SUBSCRIBE_STREAM, 1, 1]).await.unwrap();
	first.reset(StreamError::Cancel.to_code());
	let (mut middle, _recv2) = subscriber.open_bi(Default::default()).await.unwrap();
	middle.write(&[lite07::SUBSCRIBE_STREAM, 1, 2]).await.unwrap();
	middle.reset(StreamError::Cancel.to_code());
	let (mut last, _recv3) = subscriber.open_bi(Default::default()).await.unwrap();
	last.write(&[lite07::SUBSCRIBE_STREAM, 1, 3]).await.unwrap();
	for id in [1, 3] {
		let mut group = publisher.open_uni(Default::default()).await.unwrap();
		group.write(&[lite07::GROUP_STREAM, 2, id, 0]).await.unwrap();
		group.write(b"P:0:0").await.unwrap();
	}
	let mut mesh = Mesh::new(0);
	mesh.closed.push(Traffic::record(1, 2, &publisher, &subscriber));
	assert_eq!(mesh.doubled(), []);

	// A peer reset stays visible after the reader consumes it, so a later CANCEL is not
	// mistaken for the subscriber ending a live demand.
	let (publisher, subscriber) = support::mock::create_mock_session_pair(Default::default());
	subscriber.record_bidi_writes();
	let (mut first, mut first_recv) = subscriber.open_bi(Default::default()).await.unwrap();
	first.write(&[lite07::SUBSCRIBE_STREAM, 1, 1]).await.unwrap();
	let (mut response, _request) = publisher.accept_bi().await.unwrap();
	response.reset(StreamError::Internal.to_code());
	assert!(first_recv.read_chunk(usize::MAX).await.is_err());
	first.reset(StreamError::Cancel.to_code());
	let (mut last, _recv) = subscriber.open_bi(Default::default()).await.unwrap();
	last.write(&[lite07::SUBSCRIBE_STREAM, 1, 2]).await.unwrap();
	for id in [1, 2] {
		let mut group = publisher.open_uni(Default::default()).await.unwrap();
		group.write(&[lite07::GROUP_STREAM, 2, id, 0]).await.unwrap();
		group.write(b"P:0:0").await.unwrap();
	}
	let mut mesh = Mesh::new(0);
	mesh.closed.push(Traffic::record(1, 2, &publisher, &subscriber));
	assert_eq!(mesh.doubled(), [(1, 2, "P:0".into(), 2)]);

	// FIN does not cancel a subscription's delivery demand, so it cannot exempt a repeat.
	let (publisher, subscriber) = support::mock::create_mock_session_pair(Default::default());
	subscriber.record_bidi_writes();
	let (mut first, _recv) = subscriber.open_bi(Default::default()).await.unwrap();
	first.write(&[lite07::SUBSCRIBE_STREAM, 1, 1]).await.unwrap();
	first.finish().unwrap();
	let (mut last, _recv2) = subscriber.open_bi(Default::default()).await.unwrap();
	last.write(&[lite07::SUBSCRIBE_STREAM, 1, 2]).await.unwrap();
	for id in [1, 2] {
		let mut group = publisher.open_uni(Default::default()).await.unwrap();
		group.write(&[lite07::GROUP_STREAM, 2, id, 0]).await.unwrap();
		group.write(b"P:0:0").await.unwrap();
	}
	let mut mesh = Mesh::new(0);
	mesh.closed.push(Traffic::record(1, 2, &publisher, &subscriber));
	assert_eq!(mesh.doubled(), [(1, 2, "P:0".into(), 2)]);
}
