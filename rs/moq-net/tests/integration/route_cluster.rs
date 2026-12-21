#![cfg(feature = "async")]

//! Lite-07 routes across a tiered cluster, end to end on real sessions with time mocked.
//!
//! Two regions each run two cores and two edges. Every edge dials both cores of its
//! region and marks them `upstream`, the cores of a region peer with each other, and
//! each core peers with its counterpart in the other region over a priced backbone link.
//! Publishers push to an edge of one region, and readers sit on an edge of the other.
//!
//! A local mesh of two LAN relays, each with its own CDN uplink, covers partitions,
//! overlapping claims, restarts, and a grant union crossing a scoped boundary. A client
//! listing one prefix of a relay holds routes only to the origins meeting it. Last, a
//! confined reader is refused a superseded epoch whose tier a newer one blocks.

use crate::WithMax as _;
use crate::path_routes::{DEBOUNCE, HOLD, land, lite07, quiesce};
use crate::route_change::{Delivery, produce_origin, read, timed};
use crate::support;

use std::time::Duration;

use futures::{StreamExt, channel::mpsc};
use moq_net::stats::{Message, Registry, SessionInfo, Tier};
use moq_net::{Error, Identity, Prefix, Prefixes, auth, origin, track};
use support::Kind;
use support::harness::{MockConnectOptions, MockPair, connect_mock, now, spawn};

/// Frames per group.
const FRAMES: u64 = 4;

/// Close a session at both ends, as a dropped connection does.
fn cut(pair: &MockPair) {
	pair.server.abort(Error::Stream(moq_net::StreamError::Cancel));
	pair.client.abort(Error::Stream(moq_net::StreamError::Cancel));
}

/// `dialer` connects to `acceptor`, each publishing and subscribing everything, the way
/// relays link. The dialer marks the link `link` on its side, ranks it `preference`, and
/// prices it `cost`; the acceptor sees a peer.
async fn join(
	dialer: &origin::Producer,
	link: origin::Link,
	acceptor: &origin::Producer,
	cost: u64,
	preference: i8,
) -> MockPair {
	let dialer = dialer.clone().with_link(link);
	let acceptor = acceptor.clone().with_link(origin::Link::Peer);
	let mut options = MockConnectOptions::new(lite07());
	options.client_publish = Some(dialer.consume().with_hidden(true));
	options.client_subscribe = Some(dialer.with_priority(origin::Priority::new(preference)));
	options.server_publish = Some(acceptor.consume().with_hidden(true));
	options.server_subscribe = Some(acceptor);
	options.cost = Some(cost);
	connect_mock(options).await
}

/// A client `publisher` pushes everything it publishes to `relay`, over a link it prices
/// `cost`.
async fn push(publisher: &origin::Producer, relay: &origin::Producer, cost: u64) -> MockPair {
	let mut options = MockConnectOptions::new(lite07());
	options.client_publish = Some(publisher.consume());
	options.server_subscribe = Some(relay.clone());
	options.cost = Some(cost);
	connect_mock(options).await
}

/// Relays and the sessions between them, each filed under both ends' hops.
#[derive(Default)]
struct Links(Vec<(u64, u64, MockPair)>);

impl Links {
	/// `dialer` connects to `acceptor`; see [`join`].
	async fn join(
		&mut self,
		dialer: &origin::Producer,
		link: origin::Link,
		acceptor: &origin::Producer,
		cost: u64,
		preference: i8,
	) {
		let pair = join(dialer, link, acceptor, cost, preference).await;
		self.0.push((dialer.node().get(), acceptor.node().get(), pair));
	}

	fn between(&self, a: &origin::Producer, b: &origin::Producer) -> usize {
		let (a, b) = (a.node().get(), b.node().get());
		self.0
			.iter()
			.position(|(x, y, _)| (*x, *y) == (a, b) || (*x, *y) == (b, a))
			.expect("no such link")
	}

	/// Close the session between `a` and `b`, and forget it.
	fn cut(&mut self, a: &origin::Producer, b: &origin::Producer) {
		let index = self.between(a, b);
		cut(&self.0.swap_remove(index).2);
	}

	/// `node` dies: every session it holds closes.
	fn kill(&mut self, node: &origin::Producer) {
		let hop = node.node().get();
		let touches = |(x, y, _): &(u64, u64, MockPair)| *x == hop || *y == hop;
		self.0
			.iter()
			.filter(|link| touches(link))
			.for_each(|(_, _, pair)| cut(pair));
		self.0.retain(|link| !touches(link));
	}
}

/// One change a node showed at a path.
#[derive(Clone, Debug, PartialEq, Eq)]
struct Seen {
	kind: Kind,
	available: bool,
	cost: u64,
	identity: Option<Identity>,
	at: kio::clock::Instant,
}

/// Every change a node shows at one path, the current route included.
struct Watch {
	rx: mpsc::UnboundedReceiver<Seen>,
}

impl Watch {
	async fn new(node: &origin::Producer, path: &'static str) -> Self {
		let mut routes = node.consume().routes();
		let (tx, rx) = mpsc::unbounded();
		kio::clock::sim::spawn(async move {
			while let Some(event) = routes.next().await {
				if event.announce.prefix.as_str() != path {
					continue;
				}
				let kind = match event.kind {
					origin::RouteKind::Start => Kind::Start,
					origin::RouteKind::Update => Kind::Update,
					origin::RouteKind::Restart => Kind::Restart,
					origin::RouteKind::End => Kind::End,
					origin::RouteKind::Offline => Kind::Offline,
					kind => panic!("unexpected route kind {kind:?}"),
				};
				let route = &event.announce.route;
				let live = matches!(kind, Kind::Start | Kind::Update | Kind::Restart);
				let seen = Seen {
					kind,
					available: route.available(),
					cost: route.cost().value(),
					identity: live.then(|| route.identity().clone()),
					at: kio::clock::now(),
				};
				if tx.unbounded_send(seen).is_err() {
					break;
				}
			}
		});
		land().await;
		Self { rx }
	}

	/// What the node showed since the last call.
	fn seen(&mut self) -> Vec<Seen> {
		std::iter::from_fn(|| self.rx.try_recv().ok()).collect()
	}
}

fn kinds(seen: &[Seen]) -> Vec<Kind> {
	seen.iter().map(|seen| seen.kind).collect()
}

