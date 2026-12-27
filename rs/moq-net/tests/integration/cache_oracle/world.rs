//! Runs one script against the three topologies at once, recording what each read got.

use std::collections::BTreeMap;
use std::sync::{Arc, Mutex};
use std::task::Poll;
use std::time::Duration;

use futures_util::future::{AbortHandle, Abortable};
use futures_util::stream::{FuturesUnordered, StreamExt as _};
use moq_net::frame::Frame;
use moq_net::track::{Range, Start, Subscription};
use moq_net::{Timescale, Timestamp, Version, cache, group, origin, track};

use super::script::{Case, End, Hole, Point, Read, Step, Tune};
use super::wire::{self, Exchange};
use crate::support::harness::{MockConnectOptions, MockPair, connect_mock, spawn};

/// What the publisher did, which every answer is held to.
#[derive(Debug, Default)]
pub struct Truth {
	pub groups: BTreeMap<u64, Published>,
	/// The starts declared never to exist.
	pub skipped: Vec<std::ops::Range<u64>>,
	/// The starts dropped instead, which may still get a group.
	pub holes: Vec<std::ops::Range<u64>>,
	/// When the track ended, or its publisher was lost.
	pub finished: Option<Duration>,
	pub vanished: Option<Duration>,
}

#[derive(Debug)]
pub struct Published {
	/// When it was created.
	pub at: Duration,
	pub frames: Vec<Sample>,
	/// When each frame became visible to the publisher.
	pub frame_at: Vec<Duration>,
	pub end: Option<Ended>,
}

/// How and when the publisher ended a group, and where a whole one ends.
#[derive(Debug)]
pub struct Ended {
	pub at: Duration,
	pub end: End,
	pub reach: Option<u64>,
}

/// A frame's timestamp and payload.
pub type Sample = (u64, String);

/// Frame `index` of group `start`, padded to `size`.
fn payload(start: u64, index: usize, size: usize) -> Vec<u8> {
	let mut payload = format!("{start}/{index}").into_bytes();
	payload.resize(payload.len().max(size), b' ');
	payload
}

/// A payload as its content and length: any other byte in it shows.
fn describe(payload: &[u8]) -> String {
	format!(
		"{}+{}",
		String::from_utf8_lossy(payload).trim_end_matches(' '),
		payload.len()
	)
}

/// Where a read runs.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Topology {
	/// Straight from the publisher.
	Direct,
	/// Through relays that never held anything.
	Cold,
	/// Through the relays every earlier read warmed.
	Warm,
}

pub const TOPOLOGIES: [Topology; 3] = [Topology::Direct, Topology::Cold, Topology::Warm];

/// What one read got so far.
#[derive(Clone, Debug, Default)]
pub struct Answer {
	pub groups: Vec<Delivered>,
	/// How the read ended: `None` while it waits, or its error.
	pub end: Option<Result<(), String>>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Delivered {
	pub start: u64,
	pub at: Duration,
	/// The index of its first frame.
	pub from: u64,
	pub frames: Vec<Sample>,
	pub end: Option<Closed>,
}

/// How a delivered group ended.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Closed {
	/// Every frame, reaching its end if the publisher said where.
	Clean(Option<u64>),
	Failed(String),
}

/// One read of the script and its answer in each topology.
pub struct Asked {
	pub at: Duration,
	pub hops: usize,
	pub read: Request,
	/// Each update, and the topologies whose read was still going to take it.
	pub tunes: Vec<(Duration, Tune, Vec<Topology>)>,
	pub cancelled: Option<Duration>,
	pub answers: [Answer; 3],
}

/// A read with its points resolved to times.
#[derive(Clone, Debug)]
pub enum Request {
	Fetch(u64, i8),
	Subscribe(Subscription),
}

