//! Random schedules of faults against a cluster of relays over QUIC on kio's simulator.
//!
//! Each case meshes two or three relays, each serving a moq-tokio [`Server`](moq_tokio::Server)
//! on a simulated host, with two broadcasts and four clients to each: its publisher, a live
//! reader, a reader of every group in order, and one that fetches what it missed. A schedule
//! then partitions links, collapses their bandwidth behind a deep queue, restarts relays, and
//! makes clients vanish, at random and overlapping. Throughout:
//!
//! - nothing panics, and every datagram keeps to QUIC's
//!   [`Rules`](moq_tokio::quic::driver::sim::Rules);
//! - a group is read whole as written under its identity, or ends in an error, and a track ends
//!   only once its publisher ends it;
//! - an ordered reader is told of every group it misses, a live one gets nothing past its budget,
//!   and a fetching one ends up with every group;
//! - a reader gets every group in time, except from the start of a fault on its own flow
//!   until its recovery time past its end, so one broadcast's faults never disturb another's;
//! - a relay routes around a cut peer link before its session idles out.
//!
//! Then every client leaves, each relay's tables return to what they were before the first
//! joined, and once the relays stop too no timer stays armed.
//!
//! Every case runs twice, by what the relays' links to each other run ([`Mesh`]): plain moq-lite-07,
//! and kixel links, whose loops of three relays end too. Clients speak moq-lite-07 either way.
//!
//! Each case runs through [`Replay`](kio::clock::sim::Replay), so its seed replays it exactly,
//! and a failure shrinks to its shortest schedule. The merge gate runs [`GATE`] fixed cases;
//! `just test fault-schedules` sweeps fresh ones, as Nightly does. `MOQ_FAULT_SEED`,
//! `MOQ_FAULT_CASE` and `MOQ_FAULT_CASES` pick them, and the recipe takes one mesh by its protocol in
//! `MOQ_FAULT_MESH`. Rerun the command a failure prints with
//! `RUST_LOG=faults,moq_relay=debug` for its story.

use std::{
	cell::OnceCell,
	collections::BTreeMap,
	sync::atomic::{AtomicU64, Ordering},
	time::Duration,
};

use kio::clock::sim::{Assertions, Replay};
use proptest::test_runner::{Config, RngAlgorithm, TestCaseError, TestError, TestRng, TestRunner};

mod client;
mod ledger;
mod schedule;
mod world;

use client::Stop;
use schedule::{Case, Role};
use world::{Mesh, Tables, World};

/// How long a silent peer, or a dial, is waited for, short of the defaults so a schedule fits
/// more.
const IDLE: Duration = Duration::from_secs(2);
/// How often a quiet peer is probed. Twice this makes it stale, well before [`IDLE`].
const PING: Duration = Duration::from_millis(250);
/// How long a relay keeps an idle group.
const CACHE: Duration = Duration::from_secs(2);
/// How long moq-net keeps a track nobody reads, with its newest group, whatever [`CACHE`] is.
const LINGER: Duration = Duration::from_secs(30);

/// Each broadcast writes a group this often, of [`FRAMES`] frames of [`FRAME`] bytes: 256 kbit/s.
const INTERVAL: Duration = Duration::from_millis(500);
const FRAMES: usize = 4;
const FRAME: usize = 4_000;

/// Every path's bytes per second: 100 Mbit/s, far above the media.
const HEALTHY: u64 = 12_500_000;
/// A collapsed path's: 64 kbit/s, a quarter of one broadcast.
const COLLAPSED: u64 = 8_000;
/// How much of a path's traffic waits at its bottleneck before it drops.
const QUEUE: Duration = Duration::from_millis(500);

/// How far behind the live edge a live reader still wants a group.
const BUDGET: Duration = Duration::from_secs(1);
/// How long after its last frame a group may reach an undisturbed reader: twice [`INTERVAL`],
/// so a stall never hides behind the next group.
const LATE: Duration = Duration::from_secs(1);
/// How long a full collapsed [`QUEUE`] holds a datagram: the queue, then the one of up to 1500
/// bytes on the wire.
const DRAIN: Duration = QUEUE.saturating_add(Duration::from_millis(1_500 * 1_000 / COLLAPSED));
/// How long after a fault heals until its flow is whole again: [`IDLE`] to notice a dead
/// connection, as long again for a dial begun into the fault to give up, and [`LATE`] for the
/// redial, announcement and subscription.
const RECOVERY: Duration = Duration::from_secs(5);
/// [`RECOVERY`] in a schedule with a collapse. A dead connection then takes up to three probe
/// timeouts to notice (RFC 9000 section 10.1), and a round trip that jumps to two full [`QUEUE`]s
/// and the datagrams ahead of it, about 1.3 seconds, stretches those to 10 seconds.
const COLLAPSE_RECOVERY: Duration = Duration::from_secs(13);