fn tagged(name: &str, group: u64, frame: u64) -> Vec<u8> {
	format!("{name}:{group}.{frame}").into_bytes()
}

/// The next frame the reader reports, failing on an error or a hang.
async fn next(rx: &mut mpsc::UnboundedReceiver<Delivery>) -> (u64, Vec<u8>) {
	let (group, frame) = kio::clock::timeout(Duration::from_secs(10), rx.next())
		.await
		.expect("reader hung")
		.expect("reader ended");
	let (_, payload) = frame.unwrap_or_else(|err| panic!("group {group} failed: {err}"));
	(group, payload)
}

/// Read group `key` in full, as `name` wrote it.
async fn read_group(rx: &mut mpsc::UnboundedReceiver<Delivery>, name: &str, key: u64) {
	for frame in 0..FRAMES {
		assert_eq!(next(rx).await, (key, tagged(name, key, frame)));
	}
}

/// Subscribe `video` at `path` on `node`, reading every group in full.
async fn subscribe(
	node: &origin::Producer,
	path: &str,
) -> (moq_net::broadcast::Consumer, mpsc::UnboundedReceiver<Delivery>) {
	let broadcast = (node.consume().follow(path, None).unwrap().available().await)
		.unwrap()
		.unwrap();
	let prefs = track::Subscription::default().with_max(Duration::from_secs(60));
	let sub = broadcast.track("video").unwrap().subscribe(prefs).await.unwrap();
	(broadcast, read(sub))
}

/// One publisher of a broadcast, writing frames tagged with its name.
struct Publisher {
	name: &'static str,
	_origin: origin::Producer,
	route: origin::Route,
	track: track::Producer,
	link: MockPair,
}

impl Publisher {
	/// Publish `path` on a fresh origin `hop`, under `identity` at epoch 0 when given,
	/// pushed to `edge` over a link priced `cost`.
	async fn new(
		name: &'static str,
		hop: u64,
		path: &str,
		identity: Option<&Identity>,
		edge: &origin::Producer,
		cost: u64,
	) -> Self {
		let origin = produce_origin(hop);
		let mut options = origin::RouteOptions::hidden();
		if let Some(identity) = identity {
			options = options.with_identity(identity.clone(), 0);
		}
		let route = origin.route(path, options).unwrap();
		let track = route.broadcast().create_track("video", timed()).unwrap();
		route.announce().unwrap();
		let link = push(&origin, edge, cost).await;
		Self {
			name,
			_origin: origin,
			route,
			track,
			link,
		}
	}

	/// Write group `key` in full.
	fn group(&self, key: u64) {
		let mut group = crate::support::LazyGroup::create(&self.track, key);
		for frame in 0..FRAMES {
			group
				.write_frame(group.at_start(), tagged(self.name, key, frame))
				.unwrap();
		}
		group.finish().unwrap();
	}
}

/// The cost of a backbone link between regions.
const BACKBONE: u64 = 100;

/// What an edge pays for its second core, so its first is preferred.
const SECOND_CORE: u64 = 5;

/// What a route from a publisher pushing to edge `A[0]` costs at edge `B[0]`, through the
/// first core of each region: the push, the edge's first core, the backbone, and the far
/// edge's first core.
const VIA_FIRST_CORES: u64 = 1 + 1 + BACKBONE + 1;

/// Two regions `A` (0) and `B` (1), each with cores `[0]` and `[1]` and edges `[0]` and `[1]`.
struct Regions {
	cores: [[origin::Producer; 2]; 2],
	edges: [[origin::Producer; 2]; 2],
	links: Links,
}

impl Regions {
	/// Every edge dials both cores of its region, `[0]` at cost 1 and `[1]` at
	/// [`SECOND_CORE`], marking them upstream. The cores of a region peer at cost 1, and
	/// core `[i]` of `A` peers with core `[i]` of `B` at [`BACKBONE`].
	async fn new() -> Self {
		let cores = [[10, 11], [20, 21]].map(|hops| hops.map(produce_origin));
		let edges = [[12, 13], [22, 23]].map(|hops| hops.map(produce_origin));
		let mut links = Links::default();
		for region in 0..2 {
			for edge in &edges[region] {
				links.join(edge, origin::Link::Upstream, &cores[region][0], 1, 0).await;
				(links.join(edge, origin::Link::Upstream, &cores[region][1], SECOND_CORE, 0)).await;
			}
			(links.join(&cores[region][0], origin::Link::Peer, &cores[region][1], 1, 0)).await;
		}
		for (a, b) in cores[0].iter().zip(&cores[1]) {
			links.join(a, origin::Link::Peer, b, BACKBONE, 0).await;
		}
		Self { cores, edges, links }
	}

	/// Every relay, cores first.
	fn relays(&self) -> impl Iterator<Item = &origin::Producer> {
		self.cores.iter().chain(&self.edges).flatten()
	}
}

/// A publisher pushes `live` to an edge of `A`, and a reader on an edge of `B` reads it
/// through both regions' first cores. The publisher withdraws it: every relay, the far
/// edge included, sees it end once, with nothing shown before or after.
#[kio::test]
async fn a_far_edge_reads_a_claim_and_sees_its_withdrawal_once() {
	let regions = Regions::new().await;
	let publisher = Publisher::new("P", 1, "live", None, &regions.edges[0][0], 1).await;
	quiesce().await;

	let mut watched = Vec::new();
	for relay in regions.relays() {
		watched.push(Watch::new(relay, "live").await);
	}
	let far = &regions.edges[1][0];
	let (_broadcast, mut rx) = subscribe(far, "live").await;
	publisher.group(0);
	read_group(&mut rx, "P", 0).await;

	let at_far = watched[6].seen();
	assert!(
		matches!(
			at_far.as_slice(),
			[Seen {
				kind: Kind::Start,
				available: true,
				cost: VIA_FIRST_CORES,
				..
			}]
		),
		"the far edge reads through the first cores: {at_far:?}"
	);
	for watch in &mut watched {
		watch.seen();
	}

	publisher.route.withdraw();
	quiesce().await;
	for (relay, watch) in regions.relays().zip(&mut watched) {
		let seen = watch.seen();
		assert_eq!(kinds(&seen), [Kind::End], "relay {}: {seen:?}", relay.node());
	}
}

