#![cfg(feature = "async")]

//! Two independent publishers at one path, and the opt-in standby that moves a follower off one
//! that stops delivering while its session stays up
//! ([moq-dev/moq#11261](https://github.com/moq-dev/moq/issues/11261)).
//!
//! `A` and `B` each announce `live` under an identity of their own, `A` priced to win, and keep
//! their sessions up throughout: a stalled encoder or a frozen input stops the frames, not the
//! announcement. With standbys on ([`origin::Config::standby`]), a node whose reader follows
//! `live` watches `B` with a metadata subscription on each track it reads, and once `A` shows no
//! progress for the reader's budget while `B` advances, demotes `A` there: its follower moves to
//! `B` as it would to any other winner. With them off, it sits on `A` for good.

use super::claim_jobs::Worker;
use super::route_change::{link, priced_link, settle, timed};
use crate::WithMax as _;
use crate::support::LazyGroup;
use crate::support::harness::{MockConnectOptions, connect_mock};

use std::num::NonZeroU64;
use std::time::Duration;

use futures_channel::mpsc;
use moq_net::clock::Instant;
use moq_net::{Identity, Timestamp, Version, origin, track};

/// Frames per one-second group.
const FRAMES: u64 = 10;
const STEP: Duration = Duration::from_millis(100);

/// The budget of a reader asking no max age.
const BUDGET: Duration = Duration::from_secs(2);

/// The most a move to the live publisher may add past the budget before the follower reads it:
/// the frame interval the budget is judged at, the handover, and the first frame on the new
/// broadcast, over these zero-latency links.
const HANDOVER: Duration = Duration::from_millis(500);

/// How long a test watches for a move that must never come.
const HOLD: Duration = Duration::from_secs(30);

/// Past how long a node keeps serving a broadcast that nothing reads.
const LINGER: Duration = Duration::from_secs(40);

fn lite07() -> Version {
	"moq-lite-07".parse().unwrap()
}

/// A node keeping standbys when `standby`, forwarding what it learns.
fn relay(hop: u64, standby: bool) -> origin::Producer {
	let mut config = origin::Config::new(NonZeroU64::new(hop).unwrap());
	config.proxy = true;
	config.standby = standby;
	let (producer, driver) = origin::Producer::new(config);
	crate::support::harness::spawn(driver);
	producer
}

/// A track a publisher writes, one group a second.
struct Feed {
	track: track::Producer,
	group: Option<LazyGroup>,
	written: u64,
}

impl Feed {
	fn new(route: &origin::Route, name: &str) -> Self {
		let track = route.broadcast().create_track(name, timed()).unwrap();
		Self {
			track,
			group: None,
			written: 0,
		}
	}

	/// Write the next frame, signed by `publisher`, opening a group every [`FRAMES`].
	fn write(&mut self, publisher: &str) {
		if self.written.is_multiple_of(FRAMES)
			&& let Some(group) = self.group.take()
		{
			group.finish().unwrap();
		}
		let group = self.group.get_or_insert_with(|| LazyGroup::append(&self.track));
		let timestamp = Timestamp::from_millis(self.written * STEP.as_millis() as u64).unwrap();
		let payload = format!("{publisher}:{}", self.written);
		group.write_frame(timestamp, payload.into_bytes()).unwrap();
		self.written += 1;
	}
}

/// One publisher of `live`, under an identity of its own, writing `video` and `audio`.
struct Publisher {
	name: &'static str,
	identity: Identity,
	origin: origin::Producer,
	route: Option<origin::Route>,
	video: Feed,
	audio: Feed,
	/// A track it never writes, such as a catalog that has not changed.
	_quiet: track::Producer,
	/// Whether its video froze while its audio carries on.
	frozen: bool,
}

impl Publisher {
	/// A publisher at a node of its own.
	fn new(name: &'static str, hop: u64) -> Self {
		Self::at(name, &relay(hop, false), 0)
	}

	/// A publisher at `origin`, priced at `cost` there.
	fn at(name: &'static str, origin: &origin::Producer, cost: u64) -> Self {
		Self::of(name, origin, cost, Identity::random(), 0)
	}

	/// [`Self::at`], under `identity` at `epoch`: a restart of a publisher, or another route of it.
	fn of(name: &'static str, origin: &origin::Producer, cost: u64, identity: Identity, epoch: u64) -> Self {
		let options = (origin::RouteOptions::hidden().with_cost(cost)).with_identity(identity.clone(), epoch);
		let route = origin.route("live", options).unwrap();
		let (video, audio) = (Feed::new(&route, "video"), Feed::new(&route, "audio"));
		let quiet = route.broadcast().create_track("quiet", timed()).unwrap();
		route.announce().unwrap();
		Self {
			name,
			identity,
			origin: origin.clone(),
			route: Some(route),
			video,
			audio,
			_quiet: quiet,
			frozen: false,
		}
	}

	/// Write the next frame of each track, but the video while it is frozen.
	fn write(&mut self) {
		if !self.frozen {
			self.video.write(self.name);
		}
		self.audio.write(self.name);
	}

	/// Withdraw `live`, as a publisher that ends its broadcast does.
	fn withdraw(&mut self) {
		self.route = None;
	}

	/// Whether anything asks for its video, a metadata subscription included.
	fn asked(&self) -> bool {
		self.video.track.demand().wanted()
	}
}

/// What a follower of `live` saw.
#[derive(Debug, PartialEq, Eq)]
enum Seen {
	/// A broadcast handed out.
	Handed,
	/// A frame of the broadcast handed out last, by the publisher that wrote it.
	Frame(&'static str),
	/// The path went offline.
	Offline,
}

/// What a follower reads of each broadcast it is handed.
#[derive(Clone, Copy)]
enum Reads {
	/// The payload of these tracks, under a max age when given.
	Payload(&'static [&'static str], Option<Duration>),
	/// The metadata of `video` alone.
	Meta,
	/// Nothing: it holds the broadcast.
	Nothing,
}

impl Reads {
	async fn read(self, broadcast: moq_net::broadcast::Consumer, tx: mpsc::UnboundedSender<(Instant, Seen)>) {
		match self {
			Self::Payload(tracks, max) => {
				let reads = tracks
					.iter()
					.map(|name| read_payload(&broadcast, name, max, tx.clone()));
				futures_util::future::join_all(reads).await;
			}
			Self::Meta => {
				let meta = broadcast.meta("video").unwrap();
				let Ok(mut sub) = meta.subscribe(None).await else {
					return;
				};
				while let Ok(Some(_group)) = sub.recv_group().await {}
			}
			Self::Nothing => {}
		}
		// Hold the broadcast until the next is handed out.
		std::future::pending::<()>().await;
	}
}

/// Read `name` from `broadcast`, sending who wrote each frame.
async fn read_payload(
	broadcast: &moq_net::broadcast::Consumer,
	name: &str,
	max: Option<Duration>,
	tx: mpsc::UnboundedSender<(Instant, Seen)>,
) {
	let track = broadcast.track(name).unwrap();
	// Under a max age, a group a stalled route left open is given up once stale rather than
	// read to its end before the next.
	let prefs = match max {
		Some(max) => track::Subscription::default().with_max(max),
		None => track::Subscription::default(),
	};
	let Ok(mut sub) = track.subscribe(prefs).await else {
		return;
	};
	while let Ok(Some(mut group)) = sub.recv_group().await {
		while let Ok(Some(frame)) = group.read_frame().await {
			let payload = String::from_utf8(frame.payload.to_vec()).unwrap();
			let name = match payload.split_once(':').unwrap().0 {
				"A" => "A",
				"B" => "B",
				"C" => "C",
				other => panic!("a frame from {other}"),
			};
			if tx.unbounded_send((kio::clock::now(), Seen::Frame(name))).is_err() {
				return;
			}
		}
	}
}

/// Follows `live` at a node, reading what [`Reads`] says of each broadcast it hands out and
/// nothing of the one before.
struct Follower {
	rx: mpsc::UnboundedReceiver<(Instant, Seen)>,
	task: kio::clock::sim::JoinHandle<()>,
	/// What it saw so far, with when.
	seen: Vec<(Instant, Seen)>,
}

impl Follower {
	/// A follower reading `video` under the [`BUDGET`].
	fn new(node: &origin::Producer) -> Self {
		Self::reading(node, Reads::Payload(&["video"], Some(BUDGET)))
	}

	fn reading(node: &origin::Producer, reads: Reads) -> Self {
		Self::of(node.consume(), reads)
	}

	/// A follower through `consumer`, reading what `reads` says.
	fn of(consumer: origin::Consumer, reads: Reads) -> Self {
		let (tx, rx) = mpsc::unbounded();
		let mut following = consumer.follow("live", None).unwrap();
		let task = kio::clock::sim::spawn(async move {
			let mut reading = Reading(None);
			loop {
				let handed = following.available().await;
				if let Some(reading) = reading.0.take() {
					reading.abort();
				}
				let broadcast = match handed {
					Ok(Some(broadcast)) => broadcast,
					Ok(None) => {
						let _ = tx.unbounded_send((kio::clock::now(), Seen::Offline));
						continue;
					}
					Err(_) => return,
				};
				let _ = tx.unbounded_send((kio::clock::now(), Seen::Handed));
				reading.0 = Some(kio::clock::sim::spawn(reads.read(broadcast, tx.clone())));
			}
		});
		Self {
			rx,
			task,
			seen: Vec::new(),
		}
	}

	fn drain(&mut self) {
		while let Ok(seen) = self.rx.try_recv() {
			self.seen.push(seen);
		}
	}