/// Everything a case left to judge.
pub struct Report {
	/// The track's max age.
	pub max_age: Option<Duration>,
	pub truth: Truth,
	pub reads: Vec<Asked>,
	/// The groups that reached each warm relay, nearest the publisher first.
	pub arrivals: Vec<Arrivals>,
	/// Every SUBSCRIBE exchange of every link.
	pub exchanges: Vec<Exchange>,
	pub ended: Duration,
}

/// When each group reached a relay: the start of the step it came in.
pub type Arrivals = Vec<(Duration, u64)>;

struct Pending {
	at: Duration,
	hops: usize,
	read: Request,
	tunes: Vec<(Duration, Tune, Vec<Topology>)>,
	cancelled: Option<Duration>,
	views: Vec<View>,
}

/// One topology's running read.
struct View {
	answer: Arc<Mutex<Answer>>,
	control: Arc<Mutex<Option<track::Control>>>,
	/// The links the read alone uses, which outlive it so a cancel ends the read and not them.
	links: Arc<Mutex<Vec<MockPair>>>,
	stop: AbortHandle,
}

struct Relay {
	origin: origin::Producer,
	pool: cache::Pool,
	/// Its links to the hop before it, preferred first.
	up: Vec<MockPair>,
}

struct World {
	case: Case,
	epoch: kio::clock::Instant,
	/// The newest group's start, for [`lookup`].
	newest: kio::Producer<Option<u64>>,
	publisher: origin::Producer,
	track: Option<track::Producer>,
	finished: Option<track::Finished>,
	open: BTreeMap<u64, group::Producer>,
	truth: Truth,
	/// The holes nothing was inserted in yet.
	holes: Vec<std::ops::Range<u64>>,
	warm: Vec<Relay>,
	drained: bool,
	arrivals: Vec<Arrivals>,
	reads: Vec<Pending>,
	nodes: Nodes,
}

/// How long a publisher takes to look for an old group.
const LOOKUP: Duration = Duration::from_millis(20);

/// Answer a fill as a publisher that keeps nothing its cache lets go of, but may yet produce what
/// is past its newest group, which it answers once a newer group passes it.
async fn lookup(mut fill: track::FillGroups, newest: kio::Consumer<Option<u64>>) {
	kio::clock::sleep(LOOKUP).await;
	let end = fill.end();
	let mut next = fill.start().group;
	let mut wanted = fill.wanted();
	while wanted.is_some() && next < end {
		let passed = kio::wait(|waiter| {
			let passed = newest.poll(waiter, |newest| match **newest {
				Some(newest) if newest >= next => Poll::Ready(newest),
				_ => Poll::Pending,
			});
			if let Poll::Ready(passed) = passed {
				return Poll::Ready(passed.ok());
			}
			wanted = std::task::ready!(fill.poll_wanted_changed(waiter));
			Poll::Ready(None)
		});
		if let Some(newest) = passed.await {
			fill.drop_groups(next..end.min(newest + 1));
			next = newest + 1;
		}
	}
}

/// Hands every origin its own node id.
#[derive(Clone, Default)]
struct Nodes(Arc<std::sync::atomic::AtomicU64>);

impl Nodes {
	fn origin(&self, pool: cache::Pool) -> origin::Producer {
		let id = self.0.fetch_add(1, std::sync::atomic::Ordering::Relaxed) + 1;
		let mut config = origin::Config::new(std::num::NonZeroU64::new(id).unwrap());
		config.proxy = true;
		config.pool = pool;
		let (origin, driver) = origin::Producer::new(config);
		spawn(driver);
		origin
	}

	/// A relay with its default cache.
	fn relay(&self) -> origin::Producer {
		self.origin(cache::Pool::new(cache::Config::default()))
	}
}

/// Have `to` pull what `from` publishes.
async fn link(from: &origin::Producer, to: &origin::Producer, latency: Duration, cost: u64) -> MockPair {
	let version = Version::ALL
		.iter()
		.copied()
		.find(|version| version.as_str() == "moq-lite-07")
		.expect("moq-lite-07");
	let mut options = MockConnectOptions::new(version);
	options.server_publish = Some(from.consume().with_hidden(true));
	options.client_subscribe = Some(to.clone());
	options.latency = latency;
	options.cost = Some(cost);
	let pair = connect_mock(options).await;
	pair.client_transport.record_bidi_writes();
	pair
}

