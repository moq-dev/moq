//! Outbound federation under churn, swept over broadcasts and readers.
//!
//! A local relay publishes `broadcasts` broadcasts over one uplink to a CDN core relay,
//! peered with a CDN edge relay where `readers` viewers, each on its own session, read the
//! first of them. Two kinds of churn repeat on that mesh:
//!
//! - reconnect: every viewer opens a new session into the same origin and closes the old
//!   one, as a reconnecting client does, while it keeps reading.
//! - uplink: the local relay's uplink is cut, held down, and restored, so it redials.
//!
//! Once each cycle settles, every viewer must have read on, and each relay's stats and
//! origin give what it holds and what the cycle cost: origins and broadcasts (broadcasts its
//! stats track, routes its origin shows) apart from peers and readers (sessions,
//! subscriptions).
//! What a relay holds must match the mesh, never the churn so far, and each cycle's cost is
//! bounded by the mesh alone: the CDN asks the local relay for the track at most once per
//! cycle however many viewers read it, and a viewer's reconnect reaches no relay's
//! sessions or routes past the edge.

use std::collections::BTreeSet;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::time::Duration;

use moq_net::origin;
use moq_relay::cluster;
use moq_relay::sim::Net;

use super::{Publisher, client, lan, publish, relay, relay_with_dial, subscriptions, uplink, viewer};
use crate::memory;

/// The large end of the broadcasts axis.
const BROADCASTS: usize = 16;

/// The large end of the readers axis.
const READERS: usize = 8;

/// Cycles of each kind of churn per shape.
const CYCLES: usize = 3;

/// How long the mesh gets to settle after each cycle: past the uplink's redial, and long
/// enough to see every viewer read on.
const WINDOW: Duration = Duration::from_secs(2);

/// How long a cut uplink stays down before it may redial.
const OUTAGE: Duration = Duration::from_millis(500);

/// The broadcast every viewer reads, as a relay names it and as a viewer rooted at the
/// tenant does.
const READ: (&str, &str) = ("tenant-a/b0", "b0");

/// What a relay holds once the mesh settles.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct Held {
	/// Broadcasts its stats track under the tenant: origins and broadcasts.
	broadcasts: usize,
	/// Routes its origin shows under the tenant, available or not.
	routes: usize,
	/// Announces its stats hold open for the tenant's broadcasts, both roles. Unlike the
	/// per-path counts, an announce a churned session left open adds to it.
	announced: u64,
	/// Sessions connected: peers and readers.
	sessions: u64,
	/// Subscriptions it serves to the broadcast every viewer reads.
	subscriptions: u64,
}

impl Held {
	fn of(cluster: &cluster::Cluster) -> Self {
		let mut report = moq_net::stats::Report::default();
		cluster.stats.report(&mut report, kio::clock::now());
		let tenant = report
			.traffic
			.iter()
			.filter(|entry| !entry.closed && entry.path.as_str().starts_with("tenant-a/"));
		let broadcasts = tenant
			.clone()
			.map(|entry| entry.path.as_str())
			.collect::<BTreeSet<_>>()
			.len();
		let announced = tenant
			.map(|entry| held_announces(&entry.publisher) + held_announces(&entry.subscriber))
			.sum();
		let sessions = report.sessions.iter().map(|entry| entry.presence.active()).sum();
		Self {
			broadcasts,
			routes: routes(&cluster.origin),
			announced,
			sessions,
			subscriptions: subscriptions(cluster, READ.0),
		}
	}
}

/// The announcements `traffic` still holds.
fn held_announces(traffic: &moq_net::stats::Traffic) -> u64 {
	traffic.announces_started - traffic.announces_ended
}

/// The routes `origin` shows under the tenant.
fn routes(origin: &origin::Producer) -> usize {
	let mut changes = origin.consume().routes();
	let mut shown = BTreeSet::new();
	while let Some(event) = changes.try_next() {
		let path = event.announce.prefix.as_str().to_string();
		match event.kind {
			origin::RouteKind::End => shown.remove(&path),
			_ => shown.insert(path),
		};
	}
	shown.iter().filter(|path| path.starts_with("tenant-a/")).count()
}