/// A reader on an edge of `B` reads `live` through the first core of `A`, which then dies.
/// The second core of `A` reaches the publisher's edge on its own, so every relay moves
/// onto a path avoiding the dead core at once: the far edge sees the route updated in
/// place under the same identity, never restarted, ended, or offline, and its reader
/// reads every frame once.
#[kio::test]
async fn losing_a_core_keeps_the_far_edge_reading() {
	let mut regions = Regions::new().await;
	let publisher = Publisher::new("P", 1, "live", None, &regions.edges[0][0], 1).await;
	quiesce().await;

	let far = regions.edges[1][0].clone();
	let mut watch = Watch::new(&far, "live").await;
	let (broadcast, mut rx) = subscribe(&far, "live").await;
	publisher.group(0);
	read_group(&mut rx, "P", 0).await;
	let start = watch.seen();
	assert_eq!(start.len(), 1, "{start:?}");
	assert_eq!(start[0].cost, VIA_FIRST_CORES, "{start:?}");

	let dying = regions.cores[0][0].clone();
	regions.links.kill(&dying);
	land().await;
	publisher.group(1);
	read_group(&mut rx, "P", 1).await;
	quiesce().await;
	publisher.group(2);
	read_group(&mut rx, "P", 2).await;

	let seen = watch.seen();
	assert!(!seen.is_empty(), "the far edge's route moved off the dead core");
	assert!(
		seen.iter()
			.all(|seen| seen.kind == Kind::Update && seen.identity == start[0].identity),
		"updated in place under one identity: {seen:?}"
	);
	assert!(
		seen.last().unwrap().available && seen.last().unwrap().cost > VIA_FIRST_CORES,
		"settled on a longer path: {seen:?}"
	);
	land().await;
	assert!(rx.try_recv().is_err(), "trailing delivery");
	drop(broadcast);
}

/// Two publishers on the two edges of `A` serve `live` under one explicit identity at the
/// same epoch, the first cheaper. A reader on an edge of `B` reads the first's copy until
/// the first becomes unreachable, then reads on through the second's: the far edge keeps
/// one broadcast, sees the route updated in place rather than restarted, and its reader
/// takes the next group from the second with nothing lost or repeated.
#[kio::test]
async fn a_matching_epoch_takes_over_at_the_far_edge() {
	let regions = Regions::new().await;
	let identity = Identity::random();
	let first = Publisher::new("P1", 1, "live", Some(&identity), &regions.edges[0][0], 1).await;
	let second = Publisher::new("P2", 2, "live", Some(&identity), &regions.edges[0][1], 10).await;
	quiesce().await;

	let far = regions.edges[1][0].clone();
	let mut watch = Watch::new(&far, "live").await;
	let (broadcast, mut rx) = subscribe(&far, "live").await;
	first.group(0);
	second.group(0);
	read_group(&mut rx, "P1", 0).await;
	let start = watch.seen();
	assert_eq!(kinds(&start), [Kind::Start], "{start:?}");

	cut(&first.link);
	quiesce().await;
	second.group(1);
	read_group(&mut rx, "P2", 1).await;

	let seen = watch.seen();
	assert!(
		seen.iter()
			.all(|seen| seen.kind == Kind::Update && seen.identity.as_ref() == Some(&identity)),
		"one broadcast, updated in place: {seen:?}"
	);
	assert!(seen.last().is_some_and(|seen| seen.available), "{seen:?}");
	let now = (far.consume().follow("live", None).unwrap().available().await)
		.unwrap()
		.unwrap();
	assert!(now.is_clone(&broadcast), "the far edge kept its broadcast");
	land().await;
	assert!(rx.try_recv().is_err(), "trailing delivery");
	drop((first, second));
}

/// What the CDN's own link between its relays costs, well above the LAN's.
const CDN_INTERNAL: u64 = 10;

/// A local cluster beside a CDN: LAN relays `lan[0]` and `lan[1]` peer at cost 1, and each
/// dials its own CDN relay, `cdn[0]` and `cdn[1]`, marking it upstream, while the CDN's
/// relays peer at [`CDN_INTERNAL`]. Without the down-only flag the CDN would reach itself
/// through the cheaper LAN.
struct Lan {
	cdn: [origin::Producer; 2],
	lan: [origin::Producer; 2],
	links: Links,
}

impl Lan {
	async fn new() -> Self {
		Self::with_uplinks(origin::Link::Upstream).await
	}

	/// [`Self::new`], with each LAN relay marking its CDN link `uplink`.
	async fn with_uplinks(uplink: origin::Link) -> Self {
		let cdn = [30, 31].map(produce_origin);
		let lan = [32, 33].map(produce_origin);
		let mut links = Links::default();
		links.join(&cdn[0], origin::Link::Peer, &cdn[1], CDN_INTERNAL, 0).await;
		links.join(&lan[0], origin::Link::Peer, &lan[1], 1, 0).await;
		for (lan, cdn) in lan.iter().zip(&cdn) {
			links.join(lan, uplink, cdn, 1, 0).await;
		}
		Self { cdn, lan, links }
	}

	/// Every relay, the CDN's first.
	fn relays(&self) -> impl Iterator<Item = &origin::Producer> {
		self.cdn.iter().chain(&self.lan)
	}
}