/// A selector's pick out of `items`.
fn pick<T: Copy>(items: &[T], at: usize) -> Option<T> {
	(!items.is_empty()).then(|| items[at % items.len()])
}

/// What a warm relay may hold: room for everything is still a limit, as a pool without one tracks
/// nothing to evict.
fn capacity(case: &Case) -> u64 {
	case.capacity.unwrap_or(u64::MAX / 2)
}

pub async fn run(case: Case) -> Report {
	let nodes = Nodes::default();
	let publisher = nodes.origin(cache::Pool::unbounded());
	let mut warm = Vec::new();
	for hop in 0..case.relays {
		let pool = cache::Pool::new(cache::Config::default().with_capacity(capacity(&case)));
		let origin = nodes.origin(pool.clone());
		let from = warm.last().map_or(&publisher, |relay: &Relay| &relay.origin);
		let mut up = vec![link(from, &origin, case.latency, 1).await];
		if hop == 0 && case.twin {
			up.push(link(from, &origin, case.latency, 5).await);
		}
		warm.push(Relay { origin, pool, up });
	}
	let route = publisher.route("live", origin::RouteOptions::hidden()).unwrap();
	let info = track::Info::default()
		.with_timescale(Timescale::MILLI)
		.with_max_age(case.max_age);
	let track = route.broadcast().create_track("video", info).unwrap();
	route.announce().unwrap();
	let newest = kio::Producer::new(None);
	if case.history {
		let (requests, newest) = (track.requests(), newest.consume());
		drop(kio::clock::sim::spawn(async move {
			while let Ok(Some(fill)) = kio::wait(|waiter| requests.poll_requested_fill(waiter)).await {
				drop(kio::clock::sim::spawn(lookup(fill, newest.clone())));
			}
		}));
	}
	// The mesh settles before the script starts.
	kio::clock::sleep(super::script::QUIET).await;

	let mut world = World {
		epoch: kio::clock::now(),
		newest,
		publisher,
		track: Some(track),
		finished: None,
		open: BTreeMap::new(),
		truth: Truth::default(),
		holes: Vec::new(),
		arrivals: vec![Vec::new(); warm.len()],
		warm,
		drained: false,
		reads: Vec::new(),
		nodes,
		case,
	};
	for step in world.case.steps.clone() {
		let from = world.now();
		world.step(step).await;
		kio::clock::sleep(world.case.pace.gap()).await;
		world.sample(from);
	}
	// Whatever is still owed arrives well within this, once the groups left open end: where one
	// ends may be all that says where a time falls.
	let from = world.now();
	for start in world.open.keys().copied().collect::<Vec<_>>() {
		world.end(start, End::Whole);
	}
	kio::clock::sleep(super::script::QUIET * 2).await;
	world.sample(from);
	let report = world.report();
	drop(route);
	report.trace();
	report
}

impl World {
	fn now(&self) -> Duration {
		kio::clock::now().saturating_duration_since(self.epoch)
	}

	fn scale(time: u64) -> Timestamp {
		Timestamp::from_millis(time).unwrap()
	}