/// What a relay did, cumulative over its life.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
struct Work {
	/// Sessions it connected.
	sessions: u64,
	/// Announcements received from peers.
	received: u64,
	/// Announcements sent to peers and viewers.
	sent: u64,
	/// Subscriptions it served.
	subscribed: u64,
	/// Control messages it sent and received.
	control: u64,
}

impl Work {
	fn of(cluster: &cluster::Cluster) -> Self {
		let snapshot = cluster.stats.snapshot();
		let mut work = Self::default();
		for (_, role, traffic) in snapshot.traffic() {
			if role == moq_net::stats::Role::Publisher {
				work.sent += traffic.announces_started;
				work.subscribed += traffic.subscriptions_started;
			} else {
				work.received += traffic.announces_started;
			}
		}
		for (_, presence) in snapshot.sessions() {
			work.sessions += presence.sessions_started;
		}
		for (_, _, totals) in snapshot.control() {
			work.control += totals.tx_messages + totals.rx_messages;
		}
		work
	}

	/// What happened between `before` and this.
	fn since(self, before: Self) -> Self {
		Self {
			sessions: self.sessions - before.sessions,
			received: self.received - before.received,
			sent: self.sent - before.sent,
			subscribed: self.subscribed - before.subscribed,
			control: self.control - before.control,
		}
	}
}

/// A client reading [`READ`] at the edge through its own origin, over one session at a time.
///
/// It subscribes again whenever its subscription fails, as an application does: the
/// relay ends it `Unroutable` once no route reaches the broadcast, which a cut sole uplink
/// does. A clean end of the track never comes, since the publisher never finishes it.
struct Viewer {
	name: String,
	origin: origin::Producer,
	session: moq_tokio::Connection,
	/// Groups read so far.
	groups: Arc<AtomicU64>,
	/// Subscriptions opened so far.
	subscribed: Arc<AtomicU64>,
	/// Set if the track ever ended cleanly.
	ended: Arc<AtomicBool>,
	reading: kio::clock::sim::JoinHandle<()>,
}

impl Drop for Viewer {
	fn drop(&mut self) {
		self.reading.abort();
	}
}

/// How long a viewer waits after a failed subscription before it asks again.
const RETRY: Duration = Duration::from_millis(100);

impl Viewer {
	async fn new(net: &Net, dialer: &moq_tokio::Client, name: String) -> Self {
		let origin = moq_relay::sim::origin();
		let session = viewer(net, dialer, "edge", origin.clone()).await;
		let (groups, subscribed, ended) = <(Arc<AtomicU64>, Arc<AtomicU64>, Arc<AtomicBool>)>::default();
		let reading = kio::clock::sim::spawn(read(
			origin.consume(),
			groups.clone(),
			subscribed.clone(),
			ended.clone(),
		));
		Self {
			name,
			origin,
			session,
			groups,
			subscribed,
			ended,
			reading,
		}
	}

	/// Open a new session into the same origin, then close the old one.
	async fn reconnect(&mut self, net: &Net, dialer: &moq_tokio::Client) {
		let next = viewer(net, dialer, "edge", self.origin.clone()).await;
		drop(std::mem::replace(&mut self.session, next));
	}
}

/// Read [`READ`] through `origin` from the live edge, subscribing again after each failure.
async fn read(origin: origin::Consumer, groups: Arc<AtomicU64>, subscribed: Arc<AtomicU64>, ended: Arc<AtomicBool>) {
	let subscription = moq_net::track::Subscription::default().with_ranges([moq_net::track::Range::from(
		moq_net::track::Start::Live {
			min: Some(Duration::from_secs(1)),
			max: Some(Duration::from_secs(1)),
		},
	)]);
	loop {
		let Ok(Some(broadcast)) = origin.follow(READ.1, None).expect("follow").available().await else {
			kio::clock::sleep(RETRY).await;
			continue;
		};
		let track = broadcast.track("video").expect("track handle");
		let Ok(mut track) = track.subscribe(subscription.clone()).await else {
			kio::clock::sleep(RETRY).await;
			continue;
		};
		subscribed.fetch_add(1, Ordering::Relaxed);
		loop {
			match track.recv_group().await {
				Ok(Some(mut group)) => {
					if let Ok(Some(_)) = group.read_frame().await {
						groups.fetch_add(1, Ordering::Relaxed);
					}
				}
				Ok(None) => {
					ended.store(true, Ordering::Relaxed);
					return;
				}
				Err(_) => break,
			}
		}
	}
}