/// A local publisher on `lan[1]` and a CDN publisher on `cdn[0]`. The LAN partitions, and
/// `lan[0]` reaches the local broadcast through the CDN under the same identity, then
/// moves back onto the LAN in place once it heals. Meanwhile `cdn[1]` reaches the CDN
/// publisher only over the CDN's own expensive link, never through the LAN.
///
/// At the cut `lan[0]` moves onto the route through the CDN at once: its reader's
/// announcement stays. `cdn[0]` reached the local broadcast through `lan[0]`, so it offered
/// it nothing until the cut, and `lan[0]` shows it unavailable until that route lands, here
/// one uplink round trip later. The subscription the closed session carried reads on through the
/// CDN.
#[kio::test]
async fn a_partitioned_lan_reaches_itself_through_the_cdn_and_heals() {
	let mut lan = Lan::new().await;
	let local = Publisher::new("O", 2, "local", None, &lan.lan[1], 1).await;
	let _cdn = Publisher::new("Q", 3, "cdn", None, &lan.cdn[0], 1).await;
	quiesce().await;

	let mut at_cdn = Watch::new(&lan.cdn[1], "cdn").await;
	let mut island = Watch::new(&lan.lan[0], "local").await;
	let (_broadcast, mut rx) = subscribe(&lan.lan[0], "local").await;
	local.group(0);
	read_group(&mut rx, "O", 0).await;
	let start = island.seen();
	assert!(
		matches!(
			start.as_slice(),
			[Seen {
				kind: Kind::Start,
				cost: 2,
				..
			}]
		),
		"over the LAN: {start:?}"
	);
	let identity = start[0].identity.clone();

	let [lan0, lan1] = lan.lan.clone();
	// Give the detour a round trip. Otherwise the coalescing route cursor can
	// receive both updates before the watcher runs at the instant of the cut.
	let uplink = lan.links.between(&lan0, &lan.cdn[0]);
	lan.links.0[uplink]
		.2
		.client_transport
		.set_latency(Duration::from_millis(10));
	let cut_at = kio::clock::now();
	lan.links.cut(&lan0, &lan1);
	quiesce().await;
	let partitioned = island.seen();
	// The local publisher's push, `lan[1]`'s uplink, the CDN's link, and `lan[0]`'s uplink.
	let through_cdn = 1 + 1 + CDN_INTERNAL + 1;
	let [lost, moved] = partitioned.as_slice() else {
		panic!("the island moved once: {partitioned:?}");
	};
	assert!(
		lost.kind == Kind::Update && !lost.available && lost.identity == identity && lost.at == cut_at,
		"unavailable until the CDN's route lands: {partitioned:?}"
	);
	assert!(
		moved.kind == Kind::Update
			&& moved.available
			&& moved.cost == through_cdn
			&& moved.identity == identity
			&& moved.at.saturating_duration_since(cut_at) < DEBOUNCE,
		"through the CDN at once: {partitioned:?}"
	);
	local.group(1);
	read_group(&mut rx, "O", 1).await;

	lan.links.join(&lan0, origin::Link::Peer, &lan1, 1, 0).await;
	quiesce().await;
	let healed = island.seen();
	assert!(
		matches!(
			healed.as_slice(),
			[Seen {
				kind: Kind::Update,
				available: true,
				cost: 2,
				..
			}]
		),
		"back on the LAN in place: {healed:?}"
	);
	local.group(2);
	read_group(&mut rx, "O", 2).await;

	let cdn = at_cdn.seen();
	assert!(
		matches!(cdn.as_slice(), [Seen { kind: Kind::Start, cost, .. }] if *cost == 1 + CDN_INTERNAL),
		"the CDN's own link, throughout: {cdn:?}"
	);
}

/// The CDN's own link costs more than a detour through the LAN, but every route the LAN
/// learned from the CDN is down-only, so `cdn[1]` reaches the CDN publisher over that
/// link, and once it closes shows the broadcast unavailable and lets it go rather than
/// reaching `cdn[0]` through the LAN. The control leaves the LAN's uplinks unmarked: `cdn[1]` then takes the LAN
/// from the start and keeps it when the link closes.
#[kio::test]
async fn the_cdn_never_reaches_itself_through_the_lan() {
	for marked in [true, false] {
		let uplink = if marked {
			origin::Link::Upstream
		} else {
			origin::Link::Peer
		};
		let mut lan = Lan::with_uplinks(uplink).await;
		let _cdn = Publisher::new("Q", 3, "cdn", None, &lan.cdn[0], 1).await;
		quiesce().await;

		let mut watch = Watch::new(&lan.cdn[1], "cdn").await;
		let start = watch.seen();
		// The publisher's push, then the CDN's own link, or the LAN's three links.
		let cost = if marked { 1 + CDN_INTERNAL } else { 1 + 3 };
		assert!(
			matches!(start.as_slice(), [Seen { kind: Kind::Start, cost: c, .. }] if *c == cost),
			"marked {marked}: {start:?}"
		);
		let [cdn0, cdn1] = lan.cdn.clone();
		lan.links.cut(&cdn0, &cdn1);
		quiesce().await;
		let seen = watch.seen();
		let expected: &[Kind] = if marked { &[Kind::Update, Kind::Offline] } else { &[] };
		assert_eq!(kinds(&seen), expected, "marked {marked}: {seen:?}");
		assert!(seen.iter().all(|seen| !seen.available), "marked {marked}: {seen:?}");
	}
}

/// Every request a claim hears, by path.
fn heard(claim: origin::Claim) -> mpsc::UnboundedReceiver<String> {
	let (tx, rx) = mpsc::unbounded();
	kio::clock::sim::spawn(async move {
		while let Some(request) = claim.requested().await {
			if tx.unbounded_send(request.path().to_string()).is_err() {
				return;
			}
		}
	});
	rx
}

/// One origin claims `live` from `lan[1]` and another `live/a` from `cdn[0]`. On every
/// relay a path under `live/a` resolves to the narrower claim and one under `live/b` to
/// the wider, and each request reaches the claim it resolved to.
#[kio::test]
async fn overlapping_wildcards_resolve_to_the_most_specific_claim_everywhere() {
	let lan = Lan::new().await;
	let wide = produce_origin(4);
	let narrow = produce_origin(5);
	let wide_claim = wide.claim("live", origin::RouteOptions::default()).unwrap();
	let narrow_claim = narrow.claim("live/a", origin::RouteOptions::default()).unwrap();
	let (wide_identity, narrow_identity) = (wide_claim.identity(), narrow_claim.identity());
	let mut wide_heard = heard(wide_claim);
	let mut narrow_heard = heard(narrow_claim);
	let _pushes = [push(&wide, &lan.lan[1], 1).await, push(&narrow, &lan.cdn[0], 1).await];
	quiesce().await;

	let mut subscribing = Vec::new();
	for relay in lan.relays() {
		for (under, identity) in [("a", &narrow_identity), ("b", &wide_identity)] {
			let path = format!("live/{under}/{}", relay.node());
			let broadcast = relay.consume().request(path.as_str(), None).await.unwrap();
			assert_eq!(broadcast.info().identity.as_ref(), Some(identity), "{path}");
			// Reading a track sends the request on to the claim.
			let track = broadcast.track("video").unwrap();
			subscribing.push(kio::clock::sim::spawn(
				async move { track.subscribe(None).await.map(drop) },
			));
		}
	}
	land().await;
	let mut wide_paths: Vec<_> = std::iter::from_fn(|| wide_heard.try_recv().ok()).collect();
	let mut narrow_paths: Vec<_> = std::iter::from_fn(|| narrow_heard.try_recv().ok()).collect();
	wide_paths.sort();
	narrow_paths.sort();
	let expected = |under: &str| {
		let mut paths: Vec<_> = (lan.relays())
			.map(|relay| format!("live/{under}/{}", relay.node()))
			.collect();
		paths.sort();
		paths
	};
	assert_eq!(narrow_paths, expected("a"));
	assert_eq!(wide_paths, expected("b"));
	drop(subscribing);
}