	async fn step(&mut self, step: Step) {
		match step {
			Step::Append {
				frames,
				size,
				end,
				hole,
			} => self.append(frames, size, end, hole),
			Step::Insert { at, end } => self.insert(at, end),
			Step::Write { group, size } => self.write(group, size),
			Step::End { group, end } => {
				let open: Vec<u64> = self.open.keys().copied().collect();
				if let Some(start) = pick(&open, group) {
					self.end(start, end);
				}
			}
			Step::Finish => {
				if let Some(track) = self.track.take() {
					self.finished = Some(track.finish().unwrap());
					self.truth.finished = Some(self.now());
				}
			}
			Step::Vanish => {
				if self.track.take().is_some() || self.finished.take().is_some() {
					self.open.clear();
					let now = self.now();
					for group in self.truth.groups.values_mut() {
						group.end.get_or_insert(Ended {
							at: now,
							end: End::Aborted,
							reach: None,
						});
					}
					self.truth.vanished = Some(now);
				}
			}
			Step::Read { hop, read } => self.read(hop, read),
			Step::Update { read, tune } => self.update(read, tune),
			Step::Cancel { read } => {
				let now = self.now();
				if !self.reads.is_empty() {
					let at = read % self.reads.len();
					let read = &mut self.reads[at];
					read.cancelled.get_or_insert(now);
					read.views.iter().for_each(|view| view.stop.abort());
				}
			}
			Step::Evict { hop } => {
				let pool = &self.warm[hop % self.warm.len()].pool;
				pool.resize(0);
				kio::clock::sleep(Duration::from_millis(1)).await;
				pool.resize(capacity(&self.case));
			}
			Step::Drain => {
				// Only once: the other route is then the only one left.
				if self.case.twin && !std::mem::replace(&mut self.drained, true) {
					self.warm[0].up[0]
						.server
						.goaway(moq_net::goaway::Goaway::new())
						.unwrap();
				}
			}
		}
	}

	fn append(&mut self, frames: usize, size: usize, end: End, hole: Hole) {
		let Some(track) = &self.track else { return };
		let last = self.truth.groups.last_key_value();
		let (floor, from) = last.map_or((0, 0), |(&start, group)| (group.reach() + 1, start + 1));
		let start = floor.max(self.now().as_millis() as u64);
		match hole {
			Hole::Skipped => self.truth.skipped.push(from..start),
			// Only past the group's end: nothing may start inside it.
			Hole::Dropped if floor < start => {
				track.requests().drop_groups(floor..start).unwrap();
				self.truth.skipped.push(from..floor);
				self.holes.push(floor..start);
				self.truth.holes.push(floor..start);
			}
			Hole::Dropped => self.truth.skipped.push(from..start),
		}
		let group = track
			.append_group(Frame::new(Self::scale(start), payload(start, 0, size)))
			.unwrap();
		self.fill(group, frames, size, end);
	}

	/// Create a group halfway into a hole.
	fn insert(&mut self, at: usize, end: End) {
		let Some(track) = &self.track else { return };
		if self.holes.is_empty() {
			return;
		}
		let hole = self.holes.remove(at % self.holes.len());
		let start = hole.start + (hole.end - hole.start) / 2;
		// A group whose frames or declared end took the hole in leaves no room there.
		let below = self.truth.groups.range(..start).next_back();
		if below.is_some_and(|(_, group)| group.reach() > start || group.frames.last().unwrap().0 == start) {
			return;
		}
		let requests = track.requests();
		let group = requests.create_group(Frame::new(Self::scale(start), payload(start, 0, 16)));
		self.fill(group.unwrap(), 1, 16, end);
	}

	/// Record a group just created and give it the rest of its frames.
	fn fill(&mut self, group: group::Producer, frames: usize, size: usize, end: End) {
		let start = group.start;
		let mut newest = self.newest.write().ok().expect("the publisher never closes it");
		*newest = (*newest).max(Some(start));
		drop(newest);
		self.truth.groups.insert(
			start,
			Published {
				at: self.now(),
				frames: vec![(start, describe(&payload(start, 0, size)))],
				frame_at: vec![self.now()],
				end: None,
			},
		);
		self.open.insert(start, group);
		for _ in 1..frames {
			self.write_to(start, size);
		}
		self.end(start, end);
	}

	fn write(&mut self, group: usize, size: usize) {
		let open: Vec<u64> = self.open.keys().copied().collect();
		if let Some(start) = pick(&open, group) {
			self.write_to(start, size);
		}
	}

