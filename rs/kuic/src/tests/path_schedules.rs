//! Random schedules of opening, abandoning, and moving data between paths over reordering,
//! bufferbloated links, checking what must hold on any: every stream arrives once and in order,
//! the connection never deadlocks, and neither end holds more paths, path IDs, or connection IDs
//! than its limit allows
//!
//! Cuts, heals, and path statuses join once failover ranks the paths
//! (`quest/m3/quic-multipath/failover-and-api.md`).

use std::{
	num::NonZeroU8,
	sync::atomic::{AtomicUsize, Ordering},
};

use proptest::prelude::*;
use proptest::test_runner::{Config, RngSeed, TestCaseError, TestCaseResult, TestRunner};

use super::*;
use crate::{
	entropy,
	path::{self, Id as PathId, Local, State},
};

/// The paths either end keeps at once
const PATHS: u8 = 3;
/// The network paths besides the pair's own
const LINKS: usize = 3;
/// How far a schedule's ops spread, in milliseconds
const SPAN: u64 = 2_000;

#[derive(Debug, Clone)]
enum Op {
	/// The client opens a path on extra link `link`
	Open { link: usize },
	/// The client abandons its path with this ID, if it may
	Abandon { path: u32 },
	/// The client carries its data on its path with this ID, if it is open
	Data { path: u32 },
}

#[derive(Debug, Clone)]
struct Schedule {
	seed: u64,
	/// Each link's one-way latency, the pair's own first, in milliseconds
	latency: [u64; LINKS + 1],
	/// The share of datagrams each link holds back for others to overtake
	reorder: f64,
	/// Each op and the millisecond it happens at, in order
	ops: Vec<(u64, Op)>,
	/// Each stream's sender, the client when set, and its length
	streams: Vec<(bool, usize)>,
}

fn op() -> impl Strategy<Value = Op> {
	prop_oneof![
		3 => (0..LINKS).prop_map(|link| Op::Open { link }),
		2 => (0..5u32).prop_map(|path| Op::Abandon { path }),
		2 => (0..5u32).prop_map(|path| Op::Data { path }),
	]
}

fn schedule() -> impl Strategy<Value = Schedule> {
	(
		any::<u64>(),
		[5u64..60, 5u64..60, 5u64..60, 5u64..60],
		prop_oneof![Just(0.0), 0.0..0.05],
		prop::collection::vec((0..SPAN, op()), 0..24),
		prop::collection::vec((any::<bool>(), 1usize..200_000), 1..5),
	)
		.prop_map(|(seed, latency, reorder, mut ops, streams)| {
			ops.sort_by_key(|&(at, _)| at);
			Schedule {
				seed,
				latency,
				reorder,
				ops,
				streams,
			}
		})
}

/// The byte at `offset` of stream `index`, so a misplaced or duplicated byte shows
fn byte(index: usize, offset: usize) -> u8 {
	((index * 31 + offset) % 251) as u8
}

/// A link with `latency` that queues up to a second at 250 kB/s before it tail-drops, as a
/// bufferbloated access link, slow enough that the ops land while the streams still send, and
/// holds back a share `reorder` of its datagrams up to 10 ms
fn link(latency: u64, reorder: f64) -> (Link, Duration) {
	let mut link = Link::default();
	link.bottleneck = Some(Bottleneck::new(250_000, 250_000, false));
	link.reorder = reorder;
	link.reorder_delay = Duration::from_millis(10);
	(link, Duration::from_millis(latency))
}

/// How many schedules saw a second path validate, abandoned a path, and carried data on a path
/// but 0, so the run shows it reached each
static OPENED: AtomicUsize = AtomicUsize::new(0);
static ABANDONED: AtomicUsize = AtomicUsize::new(0);
static MOVED: AtomicUsize = AtomicUsize::new(0);

