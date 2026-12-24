#![cfg(feature = "async")]

//! The relays a track comes through, which each relay of a Kixel link tells the next: they end
//! the loops relays make of each other as they fail over at once, of any length.

use std::time::Duration;

use moq_net::{Timescale, datagram, origin};

use crate::mesh_withdraw::produce_origin;
use crate::path_routes::lite07;
use crate::route_change::{produce_app, timed};
use crate::route_failover::{Feed, Liveness, STEP, cut, reader};
use crate::support::harness::{MockConnectOptions, MockPair, connect_mock, peer_with_latency};
use crate::support::lite07::{DATAGRAMS_STREAM, SUBSCRIBE_STREAM, paths};
use crate::support::mock::MockSession;

/// Peer two relays over a Kixel link, or over plain moq-lite-07. Crossing it costs `ab` from `a`
/// to `b` and `ba` back, and takes `latency` each way. Records what each asks the other for.
pub async fn mesh(link: bool, [a, b]: [&origin::Producer; 2], [ab, ba]: [u64; 2], latency: Duration) -> MockPair {
	let [a, b] = [a, b].map(|node| node.clone().with_link(origin::Link::Peer));
	let mut options = MockConnectOptions::new(lite07());
	options.link = link;
	options.client_subscribe = Some(a.clone());
	options.client_publish = Some(a.consume().with_hidden(true));
	options.server_publish = Some(b.consume().with_hidden(true));
	options.server_subscribe = Some(b);
	options.cost = Some(ba);
	options.server_cost = Some(ab);
	options.latency = latency;
	record(connect_mock(options).await)
}

fn record(pair: MockPair) -> MockPair {
	pair.client_transport.record_bidi_writes();
	pair.server_transport.record_bidi_writes();
	pair
}

/// Every path `asker`'s peer told it for the tracks it subscribed to.
fn told(asker: &MockSession) -> Vec<Vec<u64>> {
	paths(asker, SUBSCRIBE_STREAM).concat()
}

/// Every path told over `pairs` on streams of `kind`, and how many of those streams stand,
/// answered or not.
fn asked(pairs: &[MockPair], kind: u8) -> (Vec<Vec<u64>>, usize) {
	let ends = || (pairs.iter()).flat_map(|pair| [&pair.client_transport, &pair.server_transport]);
	(
		ends().flat_map(|end| paths(end, kind).concat()).collect(),
		ends().map(|end| end.open_bidis(kind)).sum(),
	)
}

/// What a relay's publisher does while its relays lose it.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Publisher {
	/// Writes groups.
	Live,
	/// Wrote one group and no more, so no copy asked for later hears a thing.
	Quiet,
	/// Never wrote, so nothing ever answers a SUBSCRIBE.
	Stalled,
}

/// `P` publishes to three relays, each a peer of the other two, which cost most the way back:
/// each relay's next choice after `P` is the relay after it.
struct Ring {
	/// What `P` publishes, to keep.
	broadcast: origin::Route,
	relays: [origin::Producer; 3],
	direct: Vec<MockPair>,
	between: Vec<MockPair>,
}

impl Ring {
	async fn new() -> Self {
		let [p, a, b, c] = [1, 2, 3, 4].map(produce_origin);
		let broadcast = p.route("live", origin::RouteOptions::hidden()).unwrap();
		broadcast.announce().unwrap();
		let latency = Duration::from_millis(5);
		let (mut direct, mut between) = (Vec::new(), Vec::new());
		for relay in [&a, &b, &c] {
			direct.push(mesh(true, [&p, relay], [1, 1], latency).await);
		}
		for pair in [[&a, &b], [&b, &c], [&c, &a]] {
			between.push(mesh(true, pair, [50, 10], latency).await);
		}
		kio::clock::sleep(Duration::from_secs(1)).await;
		Self {
			broadcast,
			relays: [a, b, c],
			direct,
			between,
		}
	}