/// Cases the merge gate runs.
const GATE: u64 = 2;
/// Cases past which a sweep must have reached every one of [`SITES`]. The rarest, a detour, takes
/// about one case in 100.
const COVERED: u64 = 2048;

/// New failures past which a sweep stops: shrinking each leaves its replays on disk, and a break
/// this common needs no more.
const ENOUGH: u64 = 8;

/// The failures the product is known to have. A sweep counts and prints them, and fails only past
/// [`TOLERATED`] of one. A known failure still ends its own schedule, whose later checks never run.
/// Delete each with its issue.
///
/// A livelock names only the session's end that spun, so either end's may be the other's bug.
const KNOWN: [Known; 2] = [
	Known {
		text: "a routing loop across three relays ends with its routes",
		issue: "https://github.com/moq-dev/moq/issues/13406",
		// Only a link tells a relay the path its tracks come through.
		meshes: &[Mesh::Lite07],
	},
	Known {
		text: "livelock: the task spawned at rs/moq-tokio/src/server.rs",
		issue: "https://github.com/moq-dev/moq/issues/13131",
		meshes: &[Mesh::Lite07, Mesh::Kixel],
	},
];

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
struct Known {
	/// What a failure of its says.
	text: &'static str,
	/// The issue to fix it.
	issue: &'static str,
	/// Which have it. Any other's failure is new.
	meshes: &'static [Mesh],
}

impl Known {
	/// The one a schedule over `mesh` that broke as `failure` says ran into.
	fn find(mesh: Mesh, failure: &str) -> Option<Self> {
		(KNOWN.into_iter()).find(|known| known.meshes.contains(&mesh) && failure.contains(known.text))
	}
}

/// One schedule in this many may hit a [`KNOWN`] failure, over three times as many as hit the
/// most common one. A run of fewer, as the merge gate's or one case's, tolerates none.
const TOLERATED: u64 = 32;

/// What the schedules exist to reach.
const SITES: [&str; 12] = [
	"a partition healed before the idle timeout",
	"a partition outlived the idle timeout",
	"a collapsed link overflowed its queue",
	"a relay restarted",
	"a client was replaced",
	"a broadcast went offline",
	"a group was reset partway",
	"a missed group was fetched",
	"a reader saw its track end",
	"a cut peer link had a detour",
	"a group was graded",
	"a schedule left a flow undisturbed",
];

/// Run one schedule over `mesh` to its end, returning how many groups reached an undisturbed reader.
async fn run(mesh: Mesh, case: Case) -> u64 {
	let _log = log();
	let world = World::start(mesh, case).await;
	kio::clock::sleep(RECOVERY / 2).await;
	let before = world.tables();
	let protocols = world.protocols();
	kio::sim_always!(
		!protocols.is_empty() && protocols.iter().all(|protocol| protocol == mesh.protocol()),
		"every link between relays runs what the mesh does",
		"{protocols:?} over {mesh:?}"
	);

	for client in world.case.clients() {
		world.join(client);
	}
	futures::future::join_all((0..world.case.faults.len()).map(|index| world.clone().inject(index))).await;
	// Everything recovers, then delivers undisturbed a while.
	kio::clock::sleep(world.case.recovery() + 3 * LATE).await;
	let case = world.happened();

	// Publishers end their tracks, then the readers leave having seen it.
	let mut slots = world.slots.take();
	let publishers: Vec<_> = slots
		.extract_if(.., |client, _| client.role == Role::Publisher)
		.collect();
	futures::future::join_all(publishers.into_iter().map(|(_, slot)| slot.stop(Stop::End))).await;
	futures::future::join_all(slots.into_values().map(|slot| slot.stop(Stop::End))).await;
	let graded = world.ledger.check(&case);
	kio::sim_sometimes!(graded > 0, "a group was graded");
	for client in case.clients().filter(|client| client.role != Role::Publisher) {
		let calm = case.disturbed(client).len() == 1;
		kio::sim_sometimes!(calm, "a schedule left a flow undisturbed");
	}

	// A vanished client's session idles out, then the tracks it left behind linger.
	kio::clock::sleep(IDLE + LINGER + 2 * CACHE + LATE).await;
	let after = world.tables();
	// Apart from the check below, so that only this loop is [`KNOWN`].
	kio::sim_always!(
		!Tables::ringed(&before, &after),
		"a routing loop across three relays ends with its routes",
		"{after:#?} from {before:#?}"
	);
	kio::sim_always!(
		!Tables::looped(&before, &after),
		"a routing loop ends with its routes",
		"{after:#?} from {before:#?}"
	);
	kio::sim_always!(
		after == before,
		"a quiet relay's tables return to their baseline",
		"{after:#?} from {before:#?}"
	);

	world.stop().await;
	kio::clock::sim::idle().await;
	let held = world.held();
	kio::sim_always!(held == 0, "a stopped relay lets go of its cache", "{held} still held");
	graded
}

