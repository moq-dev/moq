//! Random schedules of opening and abandoning paths and setting their status from either end, key
//! updates, connection ID rotation, link cuts longer than the idle timeout that data fails over
//! from, total outages shorter and longer than it, bandwidth probing, bursts of path challenges,
//! acknowledgement ranges a peer shapes, and addresses that rebind, between ends that support
//! ACK_FREQUENCY or not, over reordering, bufferbloated links, checking what must hold on any:
//! every stream arrives once and in order, the connection never deadlocks and stays open while a
//! path is heard, an outage longer than the idle timeout ends it only by that timeout, and neither
//! end holds more paths, path IDs, or connection IDs than its limit allows; debug builds also check
//! every 1-RTT packet carries a frame

use std::{
	collections::HashMap,
	num::NonZeroU8,
	sync::atomic::{AtomicUsize, Ordering},
};

use proptest::prelude::*;
use proptest::test_runner::{Config, RngSeed, TestCaseError, TestCaseResult, TestRunner};

use super::*;
use crate::{
	RandomConnectionIdGenerator, entropy,
	path::{self, Id as PathId, Local, Reason, State, Status},
};

/// The paths either end keeps at once
const PATHS: u8 = 3;
/// The network paths besides the pair's own
const LINKS: usize = 3;
/// How far a schedule's ops spread, in milliseconds
const SPAN: u64 = 3_000;
/// What an outage's share is of without an idle timeout
const NOMINAL_IDLE: Duration = Duration::from_secs(3);

#[derive(Debug, Clone)]
enum Op {
	/// The client opens a path on extra link `link`
	Open { link: usize },
	/// The server, when set, or the client abandons its path with this ID, if it may
	Abandon { server: bool, path: u32 },
	/// The server, when set, or the client calls its path with this ID a backup, or available, if
	/// open, which both ends rank their paths by
	Status { server: bool, path: u32, backup: bool },
	/// The server, when set, or the client updates its keys, `early` without waiting out the
	/// previous update's old keys, as a peer may
	KeyUpdate { server: bool, early: bool },
	/// Link `link`, the pair's own at 0, loses every datagram both ways for `millis`
	Cut { link: usize, millis: u64 },
	/// Every link loses every datagram both ways for `share` of the idle timeout, or of
	/// [`NOMINAL_IDLE`] without one
	Outage { share: f64 },
	/// The server, when set, or the client probes for bandwidth up to `target` bytes a second
	Probe { server: bool, target: u64 },
	/// The server, when set, or the client sends `count` PATH_CHALLENGEs in one packet on its path
	/// with this ID
	Challenges { server: bool, path: u32, count: u8 },
	/// The server, when set, or the client sends `count` PINGs on its path with this ID, every
	/// second one lost, which leaves the other that many acknowledgement ranges
	Gaps { server: bool, path: u32, count: usize },
	/// Link `link`, the pair's own at 0, moves the client to a new address, as a NAT rebinding
	Rebind { link: usize },
}

#[derive(Debug, Clone)]
struct Schedule {
	seed: u64,
	/// Each link's one-way latency, the pair's own first, in milliseconds
	latency: [u64; LINKS + 1],
	/// The share of datagrams each link holds back for others to overtake
	reorder: f64,
	/// The idle timeout both ends set, in milliseconds, which a path's own idles out by too, if
	/// any: without one, a path that went silent is never abandoned, so data fails over from it
	/// by its probe timeouts alone
	idle: Option<u64>,
	/// How long each connection ID either end issues lives, in milliseconds, if they rotate
	cid_lifetime: Option<u64>,
	/// Whether each end hears the other support ACK_FREQUENCY, so its probes ask an IMMEDIATE_ACK
	/// rather than PING
	ack_frequency: bool,
	/// Each op and the millisecond it happens at, in order
	ops: Vec<(u64, Op)>,
	/// Each stream's sender, the client when set, and its length
	streams: Vec<(bool, usize)>,
	/// The milliseconds between each stream's writes of at most [`TRICKLE`] bytes, as an
	/// app-limited sender's, or `None` to write all it can each step: a sender that keeps writing
	/// under its window keeps a path's packets in flight that fresh ones would push the probe
	/// timeout back behind
	trickle: Option<u64>,
}