	/// Who wrote the frames of each broadcast handed out since `since`, in order, each once, with
	/// when the follower read the first frame of it.
	fn read_since(&mut self, since: Instant) -> Vec<(&'static str, Instant)> {
		self.drain();
		let mut read: Vec<(&'static str, Instant)> = Vec::new();
		for (at, seen) in &self.seen {
			if let Seen::Frame(name) = seen
				&& *at >= since
				&& read.last().is_none_or(|(last, _)| last != name)
			{
				read.push((name, *at));
			}
		}
		read
	}

	/// How many broadcasts were handed out, and whether the path ever went offline.
	fn handed(&mut self) -> (usize, bool) {
		self.drain();
		let handed = self.seen.iter().filter(|(_, seen)| *seen == Seen::Handed).count();
		(handed, self.seen.iter().any(|(_, seen)| *seen == Seen::Offline))
	}
}

/// The read of the broadcast handed out last, which ends with the follower.
struct Reading(Option<kio::clock::sim::JoinHandle<()>>);

impl Drop for Reading {
	fn drop(&mut self) {
		if let Some(reading) = self.0.take() {
			reading.abort();
		}
	}
}

impl Drop for Follower {
	fn drop(&mut self) {
		self.task.abort();
	}
}

/// Run for `span`, each publisher in `writing` writing a frame every [`STEP`].
async fn run(span: Duration, writing: &mut [&mut Publisher]) {
	for _ in 0..span.as_millis() / STEP.as_millis() {
		for publisher in writing.iter_mut() {
			publisher.write();
		}
		kio::clock::sleep(STEP).await;
	}
}

/// `A` and `B` reach the node `E` directly, `A` priced to win, and `E` follows `live`.
struct Direct {
	a: Publisher,
	b: Publisher,
	_e: origin::Producer,
	follower: Follower,
	_links: Vec<crate::support::harness::MockPair>,
}

impl Direct {
	async fn new(standby: bool) -> Self {
		Self::with(standby, Reads::Payload(&["video"], Some(BUDGET))).await
	}

	/// [`Self::new`], its follower reading what `reads` says.
	async fn with(standby: bool, reads: Reads) -> Self {
		let mut a = Publisher::new("A", 1);
		let mut b = Publisher::new("B", 2);
		let e = relay(5, standby);
		let links = vec![
			priced_link(lite07(), &a.origin, &e, Some(1)).await,
			priced_link(lite07(), &b.origin, &e, Some(100)).await,
		];
		settle().await;
		let follower = Follower::reading(&e, reads);
		run(Duration::from_secs(3), &mut [&mut a, &mut b]).await;
		let mut direct = Self {
			a,
			b,
			_e: e,
			follower,
			_links: links,
		};
		if let Reads::Payload(..) = reads {
			assert_eq!(
				direct.follower.read_since(Instant::ZERO).first().map(|(name, _)| *name),
				Some("A")
			);
		}
		assert_eq!(direct.follower.handed(), (1, false));
		direct
	}