	/// Have `P` die `stagger` apart for each relay, whose news of it reach the others late, and
	/// let the routes go.
	async fn lose(&self, stagger: [u64; 2]) {
		for link in &self.between {
			link.client_transport.delay_unis(Duration::from_millis(100));
		}
		for (link, wait) in self.direct.iter().zip([0, stagger[0], stagger[1]]) {
			kio::clock::sleep(Duration::from_millis(wait)).await;
			cut(link);
		}
		kio::clock::sleep(Duration::from_secs(30)).await;
	}
}

const STAGGERS: [[u64; 2]; 4] = [[0, 0], [0, 12], [12, 0], [12, 12]];

/// [`Ring`]'s publisher dies, and each relay fails over before it hears of the others' loss: `A`
/// onto `B`, `B` onto `C`, and `C` onto `A`, whose copies then feed each other. Their routes are
/// gone soon after, and none of the three ever saw a neighbour come back to it.
///
/// Proves the loop ends while a reader stands on every relay, whatever the publisher last did
/// and however its links died, and that each reader ends with its routes.
#[kio::test]
async fn a_three_relay_loop_ends_with_its_routes() {
	for publisher in [Publisher::Live, Publisher::Quiet, Publisher::Stalled] {
		for stagger in STAGGERS {
			let case = format!("{publisher:?}, stagger={stagger:?}");
			let ring = Ring::new().await;
			let track = ring.broadcast.broadcast().create_track("video", timed()).unwrap();
			let mut feed = Feed::new(track, kio::clock::now(), STEP);
			if publisher != Publisher::Stalled {
				feed.run(5).await;
			}
			let mut readers = Vec::new();
			for relay in &ring.relays {
				let remote = relay.consume().request("live", None).await.unwrap();
				let sub = remote.track("video").unwrap().subscribe(None).await.unwrap();
				readers.push((remote, sub));
			}
			if publisher == Publisher::Live {
				feed.run(10).await;
			}
			kio::clock::sleep(Duration::from_millis(50)).await;
			ring.lose(stagger).await;

			let (told, open) = asked(&ring.between, SUBSCRIBE_STREAM);
			assert!(
				told.iter().any(|path| path.len() == 3),
				"no path went round: {told:?}: {case}"
			);
			assert_eq!(open, 0, "{case}");
			for (_, sub) in &mut readers {
				loop {
					match sub.recv_group().await {
						Ok(Some(_)) => {}
						Ok(None) => panic!("a reader's track finished: {case}"),
						Err(_) => break,
					}
				}
			}
		}
	}
}

/// The same loop, of a datagram track, which no relay moves itself: each reader asks for it again
/// as it ends.
#[kio::test]
async fn a_three_relay_datagram_loop_ends_with_its_routes() {
	for stagger in STAGGERS {
		let ring = Ring::new().await;
		let info = datagram::Info::default().with_timescale(Timescale::MILLI);
		let _track = (ring.broadcast.broadcast()).create_datagrams("audio", info).unwrap();
		let mut readers = Vec::new();
		for relay in &ring.relays {
			let remote = relay.consume().request("live", None).await.unwrap();
			remote.datagrams("audio").unwrap().info().await.unwrap();
			readers.push(kio::clock::sim::spawn(async move {
				while let Ok(mut reader) = remote.datagrams("audio") {
					while let Ok(Some(_)) = reader.recv().await {}
					kio::clock::sleep(Duration::from_millis(1)).await;
				}
			}));
		}
		ring.lose(stagger).await;

		let (told, open) = asked(&ring.between, DATAGRAMS_STREAM);
		assert_eq!(open, 0, "{stagger:?}");
		assert!(
			told.iter().any(|path| path.len() == 3),
			"no path went round: {told:?}: {stagger:?}"
		);
	}
}