	fn write_to(&mut self, start: u64, size: usize) {
		let above = self.above(start);
		let written_at = self.now();
		let published = self.truth.groups.get_mut(&start).unwrap();
		let index = published.frames.len();
		let time = (published.frames.last().unwrap().0 + 1).min(above - 1);
		let payload = payload(start, index, size);
		published.frames.push((time, describe(&payload)));
		published.frame_at.push(written_at);
		let group = self.open.get_mut(&start).unwrap();
		group.write_frame(Frame::new(Self::scale(time), payload)).unwrap();
	}

	/// The latest a group may reach: the start of the next one.
	fn above(&self, start: u64) -> u64 {
		self.truth
			.groups
			.range(start + 1..)
			.next()
			.map_or(u64::MAX, |(&start, _)| start)
	}

	fn end(&mut self, start: u64, end: End) {
		if end == End::Open {
			return;
		}
		let above = self.above(start);
		let now = self.now();
		let group = self.open.remove(&start).unwrap();
		let published = self.truth.groups.get_mut(&start).unwrap();
		let past = published.frames.last().unwrap().0 + 1;
		let reach = match end {
			End::Whole => Some(past.min(above)),
			End::Reaching => Some(past.max(now.as_millis() as u64).min(above)),
			_ => None,
		};
		match end {
			End::Whole | End::Reaching => drop(group.finish_at(reach.unwrap()).unwrap()),
			End::Closed => drop(group.finish().unwrap()),
			End::Aborted => group.abort(),
			End::Skipped => group.skip(),
			End::Open => unreachable!("left open above"),
		}
		published.end = Some(Ended { at: now, end, reach });
	}

	/// The time a point names, once a group exists to name it by.
	fn time(&self, point: Point) -> u64 {
		let starts: Vec<u64> = self.truth.groups.keys().copied().collect();
		pick(&starts, point.group).unwrap_or(0) + point.past
	}

	fn read(&mut self, hop: usize, read: Read) {
		let tuned = |range: Range, tune: Tune| range.with_priority(tune.priority).with_order(tune.order());
		let request = match read {
			Read::Fetch { at, priority } => Request::Fetch(self.time(at), priority),
			Read::Range { start, end, tune } => {
				let end = self.time(end);
				let start = start.map_or(Start::Oldest, |start| Start::Time(self.time(start).min(end)));
				let range = tuned(Range::from(start), tune).with_end(end);
				Request::Subscribe(Subscription::default().with_ranges([range]))
			}
			Read::Live { behind, history, tune } => {
				let live = Start::Live {
					min: behind,
					max: tune.max_age,
				};
				let mut ranges = vec![tuned(Range::from(live), tune)];
				if let Some(history) = history {
					ranges.push(tuned(Range::from(Start::Time(self.time(history))), tune));
				}
				Request::Subscribe(Subscription::default().with_ranges(ranges))
			}
		};
		let hops = hop % self.warm.len() + 1;
		let views = TOPOLOGIES
			.into_iter()
			.map(|topology| self.view(topology, hops, request.clone()))
			.collect();
		self.reads.push(Pending {
			at: self.now(),
			hops,
			read: request,
			tunes: Vec::new(),
			cancelled: None,
			views,
		});
	}