/// Let the mesh settle, then require every viewer to have read on through it.
async fn settle(viewers: &[Viewer], step: &str) {
	let before: Vec<_> = viewers
		.iter()
		.map(|viewer| viewer.groups.load(Ordering::Relaxed))
		.collect();
	kio::clock::sleep(WINDOW).await;
	for (viewer, before) in viewers.iter().zip(before) {
		assert!(
			!viewer.ended.load(Ordering::Relaxed),
			"{step}: {}'s track ended",
			viewer.name
		);
		assert!(
			viewer.groups.load(Ordering::Relaxed) > before,
			"{step}: {} read nothing",
			viewer.name
		);
	}
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Churn {
	Reconnect,
	Uplink,
}

/// What one cycle of churn cost.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct Cycle {
	kind: Churn,
	edge: Work,
	core: Work,
	local: Work,
	/// Subscriptions the viewers opened again, summed over them.
	resubscribed: u64,
}

/// Every cycle of one shape, in order.
async fn sweep(broadcasts: usize, readers: usize) -> Vec<Cycle> {
	let shape = format!("{broadcasts} broadcasts, {readers} readers");
	let net = Net::new();
	let core = relay(&net, "core", vec![]).await;
	let edge = relay(&net, "edge", vec![lan(&net, "core")]).await;
	// A short-lived session carries backoff into the next cut. The default cap
	// exceeds WINDOW, so give the simulated uplink at most one outage's worth
	// of backoff, leaving the rest of WINDOW for every reader to make progress.
	let mut dial = moq_tokio::connect::Config::default();
	dial.backoff.max = Some(OUTAGE.into());
	let local = relay_with_dial(&net, "local", vec![uplink(&net, "core")], dial).await;
	let _publishers: Vec<Publisher> = (0..broadcasts)
		.map(|index| publish(&local.origin, &format!("tenant-a/b{index}")))
		.collect();
	// Every viewer dials from one host, which no churn cuts.
	let dialer = client(&net, "viewers");
	let mut viewers = Vec::with_capacity(readers);
	for index in 0..readers {
		viewers.push(Viewer::new(&net, &dialer, format!("viewer{index}")).await);
	}
	settle(&viewers, &shape).await;

	// Each broadcast crosses local -> core -> edge, counted at both ends of each hop.
	// The edge also announces the one broadcast each viewer reads on its own session.
	let mesh = [
		(
			"edge",
			&edge,
			Held {
				broadcasts,
				routes: broadcasts,
				announced: broadcasts as u64 + readers as u64,
				sessions: readers as u64 + 1,
				subscriptions: readers as u64,
			},
		),
		(
			"core",
			&core,
			Held {
				broadcasts,
				routes: broadcasts,
				announced: 2 * broadcasts as u64,
				sessions: 2,
				subscriptions: 1,
			},
		),
		(
			"local",
			&local,
			Held {
				broadcasts,
				routes: broadcasts,
				announced: broadcasts as u64,
				sessions: 1,
				subscriptions: 1,
			},
		),
	];
	let held = |step: &str| {
		for (name, relay, held) in &mesh {
			assert_eq!(Held::of(relay), *held, "{step}: what {name} holds");
		}
	};
	held(&shape);

	let subscribed = |viewers: &[Viewer]| -> u64 {
		viewers
			.iter()
			.map(|viewer| viewer.subscribed.load(Ordering::Relaxed))
			.sum()
	};
	let mut cycles = Vec::new();
	for kind in [Churn::Reconnect, Churn::Uplink] {
		for cycle in 0..CYCLES {
			let step = format!("{shape}, {kind:?} cycle {cycle}");
			let before = [Work::of(&edge), Work::of(&core), Work::of(&local)];
			let resubscribed = subscribed(&viewers);
			match kind {
				Churn::Reconnect => {
					for viewer in &mut viewers {
						viewer.reconnect(&net, &dialer).await;
					}
				}
				Churn::Uplink => {
					net.link_down("local", "core");
					kio::clock::sleep(OUTAGE).await;
					net.link_up("local", "core");
				}
			}
			settle(&viewers, &step).await;
			// Whatever churned before, each relay holds what it did at rest.
			held(&step);
			cycles.push(Cycle {
				kind,
				edge: Work::of(&edge).since(before[0]),
				core: Work::of(&core).since(before[1]),
				local: Work::of(&local).since(before[2]),
				resubscribed: subscribed(&viewers) - resubscribed,
			});
		}
	}
	cycles
}