/// `P` publishes to `A` and, over a longer and dearer link, to `B`, which reads through `A`. The
/// link from `P` to `A` dies, so `A` turns to `B` while `B` still drains what `A` had sent.
///
/// Proves that `B`, moving to its own route, is not taken for a loop: both relays' readers get
/// every frame once, though a group sent again may land after a newer one.
#[kio::test]
async fn a_relay_reads_through_one_still_draining_it() {
	for (far, near) in [(20, 5), (50, 5), (150, 5), (150, 40)] {
		let case = format!("P-B {far} ms, A-B {near} ms");
		let [p, a, b] = [1, 2, 3].map(produce_origin);
		let broadcast = p.route("live", origin::RouteOptions::hidden()).unwrap();
		let track = broadcast.broadcast().create_track("video", timed()).unwrap();
		broadcast.announce().unwrap();
		let pa = mesh(true, [&p, &a], [1, 1], Duration::from_millis(5)).await;
		let _pb = mesh(true, [&p, &b], [100, 100], Duration::from_millis(far)).await;
		let ab = mesh(true, [&a, &b], [1, 1], Duration::from_millis(near)).await;
		kio::clock::sleep(Duration::from_secs(1)).await;

		let start = kio::clock::now();
		let mut feed = Feed::new(track, start, STEP);
		let mut readers = [reader(&a, "live", start).await, reader(&b, "live", start).await];
		feed.run(50).await;
		assert_eq!(
			told(&ab.server_transport).last(),
			Some(&vec![1, 2]),
			"B reads through A: {case}"
		);
		cut(&pa);
		feed.run(200).await;
		kio::clock::sleep(Duration::from_secs(1)).await;
		assert!(!told(&ab.client_transport).is_empty(), "A never read through B: {case}");
		for (name, rx) in ["A", "B"].into_iter().zip(&mut readers) {
			let live = Liveness::of(rx, &feed);
			assert!(live.whole(), "{name}: {live:?}: {case}");
		}
	}
}

/// `D` reads through `R`, which moves from `A` to `B`: as `A` goes, or as `B` comes, cheaper but
/// slow to answer, while `R` still reads from `A`.
///
/// Proves each hop adds itself to what the one before said, and says so again as it moves: at
/// once, of the route it chose and not the copy it has yet to leave.
#[kio::test]
async fn a_path_follows_the_route_served() {
	for lose in [true, false] {
		let [p, a, b, r, d] = [1, 2, 3, 4, 5].map(produce_origin);
		let broadcast = p.route("live", origin::RouteOptions::hidden()).unwrap();
		let track = broadcast.broadcast().create_track("video", timed()).unwrap();
		broadcast.announce().unwrap();
		let (near, far) = (Duration::from_millis(5), Duration::from_millis(150));
		let _pa = mesh(true, [&p, &a], [1, 1], near).await;
		let _pb = mesh(true, [&p, &b], [1, 1], near).await;
		let ar = mesh(true, [&a, &r], [5, 5], near).await;
		let mut br = match lose {
			true => Some(mesh(true, [&b, &r], [10, 10], near).await),
			false => None,
		};
		let rd = mesh(true, [&r, &d], [1, 1], near).await;
		kio::clock::sleep(Duration::from_secs(1)).await;

		let start = kio::clock::now();
		let mut feed = Feed::new(track, start, STEP);
		let mut rx = reader(&d, "live", start).await;
		feed.run(20).await;
		assert_eq!(told(&rd.server_transport).last(), Some(&vec![1, 2, 4]));
		let before = told(&rd.server_transport).len();
		match lose {
			true => cut(&ar),
			false => br = Some(mesh(true, [&b, &r], [1, 1], far).await),
		}
		feed.run(100).await;
		kio::clock::sleep(Duration::from_secs(1)).await;
		// `R` turns to `B` before `B` says a thing, and `B` to `P` likewise.
		assert_eq!(
			told(&rd.server_transport)[before..],
			[vec![4], vec![3, 4], vec![1, 3, 4]],
			"lose={lose}"
		);
		let live = Liveness::of(&mut rx, &feed);
		assert!(live.seamless(), "{live:?}: lose={lose}");
		drop(br);
	}
}