/// The contract's accepted cost of one selection per publisher and prefix: a relay whose
/// preferred route is down-only exports nothing, so a neighbour cannot use an exportable
/// route that relay also holds.
///
/// A local publisher on `L1`, whose uplink is `C1`. `L2` reaches it over the LAN at
/// `lan_cost` and through its uplink `C2`, which hears it from `C1`, and `L2` also dials
/// a far CDN relay `C3`, linked to `C2` at 50. At a LAN cost of 13 `L2` prefers the
/// down-only route through `C2` (13 against 14), and `C3` hauls the broadcast across the
/// CDN at 62 although `L2`'s LAN route would reach it at 15. At 11 `L2` prefers the LAN,
/// exports it, and `C3` takes it at 13. Pinned, not endorsed: the epic accepts it, and
/// ranking local peers above a backup uplink avoids it.
#[kio::test]
async fn a_preferred_down_only_route_hides_the_exportable_alternative() {
	for (lan_cost, at_far) in [(13, 1 + 1 + CDN_INTERNAL + 50), (11, 1 + 11 + 1)] {
		let [c1, c2, c3] = [30, 31, 34].map(produce_origin);
		let [l1, l2] = [32, 33].map(produce_origin);
		let mut links = Links::default();
		links.join(&c1, origin::Link::Peer, &c2, CDN_INTERNAL, 0).await;
		links.join(&c2, origin::Link::Peer, &c3, 50, 0).await;
		links.join(&l1, origin::Link::Upstream, &c1, 1, 0).await;
		links.join(&l2, origin::Link::Upstream, &c2, 1, 0).await;
		links.join(&l2, origin::Link::Upstream, &c3, 1, 0).await;
		links.join(&l1, origin::Link::Peer, &l2, lan_cost, 0).await;
		let _local = Publisher::new("O", 2, "local", None, &l1, 1).await;
		quiesce().await;

		let mut watch = Watch::new(&c3, "local").await;
		let seen = watch.seen();
		assert!(
			matches!(seen.as_slice(), [Seen { kind: Kind::Start, cost, .. }] if *cost == at_far),
			"LAN at {lan_cost}: {seen:?}"
		);
	}
}

/// Two local publishers serve `live`, each under its own minted identity: `O1` on `lan[1]`
/// and, priced to stand by, `O2` on `lan[0]`. `O1` becomes unreachable, and every relay
/// moves the path onto `O2`'s identity as a Restart, never as an Update and never through
/// an End.
#[kio::test]
async fn an_epochless_replacement_restarts_everywhere() {
	let lan = Lan::new().await;
	let first = Publisher::new("O1", 6, "live", None, &lan.lan[1], 1).await;
	let second = Publisher::new("O2", 7, "live", None, &lan.lan[0], 10).await;
	quiesce().await;

	let mut watched = Vec::new();
	for relay in lan.relays() {
		let mut watch = Watch::new(relay, "live").await;
		let start = watch.seen();
		assert!(
			matches!(start.as_slice(), [Seen { kind: Kind::Start, .. }]),
			"relay {}: {start:?}",
			relay.node()
		);
		watched.push((watch, start[0].identity.clone()));
	}

	cut(&first.link);
	quiesce().await;
	for (relay, (watch, before)) in lan.relays().zip(&mut watched) {
		let seen = watch.seen();
		let hop = relay.node();
		assert!(
			seen.iter()
				.all(|seen| seen.kind != Kind::End && seen.kind != Kind::Offline),
			"relay {hop}: {seen:?}"
		);
		let restart = seen.iter().position(|seen| seen.kind == Kind::Restart);
		let Some(restart) = restart else {
			panic!("relay {hop}: no restart: {seen:?}");
		};
		assert!(
			seen[restart].available && seen[restart].identity != *before,
			"relay {hop}: {seen:?}"
		);
		assert!(
			seen[restart..]
				.iter()
				.all(|later| later.identity == seen[restart].identity),
			"relay {hop}: {seen:?}"
		);
	}
	drop(second);
}

/// `dialer` dials `acceptor` as an uplink, the way [`join`] does, with the acceptor taking
/// the tokens the dialer presents through the returned requests.
async fn tokened_uplink(dialer: &origin::Producer, acceptor: &origin::Producer) -> (MockPair, auth::Requests) {
	let version = lite07();
	let mut transport = moq_net::transport::memory::Config::default();
	transport.protocol = Some(version.alpn().to_string());
	let (client_transport, server_transport) = support::mock::create_mock_session_pair(transport);
	let dialer = dialer.clone().with_link(origin::Link::Upstream);
	// The acceptor confines the dialer to part of the tree, so it declares no Node ID:
	// the session carries claims, and no routes.
	let acceptor = acceptor.clone();
	let client = moq_net::Client::new()
		.with_versions(version.into())
		.with_publisher(dialer.consume().with_hidden(true))
		.with_subscriber(dialer.clone());
	let server = moq_net::Server::new()
		.with_versions(version.into())
		.with_publisher(acceptor.consume().with_hidden(true))
		.with_subscriber(acceptor);
	let client_fut = async {
		let (session, driver) = (client.connect(now(), client_transport.clone()).await).expect("client handshake");
		spawn(driver);
		session
	};
	let server_fut = async {
		let mut handshake = (server.handshake(now(), server_transport.clone()).await).expect("server handshake");
		let requests = handshake.requests();
		let (session, driver) = handshake.ok().await.expect("server accept");
		spawn(driver);
		(session, requests)
	};
	let (client, (server, requests)) = futures::join!(client_fut, server_fut);
	let pair = MockPair {
		client,
		server,
		client_transport,
		server_transport,
		client_discovery: Some(dialer.consume().routes()),
	};
	(pair, requests)
}