fn run(schedule: &Schedule) -> TestCaseResult {
	entropy::reseed(schedule.seed);
	let mut server = server_config();
	server.transport.max_paths = NonZeroU8::new(PATHS);
	let mut pair = Pair::new(Default::default(), server);
	let mut config = client_config();
	config.transport.max_paths = NonZeroU8::new(PATHS);
	let (main, latency) = link(schedule.latency[0], schedule.reorder);
	pair.latency = latency;
	let (client_ch, server_ch) = pair.connect_with(config);
	pair.to_server = main.clone();
	pair.to_client = main;
	for i in 0..LINKS {
		let index = pair.add_path(Local(i as u32 + 1));
		let (link, latency) = link(schedule.latency[i + 1], schedule.reorder);
		let path = &mut pair.extra[index];
		path.to_server = link.clone();
		path.to_client = link;
		path.latency = latency;
	}

	let start = pair.time;
	// Each stream: its index, whether the client sends it, its length, ID, bytes written, and
	// bytes read
	let mut streams = Vec::new();
	for (index, &(from_client, len)) in schedule.streams.iter().enumerate() {
		let conn = match from_client {
			true => pair.client_conn_mut(client_ch),
			false => pair.server_conn_mut(server_ch),
		};
		let id = conn.streams().open(Dir::Uni, Default::default()).unwrap();
		streams.push((index, from_client, len, id, 0usize, 0usize));
	}

	let mut ops = schedule.ops.iter().peekable();
	let mut opened = false;
	let deadline = start.saturating_add(Duration::from_secs(60));
	// Steps taken without time moving, which a livelock spins on forever
	let (mut steps, mut stepped_at) = (0, pair.time);
	while streams.iter().any(|&(_, _, len, _, _, read)| read < len) {
		if pair.time >= deadline {
			return Err(TestCaseError::fail(format!("deadlock: {streams:?}")));
		}
		if pair.time != stepped_at {
			(steps, stepped_at) = (0, pair.time);
		}
		steps += 1;
		if steps > 10_000 {
			return Err(TestCaseError::fail(format!("livelock at {:?}", pair.time - start)));
		}
		while let Some(&&(at, ref op)) = ops.peek()
			&& start.saturating_add(Duration::from_millis(at)) <= pair.time
		{
			ops.next();
			apply(&mut pair, client_ch, op);
		}

		for (index, from_client, len, id, written, read) in streams.iter_mut() {
			if *written < *len {
				let data: Vec<u8> = (*written..*len).map(|offset| byte(*index, offset)).collect();
				let mut send = match *from_client {
					true => pair.client_send(client_ch, *id),
					false => pair.server_send(server_ch, *id),
				};
				if let Poll::Ready(Ok(n)) = send.try_write(&mut &data[..]) {
					*written += n;
				}
				if *written == *len {
					send.finish().unwrap();
				}
			}
			let conn = match *from_client {
				true => pair.server_conn_mut(server_ch),
				false => pair.client_conn_mut(client_ch),
			};
			let _ = conn.streams().accept(Dir::Uni);
			let mut recv = conn.recv_stream(*id);
			let mut reader = recv.test_reader();
			while let Poll::Ready(Ok(Some(chunk))) = reader.try_next(usize::MAX) {
				prop_assert!(*read + chunk.len() <= *len, "stream {} delivered past its end", index);
				for (i, &b) in chunk.iter().enumerate() {
					// Reads come in order, so a byte out of place shows as the wrong byte
					prop_assert_eq!(b, byte(*index, *read + i), "stream {} out of order or corrupt", index);
				}
				*read += chunk.len();
			}
		}

		if !pair.step() {
			pair.time = pair.time.saturating_add(Duration::from_millis(1));
		}

		// What a peer can make either end hold stays within the path limit
		for conn in [
			&pair.client.connections[&client_ch],
			&pair.server.connections[&server_ch],
		] {
			prop_assert!(!conn.is_closed(), "closed: {:?}", conn.error());
			let paths = conn.paths();
			prop_assert!(paths.len() <= usize::from(PATHS), "{} paths held", paths.len());
			opened |= paths
				.iter()
				.any(|&id| id != PathId::ZERO && conn.path_state(id) == Some(State::Live));
		}
		for endpoint in [&pair.client, &pair.server] {
			// Path 0's routes live with the connection, the others' apart, one per path ID the
			// connection keeps connection IDs for
			prop_assert!(endpoint.known_other_paths() <= usize::from(PATHS));
			// Each path ID's own within the peer's limit of five, plus the handshake's
			prop_assert!(endpoint.known_cids() <= usize::from(PATHS) * 5 + 2);
			// No route outlives the path or connection it names
			endpoint.assert_routes();
		}
	}
	if opened {
		OPENED.fetch_add(1, Ordering::Relaxed);
	}
	Ok(())
}

fn apply(pair: &mut Pair, client_ch: ConnectionHandle, op: &Op) {
	let now = pair.time;
	let server = pair.server.addr;
	let conn = pair.client_conn_mut(client_ch);
	match *op {
		Op::Open { link } => {
			let _ = conn.open_path(now, path::Open::new(Local(link as u32 + 1), server));
		}
		Op::Abandon { path } => {
			if conn.abandon_path(now, PathId(path)).is_ok() {
				ABANDONED.fetch_add(1, Ordering::Relaxed);
			}
		}
		Op::Data { path } => {
			if matches!(conn.path_state(PathId(path)), Some(State::Live | State::Validating)) {
				conn.set_data_path(PathId(path));
				MOVED.fetch_add(usize::from(path != 0), Ordering::Relaxed);
			}
		}
	}
}

/// `MOQ_QUIC_SEED` and `MOQ_QUIC_CASES` pick the schedules, as in `tests::sim`
#[test]
fn random_schedules() {
	let setting = |name: &str, fallback: u64| std::env::var(name).map_or(fallback, |value| value.parse().expect(name));
	let seed = setting("MOQ_QUIC_SEED", 0x6d70);
	let count = setting("MOQ_QUIC_CASES", 32) as u32;
	eprintln!("MOQ_QUIC_SEED={seed} MOQ_QUIC_CASES={count}");
	let mut runner = TestRunner::new(Config {
		cases: count,
		rng_seed: RngSeed::Fixed(seed),
		failure_persistence: None,
		..Default::default()
	});
	runner.run(&schedule(), |schedule| run(&schedule)).unwrap();
	for (count, what) in [
		(&OPENED, "validated a second path"),
		(&ABANDONED, "abandoned a path"),
		(&MOVED, "moved data off path 0"),
	] {
		assert!(count.load(Ordering::Relaxed) > 0, "no schedule {what}");
	}
}