/// Log what `RUST_LOG` selects to the replica's log, at simulated times, the schedule itself
/// under the target [`EVENTS`].
fn log() -> Option<tracing::subscriber::DefaultGuard> {
	use tracing_subscriber::{filter::Targets, layer::SubscriberExt as _};

	let targets: Targets = std::env::var("RUST_LOG").ok()?.parse().expect("RUST_LOG");
	let format = tracing_subscriber::fmt()
		.with_ansi(false)
		.with_max_level(tracing::Level::TRACE)
		.with_timer(SimTime)
		.with_writer(std::io::stderr);
	Some(tracing::subscriber::set_default(format.finish().with(targets)))
}

/// The target of each fault, group and join.
const EVENTS: &str = "faults";

struct SimTime;

impl tracing_subscriber::fmt::time::FormatTime for SimTime {
	fn format_time(&self, out: &mut tracing_subscriber::fmt::format::Writer<'_>) -> std::fmt::Result {
		write!(out, "{:.3}s", world::now().as_secs_f64())
	}
}

fn setting(name: &str, fallback: u64) -> u64 {
	std::env::var(name).map_or(fallback, |value| value.parse().expect(name))
}

#[test]
fn schedules_hold_the_invariants() {
	sweep(Mesh::Lite07, Replay::new(|case| run(Mesh::Lite07, case)));
}

#[test]
fn schedules_hold_the_invariants_over_kixel() {
	sweep(Mesh::Kixel, Replay::new(|case| run(Mesh::Kixel, case)));
}

/// The case that found the loop of three relays moq-lite-07 never ends, and links do.
#[test]
fn a_loop_of_three_relays_ends_over_kixel() {
	let replay = Replay::new(|case| run(Mesh::Kixel, case));
	if let Some(Broke::New(failure)) = check(&replay, Mesh::Kixel, false, 1, 1365) {
		panic!("{failure}");
	}
}