/// A grant of the `publish` prefixes, subscribing to everything and lapsing at `expires`.
fn grant(publish: &[&str], expires: Option<kio::clock::Wall>) -> auth::Grant {
	let mut grant = auth::Grant::all();
	grant.publish = (publish.iter())
		.map(|prefix| Prefix::try_from(*prefix).unwrap())
		.collect::<Prefixes>();
	grant.expires = expires;
	grant
}

/// Whether a route only moved in place: each change an Update that keeps it available.
/// Refiling it under another identity or route prefix is an Update, never a let go.
fn moved(seen: &[Seen]) -> bool {
	seen.iter().all(|seen| seen.kind == Kind::Update && seen.available)
}

/// A LAN relay `L` dials its uplink `C1`, which grants its connection credential publish
/// rights to `local` alone, and `C1` peers with `C2`. A local publisher on `L` serves
/// `local/x`, inside that scope, and `other/z`, outside it. `L` presents a second token
/// that `C1` grants publish rights to `**`, until the token expires and `C1` revokes it.
/// The union crosses the scoped boundary each way: `other/z` appears at both CDN relays
/// once the wide token lands and goes Offline once it expires, as the narrowed floor
/// cannot certify a withdrawal outside `local`. `local/x` only moves in place across both
/// changes, refiled from a qualified identity to a bare one and back with no End or
/// Offline, and still ends when its publisher withdraws it. Widening to the root once
/// let `local/x` go at `C1` while its request reopened above `local`.
#[kio::test]
async fn a_grant_union_crosses_the_scoped_boundary_each_way() {
	let [c1, c2, l] = [30, 31, 32].map(produce_origin);
	let mut links = Links::default();
	links.join(&c1, origin::Link::Peer, &c2, CDN_INTERNAL, 0).await;
	let (uplink, mut requests) = tokened_uplink(&l, &c1).await;
	// The connection credential's grant, set the way a relay sets it: moq-net widens this
	// scope by every grant the acceptor issues, and floors certify only inside it.
	uplink.server.auth().authorize(&grant(&["local"], None));
	let wide_expires = kio::clock::now().saturating_add(Duration::from_secs(30));
	let wide_wall = kio::clock::wall().saturating_add(Duration::from_secs(30));
	kio::clock::sim::spawn(async move {
		let mut held = Vec::new();
		while let Some(request) = requests.next().await {
			match request.token().as_ref() {
				b"wide" => {
					let issued = request.accept(grant(&[""], Some(wide_wall)));
					// Revoking a token's grant once it expires is the acceptor's job.
					kio::clock::sim::spawn(async move {
						kio::clock::sleep_until(wide_expires).await;
						issued.revoke(moq_net::SessionError::Expired, "expired");
					});
				}
				_ => held.push(request.accept(grant(&["local"], None))),
			}
		}
	});
	let publisher = produce_origin(2);
	let inside = publisher.route("local/x", origin::RouteOptions::hidden()).unwrap();
	inside.announce().unwrap();
	let _push = push(&publisher, &l, 1).await;
	quiesce().await;

	let mut watched = Vec::new();
	for relay in [&c1, &c2] {
		watched.push((Watch::new(relay, "local/x").await, Watch::new(relay, "other/z").await));
	}
	for (inside, outside) in &mut watched {
		let (inside, outside) = (inside.seen(), outside.seen());
		assert!(
			matches!(
				inside.as_slice(),
				[Seen {
					kind: Kind::Start,
					available: true,
					..
				}]
			) && outside.is_empty(),
			"scoped: inside {inside:?} outside {outside:?}"
		);
	}

	let wide = uplink.client.auth().add("wide").unwrap();
	wide.answered().await.unwrap();
	// A dialer announcing outside its union closes its session, so `other/z` waits on the
	// wide grant.
	let outside = publisher.route("other/z", origin::RouteOptions::hidden()).unwrap();
	outside.announce().unwrap();
	kio::clock::sleep(Duration::from_secs(5)).await;
	for (inside, outside) in &mut watched {
		let (inside, outside) = (inside.seen(), outside.seen());
		assert!(
			moved(&inside)
				&& matches!(
					outside.as_slice(),
					[Seen {
						kind: Kind::Start,
						available: true,
						..
					}]
				),
			"widened: inside {inside:?} outside {outside:?}"
		);
	}

	// Outside `local` again, `other/z` is let go, unavailable and then Offline, not
	// ended: its publisher never withdrew it.
	kio::clock::sleep_until(wide_expires).await;
	quiesce().await;
	for (inside, outside) in &mut watched {
		let (inside, outside) = (inside.seen(), outside.seen());
		let let_go = (outside.split_last())
			.is_some_and(|(last, held)| last.kind == Kind::Offline && held.iter().all(|seen| !seen.available));
		assert!(
			moved(&inside) && let_go,
			"expired: inside {inside:?} outside {outside:?}"
		);
	}
	assert_eq!(
		uplink.client_transport.close_reason(),
		None,
		"the session outlived the token"
	);

	// Inside the scope the floor still certifies a withdrawal.
	inside.withdraw();
	kio::clock::sleep(Duration::from_secs(1)).await;
	for (inside, outside) in &mut watched {
		let (inside, outside) = (kinds(&inside.seen()), outside.seen());
		assert!(inside == [Kind::End] && outside.is_empty(), "withdrawn: {inside:?}");
	}
	drop((wide, uplink, inside, outside, links));
}

/// A client of `relay` asking it only about what the client's readers watch, with the
/// relay's side of the session counted.
async fn reader(relay: &origin::Producer, client: &origin::Producer) -> (MockPair, Counted) {
	let registry = Registry::new(Default::default());
	let tier = Tier::new(moq_net::Path::from_static("client"));
	let mut options = MockConnectOptions::new(lite07());
	options.server_publish = Some(relay.consume());
	options.client_subscribe = Some(client.clone());
	options.client_discovers_all = false;
	options.server_stats = (registry.tier(tier.clone())).session(SessionInfo::new(moq_net::Path::from_static("")));
	(connect_mock(options).await, Counted { registry, tier })
}