	/// Start a read from a new viewer, behind the relays `topology` puts before it.
	fn view(&self, topology: Topology, hops: usize, request: Request) -> View {
		let from = match topology {
			Topology::Warm => self.warm[hops - 1].origin.clone(),
			_ => self.publisher.clone(),
		};
		let fresh = match topology {
			Topology::Cold => hops,
			_ => 0,
		};
		let (stop, stopped) = AbortHandle::new_pair();
		let view = View {
			answer: Default::default(),
			control: Default::default(),
			links: Default::default(),
			stop,
		};
		let (answer, control, links) = (view.answer.clone(), view.control.clone(), view.links.clone());
		let (nodes, latency, epoch) = (self.nodes.clone(), self.case.latency, self.epoch);
		drop(kio::clock::sim::spawn(async move {
			let mut from = from;
			for _ in 0..=fresh {
				let next = nodes.relay();
				let pair = link(&from, &next, latency, 1).await;
				links.lock().unwrap().push(pair);
				from = next;
			}
			let reading = observe(&from, request, &answer, &control, epoch);
			if let Ok(end) = Abortable::new(reading, stopped).await {
				answer.lock().unwrap().end = Some(end.map_err(|err| format!("{err:?}")));
			}
			// The viewer stays up, so its links close with the case rather than the read.
			std::future::pending::<()>().await;
			drop(from);
		}));
		view
	}

	fn update(&mut self, read: usize, tune: Tune) {
		if self.reads.is_empty() {
			return;
		}
		let now = self.now();
		let at = read % self.reads.len();
		let read = &mut self.reads[at];
		if read.cancelled.is_some() {
			return;
		}
		let mut applied = Vec::new();
		for (view, topology) in read.views.iter().zip(TOPOLOGIES) {
			let control = view.control.lock().unwrap();
			let Some(control) = &*control else { continue };
			let mut subscription = control.subscription();
			for range in &mut subscription.ranges {
				range.priority = tune.priority;
				range.order = tune.order();
				if let Start::Live { max, .. } = &mut range.start {
					*max = tune.max_age;
				}
			}
			if tune.widen {
				subscription.ranges.push(
					Range::from(Start::Oldest)
						.with_priority(tune.priority)
						.with_order(tune.order()),
				);
			}
			// Refused only once the read ended.
			if control.update(subscription).is_ok() {
				applied.push(topology);
			}
		}
		if !applied.is_empty() {
			read.tunes.push((now, tune, applied));
		}
	}

	/// Note the groups that reached each warm relay in the step begun at `from`.
	fn sample(&mut self, from: Duration) {
		for (relay, arrivals) in self.warm.iter().zip(&mut self.arrivals) {
			let mut seen: Vec<u64> = relay
				.up
				.iter()
				.flat_map(|pair| wire::groups(&pair.server_transport))
				.collect();
			for (_, start) in arrivals.iter() {
				let at = seen
					.iter()
					.position(|seen| seen == start)
					.expect("a stream stays logged");
				seen.swap_remove(at);
			}
			arrivals.extend(seen.into_iter().map(|start| (from, start)));
		}
	}

	fn report(&mut self) -> Report {
		let mut exchanges = Vec::new();
		for (hop, relay) in self.warm.iter().enumerate() {
			for pair in &relay.up {
				exchanges.extend(wire::exchanges(
					&format!("warm relay {hop}"),
					&pair.client_transport,
					self.epoch,
				));
			}
		}
		for (at, read) in self.reads.iter().enumerate() {
			for (view, topology) in read.views.iter().zip(TOPOLOGIES) {
				for (hop, pair) in view.links.lock().unwrap().iter().enumerate() {
					let name = format!("read {at} {topology:?} hop {hop}");
					exchanges.extend(wire::exchanges(&name, &pair.client_transport, self.epoch));
				}
			}
		}
		let ended = self.now();
		let reads = self.reads.drain(..).map(|read| Asked {
			at: read.at,
			hops: read.hops,
			read: read.read,
			tunes: read.tunes,
			cancelled: read.cancelled,
			answers: std::array::from_fn(|at| read.views[at].answer.lock().unwrap().clone()),
		});
		Report {
			max_age: self.case.max_age,
			reads: reads.collect(),
			truth: std::mem::take(&mut self.truth),
			arrivals: std::mem::take(&mut self.arrivals),
			exchanges,
			ended,
		}
	}
}