/// 64 readers join and leave an edge relay, each over a link of its own as no relay.
///
/// Proves the one path each relay hears is as long as the way to it, whoever reads: no reader
/// is told one, and none joining or leaving has any told again.
#[kio::test]
async fn readers_change_no_path() {
	let [p, a, b] = [1, 2, 3].map(produce_origin);
	let broadcast = p.route("live", origin::RouteOptions::hidden()).unwrap();
	let track = broadcast.broadcast().create_track("video", timed()).unwrap();
	broadcast.announce().unwrap();
	let latency = Duration::from_millis(5);
	let pa = mesh(true, [&p, &a], [1, 1], latency).await;
	let ab = mesh(true, [&a, &b], [1, 1], latency).await;
	kio::clock::sleep(Duration::from_secs(1)).await;
	let start = kio::clock::now();
	let mut feed = Feed::new(track, start, STEP);

	let mut stay = reader(&b, "live", start).await;
	feed.run(10).await;
	let mut edges = Vec::new();
	for id in 0..64 {
		let edge = produce_app(100 + id);
		let mut options = MockConnectOptions::new(lite07());
		options.link = true;
		options.server_publish = Some(b.consume());
		options.client_subscribe = Some(edge.clone());
		let pair = record(connect_mock(options).await);
		let rx = reader(&edge, "live", start).await;
		edges.push((pair, rx));
		feed.run(1).await;
		if id % 2 == 0 {
			drop(edges.swap_remove(id as usize / 4));
		}
	}
	feed.run(10).await;
	for (pair, rx) in &mut edges {
		assert_eq!(pair.client_transport.bidi_writes(SUBSCRIBE_STREAM).len(), 1);
		assert_eq!(asked(std::slice::from_ref(pair), SUBSCRIBE_STREAM).0, [[0; 0]; 0]);
		assert!(rx.try_recv().unwrap().is_ok());
	}
	drop(edges);
	feed.run(10).await;
	assert_eq!(told(&pa.server_transport), [[1]]);
	// `A` answered before `P` did.
	assert_eq!(told(&ab.server_transport), [vec![2], vec![1, 2]]);
	kio::clock::sleep(Duration::from_secs(1)).await;
	assert!(Liveness::of(&mut stay, &feed).seamless());
}

/// A path starts over at each hop that says none: over plain moq-lite-07 or moq-transport.
#[kio::test]
async fn a_path_starts_over_past_a_hop_without_one() {
	for version in ["moq-lite-07", "moq-transport-18"] {
		let [p, a, b, c] = [1, 2, 3, 4].map(produce_origin);
		let broadcast = p.route("live", origin::RouteOptions::hidden()).unwrap();
		let track = broadcast.broadcast().create_track("video", timed()).unwrap();
		broadcast.announce().unwrap();
		let latency = Duration::from_millis(5);
		let pa = mesh(true, [&p, &a], [1, 1], latency).await;
		let _ab = peer_with_latency(version.parse().unwrap(), &a, &b, latency).await;
		let bc = mesh(true, [&b, &c], [1, 1], latency).await;
		kio::clock::sleep(Duration::from_secs(1)).await;

		let start = kio::clock::now();
		let mut feed = Feed::new(track, start, STEP);
		let mut rx = reader(&c, "live", start).await;
		feed.run(20).await;
		kio::clock::sleep(Duration::from_secs(1)).await;
		assert_eq!(told(&pa.server_transport), [[1]], "{version}");
		assert_eq!(told(&bc.server_transport), [[3]], "{version}");
		let live = Liveness::of(&mut rx, &feed);
		assert!(live.seamless(), "{live:?}: {version}");
	}
}