/// The control bytes a relay sent its client.
struct Counted {
	registry: Registry,
	tier: Tier,
}

impl Counted {
	/// The announce bytes sent so far: routes, claims, floors, and their ends.
	fn announced(&self) -> u64 {
		(self.registry.snapshot().control().iter())
			.filter(|(tier, class, _)| *tier == self.tier && *class == Message::Announce)
			.map(|(_, _, bytes)| bytes.tx)
			.sum()
	}
}

/// A reader listing `prefix` on `node`, which is all a client's discovery follows.
struct Listing {
	routes: origin::Routes,
}

impl Listing {
	async fn new(node: &origin::Producer, prefix: &str) -> Self {
		let routes = (node.consume().scope(prefix, &Prefixes::all())).unwrap().routes();
		let listing = Self { routes };
		// The request, its answer, and the initial set.
		kio::clock::sleep(DEBOUNCE).await;
		listing
	}

	/// Each event since the last call, as the path relative to the prefix and its kind.
	fn seen(&mut self) -> Vec<(String, Kind)> {
		let mut seen = Vec::new();
		while let std::task::Poll::Ready(Some(event)) = self.routes.poll_next(&kio::Waiter::noop()) {
			let kind = match event.kind {
				origin::RouteKind::Start => Kind::Start,
				origin::RouteKind::Update => Kind::Update,
				origin::RouteKind::Restart => Kind::Restart,
				origin::RouteKind::End => Kind::End,
				origin::RouteKind::Offline => Kind::Offline,
				kind => panic!("unexpected route kind {kind:?}"),
			};
			seen.push((event.announce.prefix.to_string(), kind));
		}
		seen
	}
}

/// An origin `hop` publishing each of `paths` over its own session to `relay`.
struct Origin {
	node: origin::Producer,
	routes: Vec<origin::Route>,
	link: MockPair,
}

impl Origin {
	async fn new(hop: u64, paths: &[&str], relay: &origin::Producer) -> Self {
		let node = produce_origin(hop);
		let routes = (paths.iter())
			.map(|path| {
				let route = node.route(*path, origin::RouteOptions::hidden()).unwrap();
				route.announce().unwrap();
				route
			})
			.collect();
		let link = push(&node, relay, 1).await;
		Self { node, routes, link }
	}

	/// Announce `path` and withdraw it again, a few times over.
	async fn churn(&self, path: &str) {
		for _ in 0..3 {
			let route = self.node.route(path, origin::RouteOptions::hidden()).unwrap();
			route.announce().unwrap();
			kio::clock::sleep(DEBOUNCE).await;
			route.withdraw();
			kio::clock::sleep(DEBOUNCE).await;
		}
	}
}

/// A relay hears `L`, claiming `live/a` and `vod/l`, and `V`, claiming only `vod/b`, each
/// over its own session. A client lists only `live`. It holds `L`'s route and never `V`'s:
/// `V` churning costs the client no byte. A request outside that interest still resolves
/// through the relay. A Rust client's request discovers its own path, so it names `V`'s
/// node; Node ID 0, the publisher selecting, comes only from other implementations: the
/// native JS claims lanes of `just test interop` cover a relay answering it.
#[kio::test]
async fn a_client_watching_one_prefix_holds_only_the_origins_meeting_it() {
	let relay = produce_origin(1);
	let _l = Origin::new(2, &["live/a", "vod/l"], &relay).await;
	let v = Origin::new(3, &["vod/b"], &relay).await;
	let client = produce_origin(9);
	let (_pair, counted) = reader(&relay, &client).await;
	quiesce().await;
	let mut live = Listing::new(&client, "live").await;
	assert_eq!(live.seen(), [("a".to_string(), Kind::Start)]);

	let before = counted.announced();
	v.churn("vod/c").await;
	assert_eq!(
		counted.announced(),
		before,
		"an origin outside the interest reached the client"
	);

	let broadcast = kio::clock::timeout(HOLD, client.consume().request("vod/b", None))
		.await
		.expect("answered")
		.expect("resolved through the relay");
	assert_eq!(broadcast.info().identity, Some(v.routes[0].identity()));
	assert!(live.seen().is_empty());
}

/// `L` claims `live/a` and `vod/l` at a relay whose client lists `live`, then withdraws
/// `live/a`, its last claim there. Its route to the client ends behind that batch, closed
/// by its floor: the client sees `live/a` End, even where the relay's grant to `L` covers
/// only `live/a` and `vod`, since the relay asks `L` for everything and refuses only what
/// the grant does not cover, so `L`'s floor certifies the withdrawal. Either way `L`'s
/// later churn under `vod` costs the client nothing, so the route is gone.
#[kio::test]
async fn an_origin_leaving_the_interest_ends_its_route_by_its_floor() {
	for (scoped, gone) in [(false, Kind::End), (true, Kind::End)] {
		let relay = produce_origin(1);
		let l = Origin::new(2, &["live/a", "vod/l"], &relay).await;
		if scoped {
			let mut grant = auth::Grant::default();
			grant.publish = [Prefix::try_from("live/a").unwrap(), Prefix::try_from("vod").unwrap()]
				.into_iter()
				.collect();
			l.link.server.auth().authorize(&grant);
		}
		let client = produce_origin(9);
		let (_pair, counted) = reader(&relay, &client).await;
		quiesce().await;
		let mut live = Listing::new(&client, "live").await;
		assert_eq!(live.seen(), [("a".to_string(), Kind::Start)], "scoped {scoped}");

		l.routes[0].withdraw();
		kio::clock::sleep(DEBOUNCE).await;
		assert_eq!(live.seen(), [("a".to_string(), gone)], "scoped {scoped}");

		let before = counted.announced();
		l.churn("vod/m").await;
		assert_eq!(
			counted.announced(),
			before,
			"scoped {scoped}: the route outlived the interest"
		);
	}
}