impl Report {
	/// Write everything to the case's log, which a failure keeps.
	fn trace(&self) {
		for (start, group) in &self.truth.groups {
			eprintln!("published {start}: {group:?}");
		}
		for (index, read) in self.reads.iter().enumerate() {
			eprintln!(
				"read {index} {read}: tuned {:?}, cancelled {:?}",
				read.tunes, read.cancelled
			);
			for (answer, topology) in read.answers.iter().zip(TOPOLOGIES) {
				eprintln!("  {topology:?}: {answer:?}");
			}
		}
		for (hop, arrivals) in self.arrivals.iter().enumerate() {
			eprintln!("reached warm relay {hop}: {arrivals:?}");
		}
		for exchange in &self.exchanges {
			eprintln!("{exchange:?}");
		}
	}
}

impl Published {
	/// The last timestamp the group is known to cover.
	pub fn reach(&self) -> u64 {
		self.reach_at(Duration::MAX)
	}

	/// The last timestamp visible at `at`.
	pub fn reach_at(&self, at: Duration) -> u64 {
		let last = self
			.frames
			.iter()
			.zip(&self.frame_at)
			.filter(|(_, written)| **written <= at)
			.map(|(frame, _)| frame.0)
			.next_back()
			.unwrap_or_default();
		self.end
			.as_ref()
			.filter(|end| end.at <= at)
			.and_then(|end| end.reach)
			.map_or(last, |reach| reach.max(last))
	}

	pub fn newest_frame_at(&self, at: Duration) -> Option<u64> {
		self.frames
			.iter()
			.zip(&self.frame_at)
			.filter(|(_, written)| **written <= at)
			.map(|(frame, _)| frame.0)
			.max()
	}
}

/// Read `request` from the viewer `at` to its end, recording what it gets as it gets it.
async fn observe(
	at: &origin::Producer,
	request: Request,
	answer: &Mutex<Answer>,
	control: &Mutex<Option<track::Control>>,
	epoch: kio::clock::Instant,
) -> moq_net::Result<()> {
	let broadcast = at.consume().follow("live", None).unwrap().available().await?.unwrap();
	let track = broadcast.track("video")?;
	let mut sub = match request {
		Request::Fetch(start, priority) => {
			let fetch = group::Fetch::default().with_priority(priority);
			let group = track.fetch_group(start, fetch).await?;
			receive(group, answer, epoch).await;
			return Ok(());
		}
		Request::Subscribe(subscription) => track.subscribe(subscription).await?,
	};
	*control.lock().unwrap() = Some(sub.control());
	let mut reading = FuturesUnordered::new();
	let end = loop {
		let mut next = std::pin::pin!(kio::wait(|waiter| sub.poll_recv_group(waiter)));
		let next = std::future::poll_fn(|cx| {
			while let Poll::Ready(Some(())) = reading.poll_next_unpin(cx) {}
			next.as_mut().poll(cx)
		});
		match next.await {
			Ok(Some(group)) => reading.push(receive(group, answer, epoch)),
			Ok(None) => break Ok(()),
			Err(err) => break Err(err),
		}
	};
	// Nobody takes what an update would add now.
	*control.lock().unwrap() = None;
	while reading.next().await.is_some() {}
	end
}

/// Read a group to its end.
async fn receive(mut group: group::Consumer, answer: &Mutex<Answer>, epoch: kio::clock::Instant) {
	let at = {
		let mut answer = answer.lock().unwrap();
		answer.groups.push(Delivered {
			start: group.start,
			at: kio::clock::now().saturating_duration_since(epoch),
			from: group.index(),
			frames: Vec::new(),
			end: None,
		});
		answer.groups.len() - 1
	};
	let end = loop {
		match group.read_frame().await {
			Ok(Some(frame)) => {
				let sample = (frame.timestamp.value(), describe(&frame.payload));
				answer.lock().unwrap().groups[at].frames.push(sample);
			}
			Ok(None) => break Closed::Clean(group.end()),
			Err(err) => break Closed::Failed(format!("{err:?}")),
		}
	};
	answer.lock().unwrap().groups[at].end = Some(end);
}