/// What an app-limited stream writes at once
const TRICKLE: usize = 1200;
/// What an app-limited stream writes first
const BURST: usize = 64_000;
/// The longest an app-limited sender's written bytes wait to be read while some path is heard
const STALL: Duration = Duration::from_secs(3);

fn op() -> impl Strategy<Value = Op> {
	prop_oneof![
		3 => (0..LINKS).prop_map(|link| Op::Open { link }),
		2 => (any::<bool>(), 0..5u32).prop_map(|(server, path)| Op::Abandon { server, path }),
		3 => (any::<bool>(), 0..4u32, any::<bool>()).prop_map(|(server, path, backup)| Op::Status {
			server,
			path,
			backup
		}),
		1 => (any::<bool>(), any::<bool>()).prop_map(|(server, early)| Op::KeyUpdate {
			server,
			early
		}),
		1 => (0..=LINKS, 100u64..8_000).prop_map(|(link, millis)| Op::Cut { link, millis }),
		// Short enough that a keep-alive probe lands before either end idles out, or long enough
		// that both may, even with an idle timeout raised to three probe timeouts
		1 => prop_oneof![0.05..0.25, 3.0..4.0].prop_map(|share| Op::Outage { share }),
		1 => (any::<bool>(), prop_oneof![Just(0u64), 100_000u64..2_000_000])
			.prop_map(|(server, target)| Op::Probe { server, target }),
		1 => (any::<bool>(), 0..4u32, 1u8..5).prop_map(|(server, path, count)| Op::Challenges {
			server,
			path,
			count
		}),
		1 => (any::<bool>(), 0..4u32, 2usize..80).prop_map(|(server, path, count)| Op::Gaps { server, path, count }),
		1 => (0..=LINKS).prop_map(|link| Op::Rebind { link }),
	]
}