/// Claim `prefix` on `relay` through a handle granted only `granted`, under `identity` at
/// `epoch`, answering each request with a `video` track. Yields each path requested.
fn serve_claim(
	relay: &origin::Producer,
	granted: &str,
	prefix: &str,
	identity: &Identity,
	epoch: u64,
) -> (origin::Claim, mpsc::UnboundedReceiver<String>) {
	let prefixes: Prefixes = [Prefix::try_from(granted).unwrap()].into_iter().collect();
	let options = origin::RouteOptions::default().with_identity(identity.clone(), epoch);
	let claim = relay.scope("", &prefixes).unwrap().claim(prefix, options).unwrap();
	let handler = claim.clone();
	let identity = identity.clone();
	let (tx, rx) = mpsc::unbounded();
	kio::clock::sim::spawn(async move {
		let mut routes = Vec::new();
		while let Some(request) = handler.requested().await {
			_ = tx.unbounded_send(request.path().to_string());
			let options = origin::RouteOptions::hidden().with_identity(identity.clone(), epoch);
			let route = request.route(options).unwrap();
			let track = route.broadcast().create_track("video", timed()).unwrap();
			route.announce().unwrap();
			routes.push((route, track));
		}
	});
	(claim, rx)
}

/// Accept every token `requests` carries with a grant of `publish`.
fn accept(mut requests: auth::Requests, publish: &'static [&'static str]) {
	kio::clock::sim::spawn(async move {
		let mut held = Vec::new();
		while let Some(request) = requests.next().await {
			held.push(request.accept(grant(publish, None)));
		}
	});
}

/// `C1` serves epoch 1 of a claim of `src`, granted only `src/a`, so it files the claim
/// there. Epoch 2 reaches relay `Y` from a confined publisher, and `X` adopts it across a
/// scoped grant from `Y`. The publisher drops: `Y` shows epoch 2 unavailable for the
/// debounce, and `X` restates its copy unavailable. `C1` peers with `X` meanwhile, so its
/// router holds epoch 2 only unavailable, which blocks the tier of `src/a/b`, while its
/// origin, never handed a way to epoch 2, holds only epoch 1. A confined reader `D` of `C1`,
/// told nothing of a run it first saw unavailable, asks for `src/a/b` pinning the identity
/// and naming no node: `C1` refuses it rather than serve the superseded epoch. Once the
/// debounce lets epoch 2 go, a request resolves epoch 1 again.
#[kio::test]
async fn a_blocked_tier_refuses_a_reader_naming_no_node() {
	let [c1, x, y, d] = [30, 40, 41, 32].map(produce_origin);
	let identity = Identity::random();
	let (_older, mut asked) = serve_claim(&c1, "src/a", "src", &identity, 1);
	let publisher = produce_origin(2);
	let _newer = serve_claim(&publisher, "", "src", &identity, 2);
	let (pushed, requests) = tokened_uplink(&publisher, &y).await;
	pushed.server.auth().authorize(&grant(&["src"], None));
	accept(requests, &["src"]);
	let (adopted, requests) = tokened_uplink(&x, &y).await;
	adopted.server.auth().authorize(&grant(&[], None));
	accept(requests, &[]);
	// Readers on both relays keep the claim asked for.
	let _listings = [Listing::new(&y, "src").await, Listing::new(&x, "src").await];
	quiesce().await;
	let mut watch = Watch::new(&x, "src").await;
	let shown = watch.seen();
	assert!(
		matches!(
			shown.as_slice(),
			[Seen {
				kind: Kind::Start,
				available: true,
				..
			}]
		),
		"{shown:?}"
	);

	cut(&pushed);
	land().await;
	let mut links = Links::default();
	links.join(&c1, origin::Link::Peer, &x, 1, 0).await;
	let (reader, requests) = tokened_uplink(&d, &c1).await;
	reader.server.auth().authorize(&grant(&[], None));
	accept(requests, &[]);
	land().await;
	let shown = watch.seen();
	assert!(
		matches!(
			shown.as_slice(),
			[Seen {
				kind: Kind::Update,
				available: false,
				..
			}]
		),
		"epoch 2 is held unavailable: {shown:?}"
	);

	let broadcast = (d.consume().request("src/a/b", identity.clone()).await).unwrap();
	let track = broadcast.track("video").unwrap();
	let subscribing = kio::clock::sim::spawn(async move { track.subscribe(None).await.map(drop) });
	land().await;
	assert!(watch.seen().is_empty(), "still within the debounce");
	assert!(asked.try_recv().is_err(), "the superseded epoch served a blocked tier");
	drop(subscribing);

	quiesce().await;
	let broadcast = (d.consume().request("src/a/c", identity.clone()).await).unwrap();
	let subscribed = kio::clock::timeout(
		Duration::from_secs(5),
		broadcast.track("video").unwrap().subscribe(None),
	);
	subscribed
		.await
		.expect("hung")
		.expect("epoch 1 serves once epoch 2 is gone");
	assert_eq!(asked.try_recv().ok().as_deref(), Some("src/a/c"));
	drop((links, reader, adopted));
}

/// C1 learns epoch 2 over an upstream link. Its other upstream D sees only the
/// older local claim and asks without naming a node. C1 must not serve epoch 1.
#[kio::test]
async fn an_epoch_hidden_from_the_asker_blocks_a_request_naming_no_node() {
	let [c1, x, d] = [30, 40, 32].map(produce_origin);
	let identity = Identity::random();
	let (_older, mut asked) = serve_claim(&c1, "src/a", "src", &identity, 1);
	let (_newer, mut fresh) = serve_claim(&x, "", "src", &identity, 2);
	let (reader, requests) = tokened_uplink(&c1, &d).await;
	reader.server.auth().authorize(&grant(&["src"], None));
	accept(requests, &["src"]);
	let mut listing = Listing::new(&d, "").await;
	assert_eq!(listing.seen(), [("src/a".into(), Kind::Start)]);
	let _uplink = join(&c1, origin::Link::Upstream, &x, 1, 0).await;
	quiesce().await;

	let local = c1.consume().request("src/a/local", identity.clone()).await.unwrap();
	local.track("video").unwrap().subscribe(None).await.unwrap();
	assert_eq!(fresh.try_recv().ok().as_deref(), Some("src/a/local"));

	assert!(listing.seen().is_empty());
	let broadcast = d.consume().request("src/a/b", identity).await.unwrap();
	let track = broadcast.track("video").unwrap();
	let subscribing = kio::clock::sim::spawn(async move { track.subscribe(None).await.map(drop) });
	quiesce().await;
	assert!(asked.try_recv().is_err(), "the superseded epoch served the asker");
	assert!(fresh.try_recv().is_err(), "C1 forwarded between upstreams");
	drop(subscribing);
}