/// Sweep one shape, print what each cycle cost, and hold each cycle to what the mesh
/// bounds it by.
async fn bounded<const BROADCASTS: usize, const READERS: usize>() {
	let (broadcasts, readers) = (BROADCASTS as u64, READERS as u64);
	let name = format!("{broadcasts} broadcasts, {readers} readers");
	let cycles = sweep(BROADCASTS, READERS).await;
	for cycle in &cycles {
		println!(
			"{name} {:?}: resubscribed {}\n  edge  {:?}\n  core  {:?}\n  local {:?}",
			cycle.kind, cycle.resubscribed, cycle.edge, cycle.core, cycle.local
		);
	}
	for cycle in cycles.iter().filter(|cycle| cycle.kind == Churn::Reconnect) {
		// Each viewer's new session takes its subscription over without a break. The edge
		// asks the core again at most once for the track, when its only reader moved, and
		// so does the core of the local relay; nothing else reaches past the edge.
		assert_eq!(cycle.resubscribed, 0, "{name}: a reconnect broke a subscription");
		assert_eq!(cycle.edge.sessions, readers, "{name}: reconnect sessions at the edge");
		assert_eq!(
			cycle.edge.subscribed, readers,
			"{name}: reconnect subscriptions at the edge"
		);
		for (relay, work) in [("core", cycle.core), ("local", cycle.local)] {
			assert!(work.subscribed <= 1, "{name}: a reconnect asked {relay} per viewer");
			assert_eq!(
				(work.sessions, work.received, work.sent),
				(0, 0, 0),
				"{name}: a viewer's reconnect reached {relay}'s sessions or broadcasts"
			);
		}
	}
	for cycle in cycles.iter().filter(|cycle| cycle.kind == Churn::Uplink) {
		// The uplink redials once and its broadcasts each arrive at the core once, and at the
		// edge at most once. Each viewer subscribes again at most once, the edge asks the
		// core at most once, and the core asks the local relay for the track once.
		assert!(cycle.resubscribed <= readers, "{name}: a viewer subscribed again twice");
		assert_eq!(cycle.core.sessions, 1, "{name}: the uplink's sessions at the core");
		assert_eq!(
			cycle.core.received, broadcasts,
			"{name}: broadcasts arriving at the core"
		);
		assert!(cycle.core.subscribed <= 1, "{name}: the edge asked the core per viewer");
		assert!(
			cycle.edge.received <= broadcasts,
			"{name}: a broadcast arrived at the edge twice"
		);
		assert_eq!(cycle.edge.sessions, 0, "{name}: the edge redialed");
		assert_eq!(
			cycle.local.subscribed, 1,
			"{name}: the core asked for the track other than once"
		);
		assert_eq!(cycle.local.sessions, 0, "{name}: the local relay accepted a session");
	}
}

/// One broadcast, one reader: the baseline both axes grow from.
#[test]
fn churn_one_broadcast_one_reader() {
	memory::run(bounded::<1, 1>);
}

/// Broadcasts grow alone.
#[test]
fn churn_many_broadcasts() {
	memory::run(bounded::<BROADCASTS, 1>);
}

/// Readers grow alone: none of them reaches past the edge.
#[test]
fn churn_many_readers() {
	memory::run(bounded::<1, READERS>);
}

/// Both axes at once.
#[test]
fn churn_many_broadcasts_and_readers() {
	memory::run(bounded::<BROADCASTS, READERS>);
}

/// With default backoff this seed spends the second viewer window waiting for a redial.
#[test]
fn readers_resume_after_extended_backoff() {
	memory::run_seeded(2044378211076093401, bounded::<1, READERS>);
}