fn schedule() -> impl Strategy<Value = Schedule> {
	(
		any::<u64>(),
		[5u64..60, 5u64..60, 5u64..60, 5u64..60],
		prop_oneof![Just(0.0), 0.0..0.05],
		1_500u64..4_000,
		prop_oneof![Just(None), (300u64..3_000).prop_map(Some)],
		any::<bool>(),
		prop::collection::vec((0..SPAN, op()), 0..32),
		prop::collection::vec((any::<bool>(), 1usize..200_000), 1..5),
	)
		.prop_map(
			|(seed, latency, reorder, idle, cid_lifetime, ack_frequency, mut ops, streams)| {
				ops.sort_by_key(|&(at, _)| at);
				Schedule {
					seed,
					latency,
					reorder,
					idle: Some(idle),
					cid_lifetime,
					ack_frequency,
					ops,
					streams,
					trickle: None,
				}
			},
		)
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

/// How many schedules reached each kind of event, so the run shows it covered each
static OPENED: AtomicUsize = AtomicUsize::new(0);
static ABANDONED: AtomicUsize = AtomicUsize::new(0);
static SERVER_ABANDONED: AtomicUsize = AtomicUsize::new(0);
static STATUSES: AtomicUsize = AtomicUsize::new(0);
static SERVER_STATUSES: AtomicUsize = AtomicUsize::new(0);
static MOVED: AtomicUsize = AtomicUsize::new(0);
static SERVER_MOVED: AtomicUsize = AtomicUsize::new(0);
static UPDATED: AtomicUsize = AtomicUsize::new(0);
static CUT: AtomicUsize = AtomicUsize::new(0);
static FAILED_OVER: AtomicUsize = AtomicUsize::new(0);
static SHORT_OUTAGE: AtomicUsize = AtomicUsize::new(0);
static LONG_OUTAGE: AtomicUsize = AtomicUsize::new(0);
static ENDED_BY_OUTAGE: AtomicUsize = AtomicUsize::new(0);
static IDLED: AtomicUsize = AtomicUsize::new(0);
static ROTATED: AtomicUsize = AtomicUsize::new(0);
static PROBED: AtomicUsize = AtomicUsize::new(0);
static CHALLENGED: AtomicUsize = AtomicUsize::new(0);
static GAPPED: AtomicUsize = AtomicUsize::new(0);
static REBOUND: AtomicUsize = AtomicUsize::new(0);

/// What a schedule tracks about the network beside the connections
struct World {
	client_ch: ConnectionHandle,
	server_ch: ConnectionHandle,
	/// Whether each link, the pair's own first, is cut
	cut: [bool; LINKS + 1],
	/// When each link last healed
	healed: [Instant; LINKS + 1],
	/// The idle timeout both ends set, if any
	idle: Option<Duration>,
	/// When each cut link heals
	heals: Vec<(Instant, usize)>,
	/// The link each path the client opened runs on; path 0 runs on the pair's own
	links: HashMap<PathId, usize>,
	/// Each end's key phase, the client's first, and since when they were so
	phases: ((bool, bool), Instant),
	/// Whether an outage longer than the idle timeout began, after which either end may idle out
	outage_past_idle: bool,
}

impl World {
	/// Whether, but for `except`, some path both ends hold live runs on a link that is not cut,
	/// so the connection keeps hearing its peer
	///
	/// Not on a link that healed within two idle timeouts: a path silent through a cut may still
	/// idle out at either end, and the peer abandoning another path meanwhile leaves the end that
	/// idled it out none, which closes the connection as RFC 10069 section 3.4 has it. Without an
	/// idle timeout no path idles out, so a healed link counts at once.
	fn heard_without(&self, pair: &mut Pair, except: impl Fn(PathId, usize) -> bool) -> bool {
		let now = pair.time;
		let client = pair.client.connections[&self.client_ch].paths();
		client.into_iter().any(|id| {
			let Some(&link) = self.links.get(&id) else {
				return false;
			};
			!self.cut[link]
				&& self.healed[link].saturating_add(2 * self.idle.unwrap_or_default()) <= now
				&& !except(id, link)
				&& pair.client.connections[&self.client_ch].path_state(id) == Some(State::Live)
				&& pair.server.connections[&self.server_ch].path_state(id) == Some(State::Live)
		})
	}

	fn set_cut(&mut self, pair: &mut Pair, link: usize, cut: bool) {
		self.cut[link] = cut;
		if !cut {
			self.healed[link] = pair.time;
		}
		let loss = if cut { 1.0 } else { 0.0 };
		let (to_server, to_client) = match link {
			0 => (&mut pair.to_server, &mut pair.to_client),
			_ => {
				let path = &mut pair.extra[link - 1];
				(&mut path.to_server, &mut path.to_client)
			}
		};
		to_server.loss = loss;
		to_client.loss = loss;
	}
}

/// [`Pair::connect_with`], but done five seconds in once the handshake is confirmed, even if the
/// pair is not idle yet: connection IDs that rotate within a few round trips keep it busy for good
fn connect(pair: &mut Pair, config: client::Config) -> (ConnectionHandle, ConnectionHandle) {
	let deadline = pair.time.saturating_add(Duration::from_secs(5));
	let client_ch = pair.begin_connect(config);
	while pair.step() {
		if pair.time >= deadline
			&& is_confirmed(pair.client_conn_mut(client_ch))
			&& pair.server.connections.values_mut().all(is_confirmed)
		{
			break;
		}
	}
	let server_ch = pair.server.assert_accept();
	pair.finish_connect(client_ch, server_ch);
	pair.settle_pacing();
	(client_ch, server_ch)
}

fn run(schedule: &Schedule) -> TestCaseResult {
	entropy::reseed(schedule.seed);
	let idle = schedule.idle.map(Duration::from_millis);
	let mut endpoint = endpoint::Config::default();
	if let Some(lifetime) = schedule.cid_lifetime {
		let lifetime = Duration::from_millis(lifetime);
		let generator: crate::endpoint::CidGenerator =
			Arc::new(move || Box::new(*RandomConnectionIdGenerator::new(8).set_lifetime(lifetime)));
		endpoint.cid_generator = Some(generator);
	}
	let mut server = server_config();
	server.transport.max_paths = NonZeroU8::new(PATHS);
	server.transport.idle_timeout = idle;
	let mut pair = Pair::new(endpoint, server);
	let mut config = client_config();
	config.transport.max_paths = NonZeroU8::new(PATHS);
	config.transport.idle_timeout = idle;
	let (main, latency) = link(schedule.latency[0], schedule.reorder);
	pair.latency = latency;
	let (client_ch, server_ch) = connect(&mut pair, config);
	if !schedule.ack_frequency {
		pair.client_conn_mut(client_ch).disable_peer_ack_frequency();
		pair.server_conn_mut(server_ch).disable_peer_ack_frequency();
	}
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
	let mut world = World {
		client_ch,
		server_ch,
		cut: [false; LINKS + 1],
		// As if long healed, so a link never cut counts at once
		healed: [Instant::ZERO; LINKS + 1],
		idle,
		heals: Vec::new(),
		links: HashMap::from([(PathId::ZERO, 0)]),
		phases: ((false, false), pair.time),
		outage_past_idle: false,
	};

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
	// When the streams write next
	let mut write_at = pair.time;
	// Since when an app-limited sender's written bytes have waited to be read while some path
	// stayed heard
	let mut waiting_since = pair.time;
	let (mut opened, mut idled) = (false, false);
	// Whether each end, the client first, carried data off path 0, and the path each last did on
	let mut moved = [false; 2];
	let mut data_paths = [PathId::ZERO; 2];
	// Every cut heals by the end of the ops plus the longest cut, and delivery then has time to
	// finish behind the bufferbloat
	let deadline = start.saturating_add(Duration::from_secs(60));
	// Steps taken without time moving, which a livelock spins on forever, and in all, which a timer
	// spinning in small increments runs up; no schedule takes a tenth of the bound
	let (mut steps, mut stepped_at, mut total) = (0, pair.time, 0);
	// Until every stream arrived, every op ran, and every cut healed, so what the ops do lands
	// whether or not the streams are still sending
	while streams.iter().any(|&(_, _, len, _, _, read)| read < len) || ops.peek().is_some() || !world.heals.is_empty() {
		if pair.time >= deadline {
			return Err(TestCaseError::fail(format!("deadlock: {streams:?}")));
		}
		if pair.time != stepped_at {
			(steps, stepped_at) = (0, pair.time);
		}
		steps += 1;
		total += 1;
		if total > 200_000 {
			return Err(TestCaseError::fail(format!(
				"spin: {total} steps by {:?}",
				pair.time - start
			)));
		}
		if steps > 10_000 {
			return Err(TestCaseError::fail(format!("livelock at {:?}", pair.time - start)));
		}
		while let Some(&&(at, ref op)) = ops.peek()
			&& start.saturating_add(Duration::from_millis(at)) <= pair.time
		{
			ops.next();
			apply(&mut pair, &mut world, op);
		}
		let now = pair.time;
		let due: Vec<usize> = world
			.heals
			.iter()
			.filter(|&&(at, _)| at <= now)
			.map(|&(_, link)| link)
			.collect();
		world.heals.retain(|&(at, _)| at > now);
		for link in due {
			world.set_cut(&mut pair, link, false);
		}

		let write = pair.time >= write_at;
		if let Some(every) = schedule.trickle
			&& write
		{
			write_at = pair.time.saturating_add(Duration::from_millis(every));
		}
		let reads: usize = streams.iter().map(|&(.., read)| read).sum();
		for (index, from_client, len, id, written, read) in streams.iter_mut() {
			if *written < *len && write {
				let end = match schedule.trickle {
					// A burst opens it, which grows the window a trickle then stays under
					Some(_) if *written == 0 => BURST.min(*len),
					Some(_) => (*written + TRICKLE).min(*len),
					None => *len,
				};
				let data: Vec<u8> = (*written..end).map(|offset| byte(*index, offset)).collect();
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
		// An app-limited sender keeps the links' queues short, so its data reaches the reader
		// within a few round trips of being written, and within a probe timeout of the link it
		// went on being cut, while another path stays heard
		if schedule.trickle.is_some() {
			let behind = streams.iter().any(|&(_, _, _, _, written, read)| read < written);
			let progressed = streams.iter().map(|&(.., read)| read).sum::<usize>() != reads;
			if !behind || progressed || !world.heard_without(&mut pair, |_, _| false) {
				waiting_since = pair.time;
			}
			prop_assert!(
				pair.time - waiting_since < STALL,
				"stalled {:?} at {:?}: {:?}",
				pair.time - waiting_since,
				pair.time - start,
				streams
			);
		}

		if schedule.trickle.is_some() {
			// As a step, but a trickling sender writes on time, however far off the next timer is
			pair.drive_client();
			pair.drive_server();
			let writing = streams.iter().any(|&(_, _, len, _, written, _)| written < len);
			let next = min_opt(pair.client.next_wakeup(), pair.server.next_wakeup());
			pair.time = match min_opt(next, writing.then_some(write_at)) {
				Some(at) => pair.time.max(at),
				None => pair.time.saturating_add(Duration::from_millis(1)),
			};
		} else if !pair.step() {
			pair.time = pair.time.saturating_add(Duration::from_millis(1));
		}
		let phases = (
			pair.client.connections[&client_ch].key_phase(),
			pair.server.connections[&server_ch].key_phase(),
		);
		if phases != world.phases.0 {
			world.phases = (phases, pair.time);
		}

		// What a peer can make either end hold stays within the path limit, and the connection
		// stays open, as some path stays heard
		for (end, conn) in [
			&pair.client.connections[&client_ch],
			&pair.server.connections[&server_ch],
		]
		.into_iter()
		.enumerate()
		{
			// An outage past the idle timeout may end the connection, but only by that timeout at
			// either end, or the stateless reset the end that timed out answers the other with
			if world.outage_past_idle && conn.is_closed() {
				prop_assert!(
					matches!(conn.error(), Some(ConnectionError::TimedOut | ConnectionError::Reset)),
					"closed after an outage: {:?}",
					conn.error()
				);
				ENDED_BY_OUTAGE.fetch_add(1, Ordering::Relaxed);
				return Ok(());
			}
			prop_assert!(!conn.is_closed(), "closed: {:?}", conn.error());
			let data = conn.data_path_id();
			moved[end] |= data != PathId::ZERO;
			// Data moving off a path whose link is cut is failover
			if data != data_paths[end] && world.links.get(&data_paths[end]).is_some_and(|&link| world.cut[link]) {
				FAILED_OVER.fetch_add(1, Ordering::Relaxed);
			}
			data_paths[end] = data;
			let paths = conn.paths();
			prop_assert!(paths.len() <= usize::from(PATHS), "{} paths held", paths.len());
			opened |= paths
				.iter()
				.any(|&id| id != PathId::ZERO && conn.path_state(id) == Some(State::Live));
			idled |= paths
				.iter()
				.any(|&id| conn.path_state(id) == Some(State::Abandoned(Reason::TimedOut)));
		}
		for endpoint in [&pair.client, &pair.server] {
			// Path 0's routes live with the connection, the others' apart, one per path ID the
			// connection keeps connection IDs for
			prop_assert!(endpoint.known_other_paths() <= usize::from(PATHS));
			// Each path ID's own within the peer's limit of five, plus the handshake's; a rotation
			// keeps the batch it replaces routed until the peer retires it, and asks for no
			// further one until then
			let batches = if schedule.cid_lifetime.is_some() { 2 } else { 1 };
			let cids = endpoint.known_cids();
			prop_assert!(cids <= usize::from(PATHS) * 5 * batches + 2, "{} CIDs routed", cids);
			// No route outlives the path or connection it names
			endpoint.assert_routes();
		}
	}
	if opened {
		OPENED.fetch_add(1, Ordering::Relaxed);
	}
	MOVED.fetch_add(usize::from(moved[0]), Ordering::Relaxed);
	SERVER_MOVED.fetch_add(usize::from(moved[1]), Ordering::Relaxed);
	if idled {
		IDLED.fetch_add(1, Ordering::Relaxed);
	}
	let retired = pair.client.connections[&client_ch]
		.stats()
		.frame_rx
		.retire_connection_id
		+ pair.server.connections[&server_ch]
			.stats()
			.frame_rx
			.retire_connection_id;
	if schedule.cid_lifetime.is_some() && retired > 0 {
		ROTATED.fetch_add(1, Ordering::Relaxed);
	}
	Ok(())
}

fn apply(pair: &mut Pair, world: &mut World, op: &Op) {
	let now = pair.time;
	let server_addr = pair.server.addr;
	let (client_ch, server_ch) = (world.client_ch, world.server_ch);
	match *op {
		Op::Open { link } => {
			let conn = pair.client_conn_mut(client_ch);
			if let Ok(id) = conn.open_path(now, path::Open::new(Local(link as u32 + 1), server_addr)) {
				world.links.insert(id, link + 1);
			}
		}
		Op::Abandon { server, path } => {
			let id = PathId(path);
			// Not the last path heard, which would leave the connection to its idle timeout
			if !world.heard_without(pair, |held, _| held == id) {
				return;
			}
			let conn = match server {
				true => pair.server_conn_mut(server_ch),
				false => pair.client_conn_mut(client_ch),
			};
			if conn.abandon_path(now, id).is_ok() {
				ABANDONED.fetch_add(1, Ordering::Relaxed);
				SERVER_ABANDONED.fetch_add(usize::from(server), Ordering::Relaxed);
			}
		}
		Op::Status { server, path, backup } => {
			let conn = match server {
				true => pair.server_conn_mut(server_ch),
				false => pair.client_conn_mut(client_ch),
			};
			let status = match backup {
				true => Status::Backup,
				false => Status::Available,
			};
			if conn.set_path_status(PathId(path), status).is_ok() {
				STATUSES.fetch_add(1, Ordering::Relaxed);
				SERVER_STATUSES.fetch_add(usize::from(server), Ordering::Relaxed);
			}
		}
		Op::KeyUpdate { server, early } => {
			// RFC 9001 section 6.1 lets an end update again only once a packet it sent in the
			// current phase was acknowledged, which can't be seen from here. Neither end keeping
			// the last phase's keys comes near: each dropped them a while after hearing the other
			// in the current phase. Without it, an end that never heard the current phase, as
			// either end's own first update may leave it, drops every packet of the next. An
			// early update drops the updater's last keys at once, so it waits only until the
			// phases agreed a while.
			// Each end's phase now, as an earlier op this step may have updated one
			let since = world.phases.1;
			let client_phase = pair.client.connections[&client_ch].key_phase();
			let server_phase = pair.server.connections[&server_ch].key_phase();
			let held = pair.client.connections[&client_ch].holds_prev_keys()
				|| pair.server.connections[&server_ch].holds_prev_keys();
			let ready = match early {
				true => now >= since.saturating_add(Duration::from_secs(2)),
				false => !held,
			};
			if client_phase != server_phase || !ready {
				return;
			}
			let conn = match server {
				true => pair.server_conn_mut(server_ch),
				false => pair.client_conn_mut(client_ch),
			};
			let updated = match early {
				true => {
					let before = conn.key_phase();
					conn.force_key_update_early();
					conn.key_phase() != before
				}
				false => conn.force_key_update(),
			};
			UPDATED.fetch_add(usize::from(updated), Ordering::Relaxed);
		}
		Op::Cut { link, millis } => {
			// Not the last link heard on, which would leave the connection to its idle timeout
			if world.cut[link] || !world.heard_without(pair, |_, on| on == link) {
				return;
			}
			world.set_cut(pair, link, true);
			world
				.heals
				.push((now.saturating_add(Duration::from_millis(millis)), link));
			CUT.fetch_add(1, Ordering::Relaxed);
		}
		Op::Outage { share } => {
			// From a settled connection, so a short outage ends within the idle timeout of when
			// either end last heard the other
			if world.cut.iter().any(|&cut| cut) || !world.heard_without(pair, |_, _| false) {
				return;
			}
			let heal = now.saturating_add(world.idle.unwrap_or(NOMINAL_IDLE).mul_f64(share));
			for link in 0..=LINKS {
				world.set_cut(pair, link, true);
				world.heals.push((heal, link));
			}
			let long = share > 1.0;
			world.outage_past_idle |= long && world.idle.is_some();
			match long {
				true => LONG_OUTAGE.fetch_add(1, Ordering::Relaxed),
				false => SHORT_OUTAGE.fetch_add(1, Ordering::Relaxed),
			};
		}
		Op::Probe { server, target } => {
			let conn = match server {
				true => pair.server_conn_mut(server_ch),
				false => pair.client_conn_mut(client_ch),
			};
			conn.set_probe_target(target);
			PROBED.fetch_add(usize::from(target > 0), Ordering::Relaxed);
		}
		Op::Challenges { server, path, count } => {
			let frames: Vec<u8> = (0..count).flat_map(|i| [0x1a, i, 1, 2, 3, 4, 5, 6, 7]).collect();
			if forge(pair, world, server, PathId(path), &frames, 1, |_| true) {
				CHALLENGED.fetch_add(1, Ordering::Relaxed);
			}
		}
		Op::Gaps { server, path, count } => {
			if forge(pair, world, server, PathId(path), &[0x01], count, |i| i % 2 == 0) {
				GAPPED.fetch_add(1, Ordering::Relaxed);
			}
		}
		Op::Rebind { link } => {
			// Not while it is cut, nor the last link heard on, which validating a new address on a
			// cut link would leave the connection without
			if world.cut[link] || !world.heard_without(pair, |_, on| on == link) {
				return;
			}
			let moved = SocketAddr::new(Ipv6Addr::LOCALHOST.into(), pair.next_port());
			match link {
				0 => pair.client.addr = moved,
				_ => pair.extra[link - 1].addr = moved,
			}
			REBOUND.fetch_add(1, Ordering::Relaxed);
		}
	}
}

/// Forge `copies` 1-RTT packets of `payload` that the server, when set, or the client sends on its
/// open path `id`, as a peer may shape them, and hand the other those `delivered` picks, over the
/// path's link unless it is cut; whether the other was handed one, so a burst lost on a cut link
/// counts as no coverage, though it still spends the sender's packet numbers
fn forge(
	pair: &mut Pair,
	world: &World,
	server: bool,
	id: PathId,
	payload: &[u8],
	copies: usize,
	delivered: impl Fn(usize) -> bool,
) -> bool {
	let now = pair.time;
	let Some(&link) = world.links.get(&id) else {
		return false;
	};
	let conn = match server {
		true => pair.server_conn_mut(world.server_ch),
		false => pair.client_conn_mut(world.client_ch),
	};
	if conn.is_closed()
		|| !matches!(conn.path_state(id), Some(State::Live | State::Validating))
		|| !conn.has_remote_cid(id)
	{
		return false;
	}
	let packets: Vec<Vec<u8>> = (0..copies).map(|_| conn.forge_packet_on(now, id, payload)).collect();
	if world.cut[link] {
		return false;
	}
	let (client, latency) = match link {
		0 => (pair.client.addr, pair.latency),
		_ => (pair.extra[link - 1].addr, pair.extra[link - 1].latency),
	};
	let at = now.saturating_add(latency);
	let server_addr = pair.server.addr;
	let mut handed = false;
	for (i, packet) in packets.iter().enumerate() {
		if !delivered(i) {
			continue;
		}
		handed = true;
		match server {
			true => {
				pair.rules.received(at, server_addr, client, packet);
				pair.client.receive_from(at, None, packet, server_addr);
			}
			false => {
				pair.rules.received(at, client, server_addr, packet);
				pair.server.receive_from(at, None, packet, client);
			}
		}
	}
	handed
}

/// `MOQ_QUIC_SEED` and `MOQ_QUIC_CASES` pick the schedules, as in `tests::sim`, which
/// `just rs quic-sim` sweeps; the default ones reach every kind of op
#[test]
fn random_schedules() {
	const SEED: u64 = 0x6d70;
	const CASES: u64 = 32;
	let setting = |name: &str, fallback: u64| std::env::var(name).map_or(fallback, |value| value.parse().expect(name));
	let seed = setting("MOQ_QUIC_SEED", SEED);
	let count = setting("MOQ_QUIC_CASES", CASES) as u32;
	eprintln!("MOQ_QUIC_SEED={seed} MOQ_QUIC_CASES={count}");
	let mut runner = TestRunner::new(Config {
		cases: count,
		rng_seed: RngSeed::Fixed(seed),
		failure_persistence: None,
		// So a failure reports its schedule within nextest's limit
		max_shrink_time: 30_000,
		..Default::default()
	});
	runner.run(&schedule(), |schedule| run(&schedule)).unwrap();
	// A single schedule, or another seed's few, need not reach every kind of op
	if (seed, u64::from(count)) != (SEED, CASES) {
		return;
	}
	for (count, what) in [
		(&OPENED, "validated a second path"),
		(&ABANDONED, "abandoned a path"),
		(&SERVER_ABANDONED, "abandoned a path from the server"),
		(&STATUSES, "set a path's status"),
		(&SERVER_STATUSES, "set a path's status from the server"),
		(&MOVED, "moved data off path 0"),
		(&SERVER_MOVED, "moved the server's data off path 0"),
		(&UPDATED, "updated keys"),
		(&CUT, "cut a link"),
		(&FAILED_OVER, "moved data off a cut link"),
		(&SHORT_OUTAGE, "cut every link for less than the idle timeout"),
		(&LONG_OUTAGE, "cut every link for more than the idle timeout"),
		(&ENDED_BY_OUTAGE, "ended by an outage past the idle timeout"),
		(&IDLED, "idled a path out"),
		(&ROTATED, "rotated connection IDs"),
		(&PROBED, "probed for bandwidth"),
		(&CHALLENGED, "sent a burst of challenges"),
		(&GAPPED, "left gaps in the acknowledgements"),
		(&REBOUND, "rebound an address"),
	] {
		assert!(count.load(Ordering::Relaxed) > 0, "no schedule {what}");
	}
}

/// [`random_schedules`] without an idle timeout, so no path that went silent is ever abandoned,
/// half with app-limited senders: data fails over from a cut link by its probe timeouts alone,
/// else the schedule misses its delivery deadline
#[test]
fn random_schedules_without_an_idle_timeout() {
	const SEED: u64 = 0x6e69;
	const CASES: u64 = 64;
	let setting = |name: &str, fallback: u64| std::env::var(name).map_or(fallback, |value| value.parse().expect(name));
	let seed = setting("MOQ_QUIC_SEED", SEED);
	let count = setting("MOQ_QUIC_CASES", CASES) as u32;
	eprintln!("MOQ_QUIC_SEED={seed} MOQ_QUIC_CASES={count}");
	let mut runner = TestRunner::new(Config {
		cases: count,
		rng_seed: RngSeed::Fixed(seed),
		failure_persistence: None,
		max_shrink_time: 30_000,
		..Default::default()
	});
	// Two ops leave an app-limited sender no path for longer than its stall bound, which the
	// other test's do without it: an outage leaves the paths backed off for seconds after it heals,
	// and a client that only receives is not heard from the address it rebound to until it next
	// sends, so with its other link cut the server has no path it can reach.
	//
	// An early key update drops the updater's last keys at once, which kuic itself never does, so
	// only its next packet tells the peer of the new phase. No keep-alive sends one again, so an
	// outage that swallows it leaves each end dropping the other's packets for good: updates here
	// keep the last keys.
	let schedules =
		(schedule(), prop_oneof![Just(None), (50u64..200).prop_map(Some)]).prop_map(|(schedule, trickle)| {
			let ops = schedule
				.ops
				.into_iter()
				.filter(|(_, op)| trickle.is_none() || !matches!(op, Op::Outage { .. } | Op::Rebind { .. }))
				.map(|(at, op)| match op {
					Op::KeyUpdate { server, .. } => (at, Op::KeyUpdate { server, early: false }),
					op => (at, op),
				})
				.collect();
			Schedule {
				idle: None,
				trickle,
				ops,
				..schedule
			}
		});
	runner.run(&schedules, |schedule| run(&schedule)).unwrap();
	if (seed, u64::from(count)) == (SEED, CASES) {
		assert!(
			FAILED_OVER.load(Ordering::Relaxed) > 0,
			"no schedule moved data off a cut link"
		);
	}
}