	/// `A` stops delivering while its session stays up and `B` keeps writing: the follower moves
	/// to `B` a budget after `A`'s last frame, and never goes offline.
	async fn moves(&mut self) {
		let stopped = kio::clock::now();
		run(Duration::from_secs(10), &mut [&mut self.b]).await;
		let read = self.follower.read_since(stopped);
		let names: Vec<&str> = read.iter().map(|(name, _)| *name).collect();
		assert_eq!(names, ["B"], "only B after A stopped");
		// `A` wrote its last frame a frame interval before it stopped.
		let moved = read[0].1.saturating_duration_since(stopped) + STEP;
		assert!(moved <= BUDGET + HANDOVER, "moved {moved:?} after A's last frame");
		assert!(
			moved >= BUDGET,
			"moved {moved:?} after A's last frame, before the budget"
		);
		assert_eq!(self.follower.handed(), (2, false));
	}
}

/// `A` stops delivering while its session stays up and `B` keeps writing: the follower moves
/// to `B` a budget after `A`'s last frame, and never goes offline.
#[kio::test]
async fn a_silent_publisher_yields_to_a_live_one() {
	Direct::new(true).await.moves().await;
}

/// A reader asking no max age moves as well, on the budget of one
/// ([moq-dev/moq#12378](https://github.com/moq-dev/moq/issues/12378) leaves such a reader stuck
/// only when the track moves between routes of one identity).
#[kio::test]
async fn an_unbounded_reader_moves_too() {
	Direct::with(true, Reads::Payload(&["video"], None)).await.moves().await;
}

/// A reader of both tracks stays on `A` while `A`'s audio carries on under a frozen video, since
/// `A` still shows progress, and moves once `A` stops both.
#[kio::test]
async fn a_publisher_delivering_any_read_track_keeps_the_path() {
	let mut direct = Direct::with(true, Reads::Payload(&["video", "audio"], Some(BUDGET))).await;
	direct.a.frozen = true;
	run(HOLD, &mut [&mut direct.a, &mut direct.b]).await;
	assert_eq!(direct.follower.handed(), (1, false), "stayed on A");
	direct.moves().await;
}

/// A follower that reads no payload, only metadata or nothing, never has `E` ask `B` for anything,
/// and stays on `A` however long it goes silent: neither at `E` nor downstream of it, where a
/// metadata reader subscribes `E` for headers alone over a hop that carries the mode, as another
/// relay's standby or rival does. Whether the publishers reach `E` or publish there.
#[kio::test]
async fn a_reader_of_no_payload_asks_nothing_of_the_rival() {
	for local in [false, true] {
		for reads in [Reads::Meta, Reads::Nothing] {
			let (e, d) = (relay(5, true), relay(6, false));
			let (mut a, mut b, mut links) = match local {
				true => (Publisher::at("A", &e, 1), Publisher::at("B", &e, 100), Vec::new()),
				false => {
					let (a, b) = (Publisher::new("A", 1), Publisher::new("B", 2));
					let links = vec![
						priced_link(lite07(), &a.origin, &e, Some(1)).await,
						priced_link(lite07(), &b.origin, &e, Some(100)).await,
					];
					(a, b, links)
				}
			};
			links.push(link(lite07(), &e, &d).await);
			settle().await;
			let mut followers = [Follower::reading(&e, reads), Follower::reading(&d, reads)];
			run(Duration::from_secs(5), &mut [&mut a, &mut b]).await;
			assert!(!b.asked(), "asked B while A delivers, local: {local}");
			run(HOLD, &mut [&mut b]).await;
			assert!(!b.asked(), "asked B once A went silent, local: {local}");
			for follower in &mut followers {
				assert_eq!(follower.handed(), (1, false), "local: {local}");
			}
		}
	}
}

/// The node asks `B` for its headers only while a reader reads the payload of `A`, and lets go
/// once none does, the broadcast still held.
#[kio::test]
async fn the_rival_is_asked_only_while_a_reader_reads_the_payload() {
	let mut a = Publisher::new("A", 1);
	let mut b = Publisher::new("B", 2);
	let e = relay(5, true);
	let _links = [
		priced_link(lite07(), &a.origin, &e, Some(1)).await,
		priced_link(lite07(), &b.origin, &e, Some(100)).await,
	];
	settle().await;
	let mut following = e.consume().follow("live", None).unwrap();
	let broadcast = following.available().await.unwrap().unwrap();
	let (tx, mut rx) = mpsc::unbounded();
	let reader = kio::clock::sim::spawn(async move {
		read_payload(&broadcast, "video", Some(BUDGET), tx).await;
		std::future::pending::<()>().await;
	});
	run(Duration::from_secs(3), &mut [&mut a, &mut b]).await;
	assert_eq!(rx.try_recv().map(|(_, seen)| seen).ok(), Some(Seen::Frame("A")));
	assert!(b.asked(), "watches B while reading A");
	reader.abort();
	run(Duration::from_secs(3), &mut [&mut a, &mut b]).await;
	assert!(!b.asked(), "still asks B once nothing reads A");
	drop(following);
}

/// With standbys off, a silent publisher keeps the path for as long as its session stays up.
#[kio::test]
async fn without_standbys_a_silent_publisher_keeps_the_path() {
	let mut direct = Direct::new(false).await;
	let stopped = kio::clock::now();
	run(HOLD, &mut [&mut direct.b]).await;
	assert_eq!(direct.follower.read_since(stopped), []);
	assert_eq!(direct.follower.handed(), (1, false));
}

/// `A` reaches `E` over two relays, `M1` and `M2`, `M1` priced to win, and `B` directly, priced
/// above both: `E` keeps a standby for `A` on `M2` as well as watching `B`.
struct Mirrored {
	a: Publisher,
	b: Publisher,
	/// `M1`'s session to `E`.
	m1_e: crate::support::harness::MockPair,
	follower: Follower,
	_nodes: [origin::Producer; 3],
	_links: Vec<crate::support::harness::MockPair>,
}

impl Mirrored {
	async fn new() -> Self {
		let mut a = Publisher::new("A", 1);
		let mut b = Publisher::new("B", 2);
		let (m1, m2, e) = (relay(3, false), relay(4, false), relay(5, true));
		let links = vec![
			link(lite07(), &a.origin, &m1).await,
			link(lite07(), &a.origin, &m2).await,
			priced_link(lite07(), &m2, &e, Some(50)).await,
			priced_link(lite07(), &b.origin, &e, Some(100)).await,
		];
		let m1_e = priced_link(lite07(), &m1, &e, Some(1)).await;
		settle().await;
		let mut follower = Follower::new(&e);
		run(Duration::from_secs(3), &mut [&mut a, &mut b]).await;
		assert_eq!(
			follower.read_since(Instant::ZERO).first().map(|(name, _)| *name),
			Some("A")
		);
		Self {
			a,
			b,
			m1_e,
			follower,
			_nodes: [m1, m2, e],
			_links: links,
		}
	}
}

/// Both publishers going quiet is no evidence, however long `A`'s own standby keeps checking: the
/// follower stays where it is, and reads `A` again once `A` resumes.
#[kio::test]
async fn both_quiet_stays_put() {
	let mut mirrored = Mirrored::new().await;
	run(HOLD, &mut []).await;
	assert_eq!(mirrored.follower.handed(), (1, false));
	let resumed = kio::clock::now();
	run(Duration::from_secs(2), &mut [&mut mirrored.a]).await;
	let read = mirrored.follower.read_since(resumed);
	assert_eq!(read.first().map(|(name, _)| *name), Some("A"));
}

/// A publisher demoted for a live one never takes the path back while the live one delivers,
/// even once it delivers again. It takes the path back once the live one goes silent in turn,
/// and when the live one withdraws.
#[kio::test]
async fn a_demoted_publisher_returns_only_once_its_rival_fails() {
	let mut direct = Direct::new(true).await;
	run(Duration::from_secs(5), &mut [&mut direct.b]).await;
	assert_eq!(direct.follower.handed(), (2, false), "moved to B");

	// `A` delivers again alongside `B`: no flap back.
	let resumed = kio::clock::now();
	run(HOLD, &mut [&mut direct.a, &mut direct.b]).await;
	let names: Vec<&str> = (direct.follower.read_since(resumed).iter())
		.map(|(name, _)| *name)
		.collect();
	assert_eq!(names, ["B"], "A never took the path back while B delivered");
	assert_eq!(direct.follower.handed(), (2, false));

	// `B` goes silent while `A` delivers: back to `A`.
	let stopped = kio::clock::now();
	run(Duration::from_secs(10), &mut [&mut direct.a]).await;
	let read = direct.follower.read_since(stopped);
	let names: Vec<&str> = read.iter().map(|(name, _)| *name).collect();
	assert_eq!(names, ["A"], "back to A once B went silent");
	let moved = read[0].1.saturating_duration_since(stopped);
	assert!(moved <= BUDGET + HANDOVER, "moved {moved:?} after B stopped");
	assert_eq!(direct.follower.handed(), (3, false));
}

/// A demoted publisher serves again as soon as the publisher it was demoted for withdraws.
#[kio::test]
async fn a_demoted_publisher_returns_once_its_rival_withdraws() {
	let mut direct = Direct::new(true).await;
	run(Duration::from_secs(5), &mut [&mut direct.b]).await;
	assert_eq!(direct.follower.handed(), (2, false), "moved to B");
	direct.b.withdraw();
	settle().await;
	let withdrawn = kio::clock::now();
	run(Duration::from_secs(2), &mut [&mut direct.a]).await;
	let names: Vec<&str> = (direct.follower.read_since(withdrawn).iter())
		.map(|(name, _)| *name)
		.collect();
	assert_eq!(names, ["A"]);
	assert_eq!(direct.follower.handed(), (3, false));
}

/// `M1` stops delivering `A`'s payload to `E` while `A` keeps writing and every session stays up:
/// `E`'s standby moves the track to `M2`, `A`'s own other route, and the follower never leaves
/// `A` for `B`.
#[kio::test]
async fn a_publishers_own_route_recovers_first() {
	let mut mirrored = Mirrored::new().await;
	mirrored.m1_e.server_transport.withhold_unis();
	let stalled = kio::clock::now();
	run(HOLD, &mut [&mut mirrored.a, &mut mirrored.b]).await;
	let read = mirrored.follower.read_since(stalled);
	let names: Vec<&str> = read.iter().map(|(name, _)| *name).collect();
	assert_eq!(names, ["A"], "the track moved to M2 and stayed on A");
	assert_eq!(mirrored.follower.handed(), (1, false), "never handed out B");
}

/// `A` and `B` each reach `E` over a relay of their own, which keep no standbys: `E`, which does,
/// moves its follower to `B` once `A` goes silent.
#[kio::test]
async fn a_follower_two_hops_away_moves() {
	let mut a = Publisher::new("A", 1);
	let mut b = Publisher::new("B", 2);
	let (r1, r2, e) = (relay(3, false), relay(4, false), relay(5, true));
	let links = [
		link(lite07(), &a.origin, &r1).await,
		link(lite07(), &b.origin, &r2).await,
		priced_link(lite07(), &r1, &e, Some(1)).await,
		priced_link(lite07(), &r2, &e, Some(100)).await,
	];
	settle().await;
	let mut follower = Follower::new(&e);
	run(Duration::from_secs(3), &mut [&mut a, &mut b]).await;
	assert_eq!(
		follower.read_since(Instant::ZERO).first().map(|(name, _)| *name),
		Some("A")
	);

	let stopped = kio::clock::now();
	run(Duration::from_secs(10), &mut [&mut b]).await;
	let read = follower.read_since(stopped);
	let names: Vec<&str> = read.iter().map(|(name, _)| *name).collect();
	assert_eq!(names, ["B"]);
	let moved = read[0].1.saturating_duration_since(stopped);
	assert!(moved <= BUDGET + HANDOVER, "moved {moved:?} after A stopped");
	assert_eq!(follower.handed(), (2, false));
	drop(links);
}

/// A relay keeping standbys, `R`, demotes a silent `A` for what it serves on its own: a lite-06
/// reader, which sees one winner per path, moves to `B`. A lite-07 reader keeping none still sees
/// every claim as `R` forwards it, unchanged, so it reads `A` until it opts in itself.
#[kio::test]
async fn a_relay_moves_its_legacy_readers_and_forwards_every_claim() {
	let lite06: Version = "moq-lite-06".parse().unwrap();
	let mut a = Publisher::new("A", 1);
	let mut b = Publisher::new("B", 2);
	let (r, legacy, current) = (relay(3, true), relay(6, false), relay(7, false));
	let links = [
		priced_link(lite07(), &a.origin, &r, Some(1)).await,
		priced_link(lite07(), &b.origin, &r, Some(100)).await,
		link(lite06, &r, &legacy).await,
		link(lite07(), &r, &current).await,
	];
	settle().await;
	let mut legacy_follower = Follower::new(&legacy);
	let mut current_follower = Follower::new(&current);
	run(Duration::from_secs(3), &mut [&mut a, &mut b]).await;
	for follower in [&mut legacy_follower, &mut current_follower] {
		assert_eq!(
			follower.read_since(Instant::ZERO).first().map(|(name, _)| *name),
			Some("A")
		);
	}

	let stopped = kio::clock::now();
	run(Duration::from_secs(10), &mut [&mut b]).await;
	let read = legacy_follower.read_since(stopped);
	let names: Vec<&str> = read.iter().map(|(name, _)| *name).collect();
	assert_eq!(names, ["B"], "the lite-06 reader moved with R");
	let moved = read[0].1.saturating_duration_since(stopped);
	assert!(moved <= BUDGET + HANDOVER, "moved {moved:?} after A stopped");
	assert_eq!(
		current_follower.read_since(stopped),
		[],
		"the lite-07 reader keeps no standby"
	);
	assert_eq!(current_follower.handed(), (1, false));
	drop(links);
}

/// `A` goes silent and so does `B`, the rival it ranks first, while `C` keeps writing: the probe
/// of `B` shows progress on neither side, so after its patience it moves on to `C`, and the
/// follower moves to `C`, never to `B`.
#[kio::test]
async fn a_quiet_rival_passes_the_probe_on() {
	let mut a = Publisher::new("A", 1);
	let mut b = Publisher::new("B", 2);
	let mut c = Publisher::new("C", 3);
	let e = relay(5, true);
	let links = [
		priced_link(lite07(), &a.origin, &e, Some(1)).await,
		priced_link(lite07(), &b.origin, &e, Some(50)).await,
		priced_link(lite07(), &c.origin, &e, Some(100)).await,
	];
	settle().await;
	let mut follower = Follower::new(&e);
	run(Duration::from_secs(3), &mut [&mut a, &mut b, &mut c]).await;
	assert_eq!(
		follower.read_since(Instant::ZERO).first().map(|(name, _)| *name),
		Some("A")
	);

	let stopped = kio::clock::now();
	run(Duration::from_secs(15), &mut [&mut c]).await;
	let read = follower.read_since(stopped);
	let names: Vec<&str> = read.iter().map(|(name, _)| *name).collect();
	assert_eq!(names, ["C"], "moved to C, never B");
	// The probe of `B` waits a budget, and that of `C` another before its verdict.
	let moved = read[0].1.saturating_duration_since(stopped);
	assert!(moved <= 2 * BUDGET + HANDOVER, "moved {moved:?} after A stopped");
	assert_eq!(follower.handed(), (2, false));
	drop(links);
}

/// The rival in turn keeps its turn while an identity ranked above it comes and goes at the path:
/// a route change elsewhere costs the judge a lookup of its rival, never a fresh pick.
#[kio::test]
async fn a_rival_keeps_its_turn_while_others_come_and_go() {
	let e = relay(5, true);
	let mut a = Publisher::at("A", &e, 1);
	let mut b = Publisher::at("B", &e, 50);
	let mut follower = Follower::new(&e);
	run(Duration::from_secs(1), &mut [&mut a, &mut b]).await;
	assert!(b.asked(), "B is the rival");
	for round in 0..5 {
		let mut c = Publisher::at("C", &e, 10);
		run(2 * STEP, &mut [&mut a, &mut b, &mut c]).await;
		assert!(!c.asked(), "C took B's turn in round {round}");
		assert!(b.asked(), "B lost its turn in round {round}");
		c.withdraw();
		run(2 * STEP, &mut [&mut a, &mut b]).await;
		assert!(b.asked(), "B lost its turn in round {round}");
	}
	let names: Vec<&str> = (follower.read_since(Instant::ZERO).iter())
		.map(|(name, _)| *name)
		.collect();
	assert_eq!(names, ["A"]);
}

/// While `A` is silent and `B`, the first rival, has had a quiet turn, a fresh quiet identity ranked
/// below `B` announces every second, the one before it leaving: each pass ranks only the identities
/// there when it began, so `B`, delivering again, gets its next turn and the follower moves to it.
#[kio::test]
async fn fresh_identities_never_hold_a_recovered_rival_off() {
	let e = relay(5, true);
	let mut a = Publisher::at("A", &e, 1);
	let mut b = Publisher::at("B", &e, 50);
	let mut follower = Follower::new(&e);
	run(Duration::from_secs(1), &mut [&mut a, &mut b]).await;
	// Every fresh identity leaves within a second, before its turn can end: only a pass ending
	// brings `B` back.
	let mut fresh = Publisher::at("C", &e, 100);
	let mut resumed = None;
	for second in 0..30 {
		// `B` resumes once its quiet turn surely ended.
		if second < 8 {
			run(Duration::from_secs(1), &mut []).await;
		} else {
			resumed.get_or_insert_with(kio::clock::now);
			run(Duration::from_secs(1), &mut [&mut b]).await;
		}
		let next = Publisher::at("C", &e, 100);
		fresh.withdraw();
		fresh = next;
	}
	let since = resumed.unwrap();
	let names: Vec<&str> = (follower.read_since(since).iter()).map(|(name, _)| *name).collect();
	assert_eq!(names, ["B"], "moved to B");
	drop(fresh);
}

/// `B` restarts at a newer epoch on another route while its stalled old route stays announced, as
/// a relay that has not noticed yet keeps it, early in a long turn the quiet backed off to: the
/// judge probes the restart at once, and the follower moves to it within a few budgets.
#[kio::test]
async fn a_rivals_restart_is_probed_while_its_old_route_stays() {
	let e = relay(5, true);
	let b_identity: Identity = "01900000-0000-7000-8000-00000000000b".parse().unwrap();
	let mut a = Publisher::at("A", &e, 1);
	let _stalled = Publisher::of("B", &e, 50, b_identity.clone(), 0);
	let mut follower = Follower::new(&e);
	run(Duration::from_secs(1), &mut [&mut a]).await;
	// Turns of 2, 4, 8 and then 16 s: the restart lands early in the last.
	run(Duration::from_secs(16), &mut []).await;
	assert_eq!(follower.handed(), (1, false), "no verdict against a quiet rival");
	let mut restarted = Publisher::of("B", &e, 100, b_identity, 1);
	let announced = kio::clock::now();
	run(Duration::from_secs(10), &mut [&mut restarted]).await;
	let names: Vec<&str> = (follower.read_since(announced).iter()).map(|(name, _)| *name).collect();
	assert_eq!(names, ["B"], "moved to the restarted B");
}

/// `A` goes silent while `B` delivers through a steady route, and a second link to the same `B`
/// broadcast, at the same epoch and priced to rank first, comes and goes every second, as a
/// flapping link would: the judge keeps watching the steady route, so its window runs, and the
/// follower moves to `B`.
#[kio::test]
async fn a_rival_route_flapping_beside_a_steady_one_keeps_the_probe() {
	let e = relay(5, true);
	let mut a = Publisher::at("A", &e, 1);
	let mut b = Publisher::new("B", 2);
	let _steady = priced_link(lite07(), &b.origin, &e, Some(50)).await;
	settle().await;
	let mut follower = Follower::new(&e);
	run(Duration::from_secs(1), &mut [&mut a, &mut b]).await;
	let stopped = kio::clock::now();
	let mut flapping = None;
	for _ in 0..10 {
		flapping = match flapping {
			None => Some(priced_link(lite07(), &b.origin, &e, Some(10)).await),
			Some(_) => None,
		};
		run(Duration::from_secs(1), &mut [&mut b]).await;
	}
	let names: Vec<&str> = (follower.read_since(stopped).iter()).map(|(name, _)| *name).collect();
	assert_eq!(names, ["B"], "moved to B");
}

/// A route of `publisher`'s broadcast to `e` through a relay of its own at `hop`, priced `cost`,
/// until dropped.
async fn via(
	publisher: &Publisher,
	hop: u64,
	e: &origin::Producer,
	cost: u64,
) -> (origin::Producer, [crate::support::harness::MockPair; 2]) {
	let m = relay(hop, false);
	let links = [
		link(lite07(), &publisher.origin, &m).await,
		priced_link(lite07(), &m, e, Some(cost)).await,
	];
	(m, links)
}

/// `A` goes silent, `B` stays quiet, and `C` delivers, ranked behind `B`. The route the judge watches
/// `B` through is replaced every second by an overlapping one ranked above it: each loss ends `B`'s
/// turn, so `C` gets its own and the follower moves to it.
#[kio::test]
async fn a_rival_rerouting_endlessly_passes_its_turn_on() {
	let e = relay(5, true);
	let mut a = Publisher::at("A", &e, 1);
	let b = Publisher::new("B", 2);
	let mut c = Publisher::new("C", 3);
	let _c = priced_link(lite07(), &c.origin, &e, Some(100)).await;
	let mut route = via(&b, 10, &e, 60).await;
	settle().await;
	let mut follower = Follower::new(&e);
	run(Duration::from_secs(1), &mut [&mut a, &mut c]).await;
	let stopped = kio::clock::now();
	for hop in 11..31 {
		// The replacement lands before the route it replaces leaves.
		let next = via(&b, hop, &e, 70 - hop).await;
		route = next;
		run(Duration::from_secs(1), &mut [&mut c]).await;
	}
	let names: Vec<&str> = (follower.read_since(stopped).iter()).map(|(name, _)| *name).collect();
	assert_eq!(names, ["C"], "moved to C");
	drop(route);
}

/// `A` goes silent while `B` delivers. A route of `A`'s comes every second and leaves two seconds
/// later, before a sweep could examine it a full budget: the sweep examines only the routes there
/// when it began, so it ends, and the follower moves to `B`.
#[kio::test]
async fn alternate_route_churn_never_holds_a_sweep_up() {
	let mut a = Publisher::new("A", 1);
	let mut b = Publisher::new("B", 2);
	let e = relay(5, true);
	let _links = [
		priced_link(lite07(), &a.origin, &e, Some(1)).await,
		priced_link(lite07(), &b.origin, &e, Some(100)).await,
	];
	let mut alternates = std::collections::VecDeque::from([via(&a, 10, &e, 60).await]);
	settle().await;
	let mut follower = Follower::new(&e);
	run(Duration::from_secs(1), &mut [&mut a, &mut b]).await;
	let stopped = kio::clock::now();
	for hop in 11..31 {
		alternates.push_back(via(&a, hop, &e, 50 + hop).await);
		if alternates.len() > 2 {
			alternates.pop_front();
		}
		run(Duration::from_secs(1), &mut [&mut b]).await;
	}
	let names: Vec<&str> = (follower.read_since(stopped).iter()).map(|(name, _)| *name).collect();
	assert_eq!(names, ["B"], "moved to B");
}

/// A publisher demoted at the node it publishes to serves there again once it withdraws and
/// announces anew, as any announcement does.
#[kio::test]
async fn a_demoted_publisher_that_announces_again_serves_again() {
	let e = relay(5, true);
	let mut a = Publisher::at("A", &e, 0);
	let mut b = Publisher::new("B", 2);
	let _link = priced_link(lite07(), &b.origin, &e, Some(100)).await;
	settle().await;
	let mut follower = Follower::new(&e);
	run(Duration::from_secs(3), &mut [&mut a, &mut b]).await;
	assert_eq!(
		follower.read_since(Instant::ZERO).first().map(|(name, _)| *name),
		Some("A")
	);
	run(Duration::from_secs(5), &mut [&mut b]).await;
	assert_eq!(follower.handed(), (2, false), "moved to B");

	let route = a.route.as_ref().unwrap();
	route.withdraw();
	settle().await;
	route.announce().unwrap();
	let announced = kio::clock::now();
	// The announcement wakes the follower. Let it switch before B can publish another
	// frame at the same instant, and require the handover itself to take no time.
	let handed = futures_util::StreamExt::next(&mut follower.rx).await.unwrap();
	assert_eq!(handed, (announced, Seen::Handed));
	follower.seen.push(handed);
	run(Duration::from_secs(2), &mut [&mut a, &mut b]).await;
	let names: Vec<&str> = (follower.read_since(announced).iter()).map(|(name, _)| *name).collect();
	assert_eq!(names, ["A"], "A serves again");
	assert_eq!(follower.handed(), (3, false));
}

/// A rival reached over moq-lite-06, under an identity the node minted for it, is never probed:
/// that hop would fetch the payload a probe asks only the headers of. The follower stays on `A`.
#[kio::test]
async fn a_rival_over_an_older_hop_is_never_probed() {
	let lite06: Version = "moq-lite-06".parse().unwrap();
	let mut a = Publisher::new("A", 1);
	let mut b = Publisher::new("B", 2);
	let e = relay(5, true);
	let _links = [
		priced_link(lite07(), &a.origin, &e, Some(1)).await,
		priced_link(lite06, &b.origin, &e, Some(100)).await,
	];
	settle().await;
	let mut follower = Follower::new(&e);
	run(Duration::from_secs(3), &mut [&mut a, &mut b]).await;
	assert_eq!(
		follower.read_since(Instant::ZERO).first().map(|(name, _)| *name),
		Some("A")
	);
	let stopped = kio::clock::now();
	run(HOLD, &mut [&mut b]).await;
	assert_eq!(follower.read_since(stopped), []);
	assert_eq!(follower.handed(), (1, false));
	assert!(!b.asked(), "asked B");
}

/// A rival reached over moq-lite-06 by a relay that forwards it to `E` over moq-lite-07, under the
/// identity that relay minted for it, is never probed either: the older hop would still fetch the
/// payload a probe asks only the headers of. The follower stays on `A`.
#[kio::test]
async fn a_rival_minted_on_an_older_hop_is_never_probed() {
	let lite06: Version = "moq-lite-06".parse().unwrap();
	let mut a = Publisher::new("A", 1);
	let mut b = Publisher::new("B", 2);
	let (r, e) = (relay(3, false), relay(5, true));
	let _links = [
		priced_link(lite07(), &a.origin, &e, Some(1)).await,
		link(lite06, &b.origin, &r).await,
		priced_link(lite07(), &r, &e, Some(100)).await,
	];
	settle().await;
	let mut follower = Follower::new(&e);
	run(Duration::from_secs(3), &mut [&mut a, &mut b]).await;
	assert_eq!(
		follower.read_since(Instant::ZERO).first().map(|(name, _)| *name),
		Some("A")
	);
	let stopped = kio::clock::now();
	run(HOLD, &mut [&mut b]).await;
	assert_eq!(follower.read_since(stopped), []);
	assert_eq!(follower.handed(), (1, false));
	assert!(!b.asked(), "asked B");
}

/// `B` reaches `E` over `R1`, priced to win, and `R2`: `R1` goes away while the probe of `B`
/// waits on it, or once it answered. The probe starts over through `R2`, and the follower still
/// moves to `B`.
#[kio::test]
async fn a_rerouted_rival_is_probed_afresh() {
	for pending in [false, true] {
		let mut a = Publisher::new("A", 1);
		let mut b = Publisher::new("B", 2);
		let (r1, r2, e) = (relay(3, false), relay(4, false), relay(5, true));
		let links = [
			priced_link(lite07(), &a.origin, &e, Some(1)).await,
			link(lite07(), &b.origin, &r1).await,
			link(lite07(), &b.origin, &r2).await,
			priced_link(lite07(), &r2, &e, Some(100)).await,
		];
		let r1_e = priced_link(lite07(), &r1, &e, Some(50)).await;
		settle().await;
		if pending {
			// `R1` answers nothing from here on, the probe's request included.
			r1_e.server_transport.hold_writes();
		}
		let mut follower = Follower::new(&e);
		run(Duration::from_secs(3), &mut [&mut a, &mut b]).await;
		assert_eq!(
			follower.read_since(Instant::ZERO).first().map(|(name, _)| *name),
			Some("A")
		);
		assert_eq!(b.asked(), !pending, "pending: {pending}");

		let stopped = kio::clock::now();
		run(Duration::from_secs(1), &mut [&mut b]).await;
		drop(r1_e);
		let rerouted = kio::clock::now();
		run(Duration::from_secs(10), &mut [&mut b]).await;
		let read = follower.read_since(stopped);
		let names: Vec<&str> = read.iter().map(|(name, _)| *name).collect();
		assert_eq!(names, ["B"], "pending: {pending}");
		let moved = read[0].1.saturating_duration_since(rerouted);
		assert!(
			moved <= BUDGET + HANDOVER,
			"moved {moved:?} after the reroute, pending: {pending}"
		);
		assert_eq!(follower.handed(), (2, false), "pending: {pending}");
		drop(links);
		drop((r1, r2, e));
	}
}

/// A verdict outlasts the readers that reached it: once the follower that moved to `B` leaves and
/// the broadcasts it was handed linger out unread, `A` delivers again, but so does `B`, so the next
/// follower reads `B` at once, as does one behind a lite-06 relay, which sees `E`'s listing.
#[kio::test]
async fn a_verdict_outlasts_its_last_follower() {
	let lite06: Version = "moq-lite-06".parse().unwrap();
	let mut a = Publisher::new("A", 1);
	let mut b = Publisher::new("B", 2);
	let (e, legacy) = (relay(5, true), relay(6, false));
	let _links = [
		priced_link(lite07(), &a.origin, &e, Some(1)).await,
		priced_link(lite07(), &b.origin, &e, Some(100)).await,
		link(lite06, &e, &legacy).await,
	];
	settle().await;
	let mut follower = Follower::new(&e);
	run(Duration::from_secs(3), &mut [&mut a, &mut b]).await;
	run(Duration::from_secs(5), &mut [&mut b]).await;
	assert_eq!(follower.handed(), (2, false), "moved to B");
	assert_eq!(
		follower.read_since(Instant::ZERO).last().map(|(name, _)| *name),
		Some("B")
	);

	drop(follower);
	run(LINGER, &mut [&mut a, &mut b]).await;
	let returned = kio::clock::now();
	let mut follower = Follower::new(&e);
	let mut downstream = Follower::new(&legacy);
	run(Duration::from_secs(2), &mut [&mut a, &mut b]).await;
	for follower in [&mut follower, &mut downstream] {
		let names: Vec<&str> = (follower.read_since(returned).iter()).map(|(name, _)| *name).collect();
		assert_eq!(names, ["B"]);
		assert_eq!(follower.handed(), (1, false));
	}
}

/// `B`, which replaced a silent `A`, also claims every path from above, starting a job when asked.
/// Its route at the path itself leaving ends the verdict, its claim notwithstanding, which answers
/// on demand and proves nothing, so followers return to `A`, delivering again, rather than start
/// a job, and stay there once `B` restarts at the path.
#[kio::test]
async fn a_replacements_route_at_the_path_leaving_ends_the_verdict() {
	let lite06: Version = "moq-lite-06".parse().unwrap();
	let (e, legacy) = (relay(5, true), relay(6, false));
	let mut a = Publisher::at("A", &e, 1);
	let mut b = Publisher::at("B", &e, 100);
	let claim = e
		.claim("", origin::RouteOptions::default().with_identity(b.identity.clone(), 0))
		.unwrap();
	// Asked, the claim starts a job that delivers under `B`'s identity, as a worker pool would.
	let jobs = {
		let (claim, identity) = (claim.clone(), b.identity.clone());
		kio::clock::sim::spawn(async move {
			let mut jobs = Vec::new();
			while let Some(request) = claim.requested().await {
				let options = origin::RouteOptions::hidden().with_identity(identity.clone(), 0);
				let route = request.route(options).unwrap();
				let mut feed = Feed::new(&route, "video");
				route.announce().unwrap();
				jobs.push(kio::clock::sim::spawn(async move {
					let _route = route;
					loop {
						feed.write("B");
						kio::clock::sleep(STEP).await;
					}
				}));
			}
		})
	};
	let _link = link(lite06, &e, &legacy).await;
	settle().await;
	let mut follower = Follower::new(&e);
	run(Duration::from_secs(3), &mut [&mut a, &mut b]).await;
	run(Duration::from_secs(5), &mut [&mut b]).await;
	assert_eq!(follower.handed(), (2, false), "moved to B");

	b.withdraw();
	settle().await;
	let left = kio::clock::now();
	let mut downstream = Follower::new(&legacy);
	run(Duration::from_secs(3), &mut [&mut a]).await;
	for follower in [&mut follower, &mut downstream] {
		let names: Vec<&str> = (follower.read_since(left).iter()).map(|(name, _)| *name).collect();
		assert_eq!(names, ["A"], "A serves again once B's route at the path left");
	}

	// The verdict is gone, so `B` restarting at the path moves nothing.
	let mut returned = Publisher::of("B", &e, 100, b.identity.clone(), 1);
	settle().await;
	let back = kio::clock::now();
	run(Duration::from_secs(3), &mut [&mut a, &mut returned]).await;
	for follower in [&mut follower, &mut downstream] {
		let names: Vec<&str> = (follower.read_since(back).iter()).map(|(name, _)| *name).collect();
		assert_eq!(names, ["A"], "B returning took no verdict back");
	}
	jobs.abort();
}

/// A front nobody reads watches no rival meanwhile: once a reader returns after a long pause, the
/// probe picks up where it left off, at its first patience, neither moved on nor doubled for the
/// time nothing read it. `B` never writes, so the probe of `B` moves on to `C` once `A` goes
/// silent, and the follower moves to `C` a budget after. With nothing from `B` to wake it, the
/// probe looks for `A`'s progress only as its patience runs out, so it may move on as late as two
/// patiences after `A`'s last frame.
#[kio::test]
async fn a_pause_in_reading_moves_no_probe_on() {
	let mut a = Publisher::new("A", 1);
	let b = Publisher::new("B", 2);
	let mut c = Publisher::new("C", 3);
	let e = relay(5, true);
	let _links = [
		priced_link(lite07(), &a.origin, &e, Some(1)).await,
		priced_link(lite07(), &b.origin, &e, Some(50)).await,
		priced_link(lite07(), &c.origin, &e, Some(100)).await,
	];
	settle().await;
	let mut following = e.consume().follow("live", None).unwrap();
	let broadcast = following.available().await.unwrap().unwrap();
	let (tx, mut rx) = mpsc::unbounded();
	let reads = Reads::Payload(&["video"], Some(BUDGET));
	let first = kio::clock::sim::spawn(reads.read(broadcast.clone(), tx.clone()));
	run(Duration::from_secs(3), &mut [&mut a, &mut c]).await;
	first.abort();
	run(2 * HOLD, &mut [&mut a, &mut c]).await;
	let _second = kio::clock::sim::spawn(reads.read(broadcast.clone(), tx.clone()));
	run(Duration::from_secs(1), &mut [&mut a, &mut c]).await;
	assert_eq!(rx.try_recv().map(|(_, seen)| seen).ok(), Some(Seen::Frame("A")));

	let stopped = kio::clock::now();
	let (moved_tx, mut moved_rx) = mpsc::unbounded();
	let _moved = kio::clock::sim::spawn(async move {
		let next = following.available().await.unwrap().unwrap();
		let _ = moved_tx.unbounded_send(kio::clock::now());
		Reads::Payload(&["video"], Some(BUDGET)).read(next, tx).await;
	});
	run(Duration::from_secs(10), &mut [&mut c]).await;
	let moved = moved_rx.try_recv().expect("moved").saturating_duration_since(stopped);
	assert!(
		moved >= 2 * BUDGET - STEP,
		"moved {moved:?} after A stopped, before B's patience and C's budget"
	);
	assert!(moved <= 3 * BUDGET + HANDOVER, "moved {moved:?} after A stopped");
	let mut names: Vec<&str> = Vec::new();
	while let Ok((at, Seen::Frame(name))) = rx.try_recv() {
		if at >= stopped && names.last() != Some(&name) {
			names.push(name);
		}
	}
	assert_eq!(names, ["C"]);
	drop(b);
}

/// Two workers claim a pool, and the one a request for `pool/alice` resolves to publishes the job
/// at that exact path. While a reader reads it, through the winning claim and then the job, the
/// node never asks the other worker's claim for the path as a rival, a tier-mate of the winning
/// claim before the job and shadowed by the job after: asking it would start a duplicate job.
#[kio::test]
async fn a_shadowed_claim_is_never_probed() {
	let (x, y) = (Worker::new(1, "pool", "x"), Worker::new(2, "pool", "y"));
	let e = relay(5, true);
	let _links = [
		priced_link(lite07(), &x.origin, &e, Some(1)).await,
		priced_link(lite07(), &y.origin, &e, Some(100)).await,
	];
	settle().await;
	let mut following = e.consume().follow("pool/alice", None).unwrap();
	let _reader = kio::clock::sim::spawn(async move {
		let mut reading = Reading(None);
		while let Ok(Some(broadcast)) = following.available().await {
			reading.0 = Some(kio::clock::sim::spawn(async move {
				let track = broadcast.track("video").unwrap();
				let Ok(mut sub) = track.subscribe(track::Subscription::default().with_max(BUDGET)).await else {
					return;
				};
				while let Ok(Some(mut group)) = sub.recv_group().await {
					while let Ok(Some(_)) = group.read_frame().await {}
				}
				std::future::pending::<()>().await;
			}));
		}
	});
	kio::clock::sleep(HOLD).await;
	assert_eq!(x.served(), 1, "the job's own worker started it once");
	assert_eq!(y.served(), 0, "asked the other worker's claim for the path");
}

/// `A` reaches `E` over four relays, `M1` priced to win: the links from the first three stall
/// while `A` keeps writing, and only `M4` still delivers. `E`'s standby examines each of `A`'s
/// other routes before `B` may take the path, so the track moves to `M4` and the follower never
/// leaves `A`, though its standby's own patience would reach `M4` only well past the budget.
#[kio::test]
async fn a_healthy_route_behind_stalled_ones_keeps_the_path() {
	let mut a = Publisher::new("A", 1);
	let mut b = Publisher::new("B", 2);
	let relays = [relay(3, false), relay(4, false), relay(6, false), relay(7, false)];
	let e = relay(5, true);
	let mut links = Vec::new();
	for m in &relays {
		links.push(link(lite07(), &a.origin, m).await);
	}
	let mut stalled = Vec::new();
	for (m, cost) in relays.iter().zip([1, 50, 60]) {
		stalled.push(priced_link(lite07(), m, &e, Some(cost)).await);
	}
	links.push(priced_link(lite07(), &relays[3], &e, Some(70)).await);
	links.push(priced_link(lite07(), &b.origin, &e, Some(100)).await);
	settle().await;
	let mut follower = Follower::new(&e);
	run(Duration::from_secs(3), &mut [&mut a, &mut b]).await;
	assert_eq!(
		follower.read_since(Instant::ZERO).first().map(|(name, _)| *name),
		Some("A")
	);

	for link in &stalled {
		link.server_transport.withhold_unis();
	}
	let stalled_at = kio::clock::now();
	run(HOLD, &mut [&mut a, &mut b]).await;
	let names: Vec<&str> = (follower.read_since(stalled_at).iter())
		.map(|(name, _)| *name)
		.collect();
	assert_eq!(names, ["A"], "the track moved to M4 and stayed on A");
	assert_eq!(follower.handed(), (1, false), "never handed out B");
}

/// Two fronts serve `A` at `E`, one for a reader of `E`'s local view and one for an ordinary
/// reader, each reading a track of its own: `A`'s video freezes while its audio carries on.
/// The ordinary reader's audio shows `A`'s progress to the judge both fronts share, so neither
/// moves to `B`; once `A` stops both, both do.
#[kio::test]
async fn fronts_of_one_identity_share_one_verdict() {
	let e = relay(5, true);
	let mut a = Publisher::at("A", &e, 1);
	let mut b = Publisher::at("B", &e, 100);
	settle().await;
	let mut video = Follower::of(e.consume().local(), Reads::Payload(&["video"], Some(BUDGET)));
	let mut audio = Follower::of(e.consume(), Reads::Payload(&["audio"], Some(BUDGET)));
	run(Duration::from_secs(3), &mut [&mut a, &mut b]).await;
	for follower in [&mut video, &mut audio] {
		assert_eq!(
			follower.read_since(Instant::ZERO).first().map(|(name, _)| *name),
			Some("A")
		);
	}

	a.frozen = true;
	run(HOLD, &mut [&mut a, &mut b]).await;
	assert_eq!(video.handed(), (1, false), "the video reader stayed on A");
	assert_eq!(audio.handed(), (1, false), "the audio reader stayed on A");

	let stopped = kio::clock::now();
	run(Duration::from_secs(10), &mut [&mut b]).await;
	for follower in [&mut video, &mut audio] {
		let names: Vec<&str> = (follower.read_since(stopped).iter()).map(|(name, _)| *name).collect();
		assert_eq!(names, ["B"]);
	}
}

/// A reader asking a 30 s budget reads alongside one asking the default, and leaves: the probe's
/// patience follows the budget the remaining reader asks. `A` goes silent and `B`, ranked first,
/// never writes, so the probe of `B` moves on to `C` a budget after `A`'s last frame is seen, not
/// 30 s, and the follower moves to `C`.
#[kio::test]
async fn a_narrowed_budget_moves_the_probe_on_sooner() {
	let mut a = Publisher::new("A", 1);
	let b = Publisher::new("B", 2);
	let mut c = Publisher::new("C", 3);
	let e = relay(5, true);
	let _links = [
		priced_link(lite07(), &a.origin, &e, Some(1)).await,
		priced_link(lite07(), &b.origin, &e, Some(50)).await,
		priced_link(lite07(), &c.origin, &e, Some(100)).await,
	];
	settle().await;
	let wide = Follower::reading(&e, Reads::Payload(&["video"], Some(Duration::from_secs(30))));
	let mut follower = Follower::new(&e);
	run(Duration::from_secs(3), &mut [&mut a, &mut c]).await;
	drop(wide);
	run(Duration::from_secs(3), &mut [&mut a, &mut c]).await;

	let stopped = kio::clock::now();
	run(Duration::from_secs(15), &mut [&mut c]).await;
	let read = follower.read_since(stopped);
	let names: Vec<&str> = read.iter().map(|(name, _)| *name).collect();
	assert_eq!(names, ["C"]);
	// With nothing from `B` to wake it, the probe sees `A` stopped only as its patience runs out:
	// two patiences, then `C`'s budget.
	let moved = read[0].1.saturating_duration_since(stopped);
	assert!(moved <= 3 * BUDGET + HANDOVER, "moved {moved:?} after A stopped");
	assert_eq!(follower.handed(), (2, false));
	drop(b);
}

/// `A` goes silent and is demoted for `B`, then `B` goes silent and is demoted for `C`. `B`
/// withdrawing leaves `A` demoted for `C`, so the follower stays on `C` rather than return to a
/// publisher still proven silent; `C` withdrawing in turn lets `A` serve again.
#[kio::test]
async fn an_intermediate_replacement_leaving_keeps_the_chain() {
	let e = relay(5, true);
	let mut a = Publisher::at("A", &e, 1);
	let mut b = Publisher::at("B", &e, 50);
	let mut c = Publisher::at("C", &e, 100);
	settle().await;
	let mut follower = Follower::new(&e);
	run(Duration::from_secs(3), &mut [&mut a, &mut b, &mut c]).await;
	run(Duration::from_secs(5), &mut [&mut b, &mut c]).await;
	assert_eq!(
		follower.read_since(Instant::ZERO).last().map(|(name, _)| *name),
		Some("B")
	);
	run(Duration::from_secs(5), &mut [&mut c]).await;
	assert_eq!(
		follower.read_since(Instant::ZERO).last().map(|(name, _)| *name),
		Some("C")
	);
	assert_eq!(follower.handed(), (3, false));

	b.withdraw();
	settle().await;
	let withdrawn = kio::clock::now();
	run(Duration::from_secs(5), &mut [&mut c]).await;
	let names: Vec<&str> = (follower.read_since(withdrawn).iter()).map(|(name, _)| *name).collect();
	assert_eq!(names, ["C"], "stayed on C once B left");
	assert_eq!(follower.handed(), (3, false));

	c.withdraw();
	settle().await;
	let left = kio::clock::now();
	run(Duration::from_secs(2), &mut [&mut a]).await;
	let names: Vec<&str> = (follower.read_since(left).iter()).map(|(name, _)| *name).collect();
	assert_eq!(names, ["A"], "A serves again once the chain's last replacement left");
	assert_eq!(follower.handed(), (4, false));
}

/// `A` reaches `E` over three relays, the two it ranks first stalling together while the third,
/// slow to answer, still delivers, and `B` advances. Whichever moves the standby onto the slow
/// route, its own patience or the judge's sweep, the sweep gives that route a full budget before
/// counting it, so its frames arrive in time and the track moves there, staying on `A`.
#[kio::test]
async fn a_slow_healthy_route_keeps_the_path() {
	slow_route_keeps_the_path(Duration::from_millis(300)).await;
}

/// [`a_slow_healthy_route_keeps_the_path`], the slow route a second away each way, so the standby's
/// subscription there is accepted about a budget after it was sent, and its first frame reports
/// later still. The sweep counts the route's budget from that acceptance, not from when the
/// standby was sent there, so the route is not examined before it could report anything.
#[kio::test]
async fn a_route_slow_to_answer_keeps_the_path() {
	slow_route_keeps_the_path(Duration::from_millis(1_000)).await;
}

/// `A`'s third route delays everything it carries by `latency` each way.
async fn slow_route_keeps_the_path(latency: Duration) {
	let mut a = Publisher::new("A", 1);
	let mut b = Publisher::new("B", 2);
	let relays = [relay(3, false), relay(4, false), relay(7, false)];
	let e = relay(5, true);
	let mut links = Vec::new();
	for m in &relays {
		links.push(link(lite07(), &a.origin, m).await);
	}
	let mut stalled = Vec::new();
	for (m, cost) in relays.iter().zip([1, 50]) {
		stalled.push(priced_link(lite07(), m, &e, Some(cost)).await);
	}
	let slow = priced_link(lite07(), &relays[2], &e, Some(70)).await;
	links.push(priced_link(lite07(), &b.origin, &e, Some(100)).await);
	settle().await;
	let mut follower = Follower::new(&e);
	run(Duration::from_secs(3), &mut [&mut a, &mut b]).await;
	assert_eq!(
		follower.read_since(Instant::ZERO).first().map(|(name, _)| *name),
		Some("A")
	);

	for side in [&slow.server_transport, &slow.client_transport] {
		side.set_latency(latency);
	}
	for link in &stalled {
		link.server_transport.withhold_unis();
	}
	let stalled_at = kio::clock::now();
	run(HOLD, &mut [&mut a, &mut b]).await;
	let names: Vec<&str> = (follower.read_since(stalled_at).iter())
		.map(|(name, _)| *name)
		.collect();
	assert_eq!(names, ["A"], "the track moved to the slow route and stayed on A");
	assert_eq!(follower.handed(), (1, false), "never handed out B");
	drop(links);
}

/// `A`'s serving route and the next it ranks stall together while `B` advances. `A`'s third route,
/// through `M`, never answers the standby's subscription there, since `M` cannot reach `A` for it.
/// The sweep allows that setup only twice the readers' budget, so it ends and the follower moves to
/// `B`.
#[kio::test]
async fn an_unanswered_alternate_holds_no_sweep_up() {
	let mut a = Publisher::new("A", 1);
	let mut b = Publisher::new("B", 2);
	let (r, m) = (relay(3, false), relay(4, false));
	let e = relay(5, true);
	let upstream = link(lite07(), &a.origin, &m).await;
	let mut links = vec![
		link(lite07(), &a.origin, &r).await,
		priced_link(lite07(), &m, &e, Some(50)).await,
		priced_link(lite07(), &b.origin, &e, Some(100)).await,
	];
	let stalled = [
		priced_link(lite07(), &a.origin, &e, Some(1)).await,
		priced_link(lite07(), &r, &e, Some(20)).await,
	];
	settle().await;
	let mut follower = Follower::new(&e);
	run(Duration::from_secs(3), &mut [&mut a, &mut b]).await;
	assert_eq!(
		follower.read_since(Instant::ZERO).first().map(|(name, _)| *name),
		Some("A")
	);

	upstream.client_transport.hold_bidis();
	for link in &stalled {
		link.server_transport.withhold_unis();
	}
	let stalled_at = kio::clock::now();
	run(HOLD, &mut [&mut a, &mut b]).await;
	let names: Vec<&str> = (follower.read_since(stalled_at).iter())
		.map(|(name, _)| *name)
		.collect();
	assert_eq!(names, ["B"], "moved to B");
	links.push(upstream);
}

/// `A`'s only other route, through `M`, never answers a standby's subscription, and the follower
/// also reads a track `A` never writes: that track's standby goes quiet there turn after turn while
/// `A` delivers, its patience doubling past a minute. Once `A` stalls while `B` advances, the sweep
/// still allows that setup only twice the readers' budget, so the follower moves to `B` within a
/// few budgets rather than after the standby's backed-off patience.
#[kio::test]
async fn a_backed_off_unanswered_standby_holds_no_sweep_up() {
	let mut a = Publisher::new("A", 1);
	let mut b = Publisher::new("B", 2);
	let m = relay(4, false);
	let e = relay(5, true);
	let upstream = link(lite07(), &a.origin, &m).await;
	let mut links = vec![
		priced_link(lite07(), &m, &e, Some(50)).await,
		priced_link(lite07(), &b.origin, &e, Some(100)).await,
	];
	let serving = priced_link(lite07(), &a.origin, &e, Some(1)).await;
	settle().await;
	upstream.client_transport.hold_bidis();
	let mut follower = Follower::reading(&e, Reads::Payload(&["video", "quiet"], Some(BUDGET)));
	// 2 + 4 + 8 + 16 + 32 s of quiet turns: the next is 64 s.
	run(Duration::from_secs(70), &mut [&mut a, &mut b]).await;
	assert_eq!(
		follower.read_since(Instant::ZERO).first().map(|(name, _)| *name),
		Some("A")
	);

	serving.server_transport.withhold_unis();
	let stalled_at = kio::clock::now();
	run(HOLD, &mut [&mut a, &mut b]).await;
	let read = follower.read_since(stalled_at);
	let names: Vec<&str> = read.iter().map(|(name, _)| *name).collect();
	assert_eq!(names, ["B"], "moved to B");
	let moved = read[0].1.saturating_duration_since(stalled_at);
	assert!(moved < BUDGET * 4, "moved {moved:?} after the stall");
	links.push(upstream);
}

/// An application on `E` claims `live` itself, priced behind `A`, and answers a request by starting
/// a job. While `E`'s follower reads `A`, the judge never asks that claim as its rival: asking it
/// would start the job.
#[kio::test]
async fn an_application_claim_at_the_path_is_never_asked() {
	let mut a = Publisher::new("A", 1);
	let e = relay(5, true);
	let _link = priced_link(lite07(), &a.origin, &e, Some(1)).await;
	let claim = std::rc::Rc::new(e.claim("live", origin::RouteOptions::default().with_cost(50)).unwrap());
	let asked = std::rc::Rc::new(std::cell::Cell::new(0));
	let (handler, counted) = (claim.clone(), asked.clone());
	let _handler = kio::clock::sim::spawn(async move {
		while let Some(_request) = handler.requested().await {
			counted.set(counted.get() + 1);
		}
	});
	settle().await;
	let mut follower = Follower::new(&e);
	run(HOLD, &mut [&mut a]).await;
	let names: Vec<&str> = (follower.read_since(Instant::ZERO).iter())
		.map(|(name, _)| *name)
		.collect();
	assert_eq!(names, ["A"]);
	assert_eq!(asked.get(), 0, "asked the claim, starting its job");
}

/// `A` reaches `E` over three relays that all stall, so its standby finds nothing on them, while
/// `B` advances, and a reader of `A`'s audio comes and goes throughout, each a new probe. The
/// sweep waits only for the probes it asked when it began that are still there, so the follower
/// still moves to `B` once its video standby examined both other routes, not once the churn stops.
#[kio::test]
async fn reader_churn_holds_off_no_verdict() {
	let mut a = Publisher::new("A", 1);
	let mut b = Publisher::new("B", 2);
	let relays = [relay(3, false), relay(4, false), relay(6, false)];
	let e = relay(5, true);
	let mut links = Vec::new();
	for m in &relays {
		links.push(link(lite07(), &a.origin, m).await);
	}
	let mut stalled = Vec::new();
	for (m, cost) in relays.iter().zip([1, 50, 60]) {
		stalled.push(priced_link(lite07(), m, &e, Some(cost)).await);
	}
	links.push(priced_link(lite07(), &b.origin, &e, Some(100)).await);
	settle().await;
	let mut follower = Follower::new(&e);
	run(Duration::from_secs(3), &mut [&mut a, &mut b]).await;
	assert_eq!(
		follower.read_since(Instant::ZERO).first().map(|(name, _)| *name),
		Some("A")
	);

	for link in &stalled {
		link.server_transport.withhold_unis();
	}
	let stalled_at = kio::clock::now();
	for _ in 0..12 {
		let churn = Follower::reading(&e, Reads::Payload(&["audio"], Some(BUDGET)));
		run(Duration::from_millis(1_500), &mut [&mut a, &mut b]).await;
		drop(churn);
		run(STEP, &mut [&mut a, &mut b]).await;
	}
	let read = follower.read_since(stalled_at);
	assert_eq!(read.iter().map(|(name, _)| *name).collect::<Vec<_>>(), ["B"]);
	let moved = read[0].1 - stalled_at;
	assert!(moved <= BUDGET * 4, "moved {moved:?} after the stall, past the sweep");
}

/// `A` and two rivals sit quiet at `E` for a long while, so the rival moves on with patience
/// doubling each time. `A` returning brings the patience back to one budget at once: once `A`
/// freezes and only `C` writes, the follower moves within a few budgets, not the doubled patience.
#[kio::test]
async fn a_return_after_a_long_quiet_restores_the_patience() {
	let e = relay(5, true);
	let mut a = Publisher::at("A", &e, 1);
	let _b = Publisher::at("B", &e, 50);
	let mut c = Publisher::at("C", &e, 100);
	settle().await;
	let mut follower = Follower::new(&e);
	run(Duration::from_secs(3), &mut [&mut a]).await;
	// Four quiet turns: the rival is `B` again, its patience 2 s doubled four times.
	run(Duration::from_secs(40), &mut []).await;
	run(Duration::from_secs(10), &mut [&mut a]).await;
	let frozen = kio::clock::now();
	run(Duration::from_secs(20), &mut [&mut c]).await;
	let read = follower.read_since(frozen);
	assert_eq!(read.iter().map(|(name, _)| *name).collect::<Vec<_>>(), ["C"]);
	let moved = read[0].1 - frozen;
	assert!(
		moved <= BUDGET * 3 + HANDOVER,
		"moved {moved:?} after A froze, past one quiet turn"
	);
}

/// With every identity quiet, the rival moves on with its patience doubled once each had its turn,
/// so a long quiet backs the probes off: `C`, live again while `A` stays silent, waits out `B`'s
/// long turn before the follower moves.
#[kio::test]
async fn a_long_quiet_backs_the_probe_off() {
	let e = relay(5, true);
	let mut a = Publisher::at("A", &e, 1);
	let _b = Publisher::at("B", &e, 50);
	let mut c = Publisher::at("C", &e, 100);
	settle().await;
	let mut follower = Follower::new(&e);
	run(Duration::from_secs(3), &mut [&mut a]).await;
	run(Duration::from_secs(31), &mut []).await;
	let live = kio::clock::now();
	run(Duration::from_secs(30), &mut [&mut c]).await;
	let read = follower.read_since(live);
	assert_eq!(read.iter().map(|(name, _)| *name).collect::<Vec<_>>(), ["C"]);
	let moved = read[0].1 - live;
	assert!(
		moved > BUDGET * 3,
		"moved {moved:?} after C came back, within a short turn"
	);
}

/// A reader of `A`'s video metadata leaving lets go of the metadata track alone: the payload
/// track another reader reads still weighs with the judge, so `A` freezing moves the follower.
#[kio::test]
async fn a_metadata_reader_leaving_keeps_the_payload_probe() {
	let e = relay(5, true);
	let mut a = Publisher::at("A", &e, 1);
	let mut b = Publisher::at("B", &e, 100);
	settle().await;
	let mut follower = Follower::new(&e);
	let meta = Follower::reading(&e, Reads::Meta);
	run(Duration::from_secs(3), &mut [&mut a, &mut b]).await;
	drop(meta);
	run(Duration::from_secs(1), &mut [&mut a, &mut b]).await;

	a.frozen = true;
	let frozen = kio::clock::now();
	run(Duration::from_secs(10), &mut [&mut a, &mut b]).await;
	let read = follower.read_since(frozen);
	assert_eq!(read.iter().map(|(name, _)| *name).collect::<Vec<_>>(), ["B"]);
	let moved = read[0].1 - frozen;
	assert!(moved <= BUDGET + HANDOVER, "moved {moved:?} after A froze");
}

/// `A`, demoted for `B`, restarts under its own identity at a newer epoch, announcing its new route
/// before the old one goes, which `E` learns over moq-lite-07: it is heard afresh, and the follower
/// returns to it. A claim of `A`'s covering the path from above keeps epochs of its own: one
/// numbered past the restart, there before the verdict, and another announced after it, move
/// nothing.
#[kio::test]
async fn a_restarted_publisher_is_heard_afresh() {
	let node = relay(1, false);
	let claim = |epoch| node.claim("", origin::RouteOptions::default().with_identity(a_identity(), epoch));
	let mut a = Publisher::of("A", &node, 0, a_identity(), 0);
	let _parent = claim(5).unwrap();
	let mut b = Publisher::new("B", 2);
	let e = relay(5, true);
	let _links = [
		priced_link(lite07(), &node, &e, Some(1)).await,
		priced_link(lite07(), &b.origin, &e, Some(100)).await,
	];
	settle().await;
	let mut follower = Follower::new(&e);
	run(Duration::from_secs(3), &mut [&mut a, &mut b]).await;
	assert_eq!(
		follower.read_since(Instant::ZERO).first().map(|(name, _)| *name),
		Some("A")
	);
	run(Duration::from_secs(5), &mut [&mut b]).await;
	assert_eq!(follower.handed(), (2, false), "moved to B");

	let _newer = claim(6).unwrap();
	run(Duration::from_secs(5), &mut [&mut b]).await;
	assert_eq!(follower.handed(), (2, false), "a newer claim above moved nothing");

	let mut restarted = Publisher::of("A", &node, 0, a_identity(), 1);
	settle().await;
	a.withdraw();
	let announced = kio::clock::now();
	run(Duration::from_secs(3), &mut [&mut restarted, &mut b]).await;
	let names: Vec<&str> = (follower.read_since(announced).iter()).map(|(name, _)| *name).collect();
	assert_eq!(names, ["A"], "the restarted A serves again");
}

/// The one identity `A` keeps across restarts in [`a_restarted_publisher_is_heard_afresh`].
fn a_identity() -> Identity {
	"01900000-0000-7000-8000-00000000000a".parse().unwrap()
}

/// `A`, demoted for `B`, gains another route at the epoch it was proven silent at, as a second
/// relay path to the same stalled publisher would bring: the verdict stands, and the follower stays
/// on `B`.
#[kio::test]
async fn an_alternate_route_at_the_same_epoch_keeps_the_verdict() {
	let e = relay(5, true);
	let mut a = Publisher::at("A", &e, 0);
	let mut b = Publisher::new("B", 2);
	let _link = priced_link(lite07(), &b.origin, &e, Some(100)).await;
	settle().await;
	let mut follower = Follower::new(&e);
	run(Duration::from_secs(3), &mut [&mut a, &mut b]).await;
	assert_eq!(
		follower.read_since(Instant::ZERO).first().map(|(name, _)| *name),
		Some("A")
	);
	run(Duration::from_secs(5), &mut [&mut b]).await;
	assert_eq!(follower.handed(), (2, false), "moved to B");

	let _alternate = Publisher::of("A", &e, 0, a.identity.clone(), 0);
	settle().await;
	let announced = kio::clock::now();
	run(Duration::from_secs(10), &mut [&mut b]).await;
	let names: Vec<&str> = (follower.read_since(announced).iter()).map(|(name, _)| *name).collect();
	assert_eq!(names, ["B"], "stayed on B");
	assert_eq!(follower.handed(), (2, false));
}

/// `A` and `C` publish at `E` itself, `A` ranked first, and `B` reaches it from a cluster peer. `A`
/// goes silent and is demoted for `B`, so a follower of `E`'s local view, which never sees `B`,
/// falls back to `C`. Once `A` delivers again and `B` withdraws, the verdict goes with `B`, and
/// that follower returns to `A`, though the route that left was one it never saw.
#[kio::test]
async fn a_local_follower_returns_once_the_replacement_leaves() {
	let e = relay(5, true);
	let mut a = Publisher::at("A", &e, 1);
	let mut c = Publisher::at("C", &e, 100);
	let mut b = Publisher::new("B", 2);
	let mut options = MockConnectOptions::new(lite07());
	options.server_publish = Some(b.origin.consume());
	options.client_subscribe = Some(e.clone().with_link(origin::Link::Peer));
	options.cost = Some(50);
	let _link = connect_mock(options).await;
	settle().await;
	let mut any = Follower::new(&e);
	let mut local = Follower::of(e.consume().local(), Reads::Payload(&["video"], Some(BUDGET)));
	run(Duration::from_secs(3), &mut [&mut a, &mut b, &mut c]).await;
	for follower in [&mut any, &mut local] {
		assert_eq!(
			follower.read_since(Instant::ZERO).first().map(|(name, _)| *name),
			Some("A")
		);
	}
	run(Duration::from_secs(5), &mut [&mut b, &mut c]).await;
	assert_eq!(any.read_since(Instant::ZERO).last().map(|(name, _)| *name), Some("B"));
	assert_eq!(local.read_since(Instant::ZERO).last().map(|(name, _)| *name), Some("C"));

	run(Duration::from_secs(2), &mut [&mut a, &mut b, &mut c]).await;
	b.withdraw();
	settle().await;
	let withdrawn = kio::clock::now();
	run(Duration::from_secs(3), &mut [&mut a, &mut c]).await;
	for follower in [&mut any, &mut local] {
		let names: Vec<&str> = (follower.read_since(withdrawn).iter()).map(|(name, _)| *name).collect();
		assert_eq!(names, ["A"], "A serves again once B left");
	}
}

/// Seventeen quiet publishers rank between a silent `A` and a live `C`: each takes one budget's turn
/// on the first pass, with no cap on how many take turns, so the follower reaches `C`.
#[kio::test]
async fn a_live_rival_past_the_sixteenth_is_found() {
	let e = relay(5, true);
	let mut a = Publisher::at("A", &e, 1);
	let _quiet: Vec<Publisher> = (0..17).map(|index| Publisher::at("Q", &e, 10 + index)).collect();
	let mut c = Publisher::at("C", &e, 100);
	settle().await;
	let mut follower = Follower::new(&e);
	run(Duration::from_secs(1), &mut [&mut a, &mut c]).await;
	assert_eq!(
		follower.read_since(Instant::ZERO).first().map(|(name, _)| *name),
		Some("A")
	);
	let stopped = kio::clock::now();
	run(Duration::from_secs(60), &mut [&mut c]).await;
	let read = follower.read_since(stopped);
	let names: Vec<&str> = read.iter().map(|(name, _)| *name).collect();
	assert_eq!(names, ["C"]);
	let moved = read[0].1.saturating_duration_since(stopped);
	assert!(moved <= 19 * BUDGET, "moved {moved:?} after A stopped");
}

/// `A`'s three routes to `E` all stall while `B` advances, the third also a second and a half away
/// each way, so the standby's subscription there is accepted most of a budget after it was sent.
/// Its patience runs from that acceptance, so the sweep examines the route on its first visit and
/// the follower moves to `B` within 10 s, rather than on a second visit 4 s later.
#[kio::test]
async fn a_slow_stalled_route_is_examined_on_its_first_visit() {
	let mut a = Publisher::new("A", 1);
	let mut b = Publisher::new("B", 2);
	let relays = [relay(3, false), relay(4, false), relay(7, false)];
	let e = relay(5, true);
	let mut links = Vec::new();
	for m in &relays {
		links.push(link(lite07(), &a.origin, m).await);
	}
	let mut stalled = Vec::new();
	for (m, cost) in relays.iter().zip([1, 50, 70]) {
		stalled.push(priced_link(lite07(), m, &e, Some(cost)).await);
	}
	links.push(priced_link(lite07(), &b.origin, &e, Some(100)).await);
	settle().await;
	let mut follower = Follower::new(&e);
	run(Duration::from_secs(3), &mut [&mut a, &mut b]).await;
	for side in [&stalled[2].server_transport, &stalled[2].client_transport] {
		side.set_latency(Duration::from_millis(1_500));
	}
	for link in &stalled {
		link.server_transport.withhold_unis();
	}
	let stalled_at = kio::clock::now();
	run(HOLD, &mut [&mut a, &mut b]).await;
	let read = follower.read_since(stalled_at);
	let names: Vec<&str> = read.iter().map(|(name, _)| *name).collect();
	assert_eq!(names, ["B"], "moved to B");
	let moved = read[0].1.saturating_duration_since(stalled_at);
	assert!(moved < Duration::from_secs(10), "moved {moved:?} after the stall");
}

/// A single-route primary delivering frames keeps its idle rival without churning onto the next
/// rival or doubling backoff past multiple budgets, because the judge samples serving progress
/// when the quiet deadline fires.
#[kio::test]
async fn a_single_route_primary_keeps_its_idle_rival_without_backoff() {
	let e = relay(5, true);
	let mut a = Publisher::at("A", &e, 1);
	let b = Publisher::at("B", &e, 50);
	let mut c = Publisher::at("C", &e, 100);
	settle().await;
	let mut follower = Follower::new(&e);
	run(Duration::from_secs(1), &mut [&mut a]).await;
	assert_eq!(
		follower.read_since(Instant::ZERO).first().map(|(name, _)| *name),
		Some("A")
	);
	assert!(b.asked(), "B is the initial rival");
	assert!(!c.asked(), "C is not yet watched");

	for second in 0..30 {
		run(Duration::from_secs(1), &mut [&mut a]).await;
		assert!(b.asked(), "B lost its turn at second {second}");
		assert!(!c.asked(), "C took B's turn at second {second}");
	}
	assert_eq!(follower.handed(), (1, false), "stayed on A");

	let stopped = kio::clock::now();
	run(Duration::from_secs(20), &mut [&mut c]).await;
	let read = follower.read_since(stopped);
	let names: Vec<&str> = read.iter().map(|(name, _)| *name).collect();
	assert_eq!(names, ["C"], "moved to C once A stopped");
	let moved = read[0].1.saturating_duration_since(stopped);
	assert!(
		moved <= BUDGET * 3 + HANDOVER,
		"moved {moved:?} after A stopped, past one quiet turn and one budget"
	);
	assert_eq!(follower.handed(), (2, false));
}