/// Run the cases `MOQ_FAULT_SEED`, `MOQ_FAULT_CASE` and `MOQ_FAULT_CASES` pick over `mesh`.
fn sweep(mesh: Mesh, replay: Replay<Case, u64>) {
	let seed = setting("MOQ_FAULT_SEED", 0x6d6f71);
	let first = setting("MOQ_FAULT_CASE", 0);
	let cases = setting("MOQ_FAULT_CASES", GATE);
	eprintln!(
		"MOQ_FAULT_SEED={seed} MOQ_FAULT_CASE={first} MOQ_FAULT_CASES={cases} over {}",
		mesh.protocol()
	);

	// Each case is two processes, so half the host's cores keep it full.
	let workers = std::thread::available_parallelism().map_or(1, |cores| cores.get().div_ceil(2));
	let (next, failures) = (AtomicU64::new(first), AtomicU64::new(0));
	let excused = cases >= TOLERATED;
	let work = || {
		let (mut sites, mut broken) = (Assertions::new(SITES), Vec::new());
		loop {
			let index = next.fetch_add(1, Ordering::Relaxed);
			if index >= first + cases || failures.load(Ordering::Relaxed) >= ENOUGH {
				return (SITES.map(|site| sites.hits(site)), broken);
			}
			if let Some(broke) = sites.observe(|| check(&replay, mesh, excused, seed, index)) {
				if matches!(broke, Broke::New(_)) {
					failures.fetch_add(1, Ordering::Relaxed);
				}
				broken.push((index, broke));
			}
		}
	};
	let (mut reached, mut broken) = (SITES.map(|site| (site, 0)), Vec::new());
	std::thread::scope(|scope| {
		let workers: Vec<_> = (0..workers.min(cases as usize)).map(|_| scope.spawn(work)).collect();
		for worker in workers {
			let (hits, breaks) = worker.join().unwrap_or_else(|panic| std::panic::resume_unwind(panic));
			reached
				.iter_mut()
				.zip(hits)
				.for_each(|((_, total), hits)| *total += hits);
			broken.extend(breaks);
		}
	});
	broken.sort_by_key(|(index, _)| *index);

	let (mut failed, mut known) = (Vec::new(), BTreeMap::<_, Vec<_>>::new());
	let regenerate = |index| {
		format!(
			"regenerate it with MOQ_FAULT_MESH={} MOQ_FAULT_SEED={seed} MOQ_FAULT_CASE={index} MOQ_FAULT_CASES=1",
			mesh.protocol()
		)
	};
	for (index, broke) in broken {
		match broke {
			Broke::Known(known_as) => known.entry(known_as).or_default().push(index),
			Broke::New(failure) => {
				eprintln!("{failure}\n{}\n", regenerate(index));
				failed.push(index);
			}
		}
	}
	for (Known { text, issue, .. }, indexes) in known {
		eprintln!("{} known failures of {issue} ({text}): {indexes:?}", indexes.len());
		if indexes.len() as u64 > cases / TOLERATED {
			eprintln!("more than known; {}", regenerate(indexes[0]));
			failed.extend(indexes);
		}
	}
	assert!(
		failed.is_empty(),
		"{} schedules failed by case {}: {failed:?}",
		failed.len(),
		next.into_inner().min(first + cases)
	);
	eprintln!("reached {reached:#?}");
	let missed = reached.iter().any(|(_, hits)| *hits == 0);
	assert!(cases < COVERED || !missed, "schedules missed a site: {reached:#?}");
}

/// How a schedule broke an invariant.
enum Broke {
	/// One of [`KNOWN`].
	Known(Known),
	/// The shortest schedule found that does, and how.
	New(String),
}

/// Run case `index` of `seed` over `mesh`, shrinking a failure to its shortest schedule unless it is
/// [`KNOWN`] and `excused`, or a livelock: each attempt at one takes up to minutes of polls.
fn check(replay: &Replay<Case, u64>, mesh: Mesh, excused: bool, seed: u64, index: u64) -> Option<Broke> {
	let mut bytes = [0; 32];
	bytes[..8].copy_from_slice(&seed.to_le_bytes());
	bytes[8..16].copy_from_slice(&index.to_le_bytes());
	let config = Config {
		cases: 1,
		failure_persistence: None,
		max_shrink_iters: 128,
		..Config::default()
	};
	let mut runner = TestRunner::new_with_rng(config, TestRng::from_seed(RngAlgorithm::ChaCha, &bytes));
	// The [`KNOWN`] entry of the case's own failure, `None` for a new one, and whether it is a livelock.
	let broke = OnceCell::new();
	let ran = runner.run(&schedule::cases(), |case| {
		if let Some((_, true)) = broke.get() {
			return Ok(());
		}
		let ran = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| replay.run(seed ^ index, &case)));
		let Err(panic) = ran else { return Ok(()) };
		let failure = *panic.downcast::<String>().expect("Replay panics with a message");
		let known = Known::find(mesh, &failure);
		let kind = (known, failure.contains("panicked: livelock: "));
		// One failure never shrinks into another.
		if *broke.get_or_init(|| kind) != kind || (excused && known.is_some()) {
			return Ok(());
		}
		Err(TestCaseError::fail(failure))
	});
	match ran {
		Ok(()) => broke.into_inner().and_then(|(known, _)| known).map(Broke::Known),
		Err(TestError::Fail(reason, case)) => Some(Broke::New(format!("{case:#?}\nfailed: {reason}"))),
		Err(err) => Some(Broke::New(err.to_string())),
	}
}
