//! A trunk through a link outage: a server streams a constant multiplex to a client over a
//! 20 Mb/s, 100 ms path, one stream per group with the newest first, as a relay serves a delayed
//! export, and loses one or both directions for 5 s. It is graded on the playout delays of the
//! relay matrix in moq-dev/moq#8559 (`moq export ts --delay`): the trunk catches up inside a
//! delay when everything produced from the link's return on reaches the client within it. Both
//! ends run moq-tokio's default transport, as a relay and its subscriber do.

use std::collections::HashMap;

use super::*;
use crate::congestion::bbr3;
use crate::sim::{Bottleneck, Link};

/// The path's round trip
const RTT: Duration = Duration::from_millis(100);
/// The bottleneck's rate, 20 Mb/s
const RATE: u64 = 2_500_000;
/// The multiplex's rate, 9.95 Mb/s
const MUX: u64 = 1_243_750;
/// How often the server produces the multiplex
const TICK: Duration = Duration::from_millis(10);
/// How long each stream carries the multiplex, as MoQ opens one per group
const GROUP: Duration = Duration::from_secs(1);
/// How long the link is down
const OUTAGE: Duration = Duration::from_secs(5);
/// moq-tokio's idle timeout, from which the keep-alive interval derives
const IDLE: Duration = Duration::from_secs(10);
/// moq-tokio's connection, stream, and send windows, 4 MiB each
const WINDOW: u64 = 4 << 20;
/// moq-tokio's stream limit
const MAX_STREAMS: u64 = 10_000;
/// The relay matrix's `moq export ts --delay`s
const DELAYS: [Duration; 3] = [
	Duration::from_millis(2_000),
	Duration::from_millis(5_750),
	Duration::from_millis(11_710),
];
/// How long the measured runs last after the return: past the longest delay, so what is produced
/// for a few seconds after the return is judged under each
const AFTER: Duration = Duration::from_secs(15);

/// Which directions the outage takes down
#[derive(Clone, Copy, Debug)]
enum Down {
	/// The server's packets, as the issue's relay-to-subscriber outage
	ToClient,
	/// The client's packets
	ToServer,
	Both,
}

/// What the bottleneck queues before it drops
#[derive(Clone, Copy, Debug)]
enum Queue {
	/// A short queue, as `cake` keeps
	Short,
	/// A bufferbloated one, which queues a quarter second before dropping
	Bloated,
}

impl Queue {
	fn link(self) -> Link {
		let max = match self {
			Self::Short => Duration::from_millis(15),
			Self::Bloated => Duration::from_millis(250),
		};
		let mut link = Link::default();
		link.bottleneck = Some(Bottleneck::timed(RATE, max));
		link
	}
}

/// What the client saw after the link came back
#[derive(Debug)]
#[expect(dead_code, reason = "printed by `measure`")]
struct Recovery {
	/// From the return until every direction the outage took down first carried a datagram
	heard: Duration,
	/// From the return until the client read everything produced before it
	caught_up: Option<Duration>,
	/// The most a byte produced in the second after the return took to reach the client, or
	/// has waited if it never did
	late: Duration,
	/// What missed each of [`DELAYS`]
	missed: [Missed; DELAYS.len()],
	/// The server's smoothed round trip before the outage, and the most it reached after
	rtt: (Duration, Duration),
	/// The datagrams the server sent during the outage
	sent_down: u64,
}

/// The multiplex that missed a delay, as playout time
#[derive(Debug)]
struct Missed {
	/// Produced during the outage
	before: Duration,
	/// Produced from the return on, which a trunk that catches up inside the delay never misses
	after: Duration,
}

/// The multiplex produced at one tick
struct Run {
	at: Instant,
	/// Where the run starts in its group's stream
	offset: u64,
	len: u64,
	/// The bytes of it the client read, and when
	read: Vec<(u64, Instant)>,
}

impl Run {
	/// When the client held all of it
	fn whole(&self) -> Option<Instant> {
		let read = self.read.iter().map(|&(n, _)| n).sum::<u64>();
		(read == self.len).then(|| self.read.iter().map(|&(_, at)| at).max().unwrap_or(self.at))
	}

	/// The bytes of it that reached the client within `delay`
	fn within(&self, delay: Duration) -> u64 {
		self.read
			.iter()
			.filter(|&&(_, at)| at - self.at <= delay)
			.map(|&(n, _)| n)
			.sum()
	}
}

/// A group's stream on the server
struct Group {
	id: StreamId,
	opened: Instant,
	/// The bytes produced so far
	produced: u64,
	/// The bytes produced that the stream has not taken yet, as a relay's cache holds them
	pending: u64,
	ended: bool,
}

/// The server's multiplex, one group per [`GROUP`], produced every [`TICK`]
struct Mux {
	next: Instant,
	/// The groups whose streams still take bytes, oldest first
	groups: Vec<Group>,
	/// The groups opened so far, each a priority above the one before, so the newest goes first
	sequence: i64,
	runs: Vec<Run>,
	/// Each stream's runs, as indices into `runs` in offset order
	ledger: HashMap<StreamId, Vec<usize>>,
	/// The client's streams still open, and how far each was read
	reading: Vec<(StreamId, u64)>,
}

impl Mux {
	fn new(now: Instant) -> Self {
		Self {
			next: now,
			groups: Vec::new(),
			sequence: 0,
			runs: Vec::new(),
			ledger: HashMap::new(),
			reading: Vec::new(),
		}
	}

	/// Produce what is due by `now`, write what the streams take, and read what arrived
	fn pump(&mut self, pair: &mut Pair, (client_ch, server_ch): (ConnectionHandle, ConnectionHandle)) {
		while self.next <= pair.time {
			let at = self.next;
			self.next = at.saturating_add(TICK);
			if let Some(group) = self.groups.last_mut()
				&& at - group.opened >= GROUP
			{
				group.ended = true;
			}
			if self.groups.last().is_none_or(|group| group.ended) {
				let options = send::Options {
					group: None,
					priority: self.sequence,
				};
				let id = (pair.server_streams(server_ch).open(Dir::Uni, options)).expect("a group's stream");
				self.sequence += 1;
				self.groups.push(Group {
					id,
					opened: at,
					produced: 0,
					pending: 0,
					ended: false,
				});
			}
			let group = self.groups.last_mut().expect("a group is open");
			let len = MUX * TICK.as_millis() as u64 / 1000;
			self.ledger.entry(group.id).or_default().push(self.runs.len());
			self.runs.push(Run {
				at,
				offset: group.produced,
				len,
				read: Vec::new(),
			});
			group.produced += len;
			group.pending += len;
		}

		const ZEROS: [u8; 16 * 1024] = [0; 16 * 1024];
		for group in self.groups.iter_mut().rev() {
			let mut send = pair.server_send(server_ch, group.id);
			while group.pending > 0 {
				let mut chunk = &ZEROS[..group.pending.min(ZEROS.len() as u64) as usize];
				match send.try_write(&mut chunk) {
					Poll::Ready(Ok(n)) if n > 0 => group.pending -= n as u64,
					_ => break,
				}
			}
			if group.ended && group.pending == 0 {
				send.finish().unwrap();
			}
		}
		self.groups.retain(|group| !group.ended || group.pending > 0);

		while let Some(id) = pair.client_streams(client_ch).accept(Dir::Uni) {
			self.reading.push((id, 0));
		}
		let now = pair.time;
		let (runs, ledger) = (&mut self.runs, &self.ledger);
		self.reading.retain_mut(|(id, offset)| {
			let mut recv = pair.client_recv(client_ch, *id);
			let mut chunks = recv.test_reader();
			loop {
				match chunks.try_next(usize::MAX) {
					Poll::Ready(Ok(Some(chunk))) => {
						let (start, end) = (*offset, *offset + chunk.len() as u64);
						let ledger = &ledger[id];
						let first = ledger.partition_point(|&i| runs[i].offset + runs[i].len <= start);
						for &i in &ledger[first..] {
							let run = &mut runs[i];
							if run.offset >= end {
								break;
							}
							let n = end.min(run.offset + run.len) - start.max(run.offset);
							run.read.push((n, now));
						}
						*offset = end;
					}
					Poll::Ready(Ok(None)) => return false,
					_ => return true,
				}
			}
		});
	}

	/// What was produced in `range`, as playout time, that missed `delay`
	fn missed(&self, range: ops::Range<Instant>, delay: Duration) -> Duration {
		let bytes = (self.runs.iter())
			.filter(|run| range.contains(&run.at))
			.map(|run| run.len - run.within(delay))
			.sum::<u64>();
		Duration::from_secs_f64(bytes as f64 / MUX as f64)
	}
}

/// Step `pair` until `until`, producing, writing, and reading the multiplex at each step
fn run(pair: &mut Pair, chs: (ConnectionHandle, ConnectionHandle), mux: &mut Mux, until: Instant) {
	while pair.time < until {
		mux.pump(pair, chs);
		pair.drive_client();
		pair.drive_server();
		let next = [pair.client.next_wakeup(), pair.server.next_wakeup(), Some(mux.next)]
			.into_iter()
			.flatten()
			.min()
			.map_or(until, |at| at.min(until));
		pair.time = pair.time.max(next);
	}
}

/// moq-tokio's transport settings, with the chosen BBR3 variant
fn relay_transport(transport: &mut transport::Config, cc: bbr3::Config) {
	transport.idle_timeout = Some(IDLE);
	transport.mtu_discovery = false;
	transport.congestion = Arc::new(cc);
	transport.limits.max_streams = NonZeroU64::new(MAX_STREAMS);
	transport.limits.receive_window = NonZeroU64::new(WINDOW);
	transport.limits.stream_receive_window = NonZeroU64::new(WINDOW);
	transport.limits.send_window = NonZeroU64::new(WINDOW);
}

/// The live trunk at the instant the link returns
struct Trunk {
	pair: Pair,
	chs: (ConnectionHandle, ConnectionHandle),
	mux: Mux,
	start: Instant,
	rtt_before: Duration,
	sent_down: u64,
}

fn outage(down: Down, queue: Queue, cc: bbr3::Config) -> Trunk {
	let mut server = server_config();
	relay_transport(&mut server.transport, cc.clone());
	let mut client = client_config();
	relay_transport(&mut client.transport, cc);
	let mut pair = Pair::new(Default::default(), server);
	pair.latency = RTT / 2;
	pair.to_client = queue.link();
	pair.to_server = queue.link();
	let chs = pair.connect_with(client);
	let server_ch = chs.1;
	let mut mux = Mux::new(pair.time);

	let warm = pair.time.saturating_add(Duration::from_secs(5));
	run(&mut pair, chs, &mut mux, warm);
	let rtt_before = pair.server_conn_mut(server_ch).rtt();

	let start = pair.time;
	let sent_before = pair.server_conn_mut(server_ch).stats().udp_tx.datagrams;
	let drop = |link: &mut Link| link.loss = 1.0;
	match down {
		Down::ToClient => drop(&mut pair.to_client),
		Down::ToServer => drop(&mut pair.to_server),
		Down::Both => {
			drop(&mut pair.to_client);
			drop(&mut pair.to_server);
		}
	}
	run(&mut pair, chs, &mut mux, start.saturating_add(OUTAGE));
	pair.to_client.loss = 0.0;
	pair.to_server.loss = 0.0;
	let sent_down = pair.server_conn_mut(server_ch).stats().udp_tx.datagrams - sent_before;

	Trunk {
		pair,
		chs,
		mux,
		start,
		rtt_before,
		sent_down,
	}
}

/// Run the trunk through an outage of `down` behind `queue`, watching for `after` past the return
fn trunk(down: Down, queue: Queue, after: Duration) -> Recovery {
	let Trunk {
		mut pair,
		chs,
		mut mux,
		start,
		rtt_before,
		sent_down,
	} = outage(down, queue, bbr3::Config::kbr());
	let (client_ch, server_ch) = chs;
	let back = pair.time;

	// A direction still up carried datagrams throughout, so only a downed one says the path is back
	let (to_client, to_server) = match down {
		Down::ToClient => (true, false),
		Down::ToServer => (false, true),
		Down::Both => (true, true),
	};
	let received = |pair: &mut Pair| {
		(
			pair.client_conn_mut(client_ch).stats().udp_rx.datagrams,
			pair.server_conn_mut(server_ch).stats().udp_rx.datagrams,
		)
	};
	let (client_before, server_before) = received(&mut pair);
	let mut heard = None;
	let mut rtt_after = Duration::ZERO;
	let end = back.saturating_add(after);
	while pair.time < end {
		let step = pair.time.saturating_add(Duration::from_millis(1));
		run(&mut pair, chs, &mut mux, step);
		let (client_rx, server_rx) = received(&mut pair);
		if heard.is_none() && (!to_client || client_rx > client_before) && (!to_server || server_rx > server_before) {
			heard = Some(pair.time - back);
		}
		rtt_after = rtt_after.max(pair.server_conn_mut(server_ch).rtt());
	}
	assert!(
		!pair.server_conn_mut(server_ch).is_closed(),
		"the outage closed the connection"
	);

	let before = mux.runs.iter().filter(|run| run.at < back);
	let caught_up = (before.map(Run::whole))
		.try_fold(back, |latest, whole| Some(latest.max(whole?)))
		.map(|at| at - back);
	let late = (mux.runs.iter())
		.filter(|run| (back..back.saturating_add(GROUP)).contains(&run.at))
		.map(|run| run.whole().unwrap_or(end) - run.at)
		.max()
		.unwrap_or_default();
	let missed = DELAYS.map(|delay| Missed {
		before: mux.missed(start..back, delay),
		after: mux.missed(back..end.checked_sub(delay).unwrap_or(back), delay),
	});
	Recovery {
		heard: heard.expect("a direction the outage took down never carried a datagram again"),
		caught_up,
		late,
		missed,
		rtt: (rtt_before, rtt_after),
		sent_down,
	}
}

/// Print the recovery of every outage shape, for measuring
#[test]
#[ignore = "the outage recovery table, run nightly by `just rs quic-sim`"]
fn measure() {
	for queue in [Queue::Short, Queue::Bloated] {
		for down in [Down::ToClient, Down::ToServer, Down::Both] {
			for seed in 0..3u64 {
				entropy::reseed(seed);
				let recovery = trunk(down, queue, AFTER);
				println!("{queue:?} {down:?} seed {seed}: {recovery:?}");
			}
		}
	}
}

/// Nothing arrives during an outage, so only a probe finds the path back. The backed-off probe
/// timer finds it soon enough that what the server produces from the return on reaches the client
/// inside the relay matrix's shortest delay, 2 s, where an unbounded backoff left the path unused
/// for about that long.
#[test]
fn a_trunk_behind_bufferbloat_catches_up_inside_two_seconds() {
	let _guard = subscribe();
	let Recovery { missed, late, .. } = trunk(Down::ToClient, Queue::Bloated, Duration::from_secs(4));
	assert_eq!(
		missed[0].after,
		Duration::ZERO,
		"the trunk missed its {:?} delay after the return, a byte taking {late:?}",
		DELAYS[0]
	);
}

/// The first ACK after a two-way outage can repeat one the outage swallowed, its packet sent
/// before the outage, and the peer's report of how long it held it shows that, so the smoothed
/// round trip leaves it out instead of taking the outage as a round trip. Queueing still raises
/// it: a bufferbloated queue delays the ACK, not the peer's report.
#[test]
fn a_two_way_outage_leaves_the_rtt() {
	let _guard = subscribe();
	let window = Duration::from_secs(3);
	let Recovery {
		rtt: (before, after), ..
	} = trunk(Down::Both, Queue::Short, window);
	assert!(
		after < 2 * before,
		"the smoothed round trip went from {before:?} to {after:?}"
	);
	let Recovery {
		rtt: (before, after), ..
	} = trunk(Down::Both, Queue::Bloated, window);
	assert!(
		after > before + RTT / 2 && after < 3 * before,
		"behind a bufferbloated queue, the smoothed round trip went from {before:?} to {after:?}"
	);
}

/// Short queues expose a window stuck at its persistent-congestion minimum or at the volume
/// acknowledged across the outage. Both leave new groups waiting for the next bandwidth probe.
#[test]
fn a_trunk_behind_a_short_queue_catches_up_inside_two_seconds() {
	let _guard = subscribe();
	for (down, seed) in [(Down::ToClient, 21), (Down::Both, 0)] {
		entropy::reseed(seed);
		let recovery = trunk(down, Queue::Short, Duration::from_secs(4));
		assert_eq!(
			recovery.missed[0].after,
			Duration::ZERO,
			"{down:?} seed {seed}: {recovery:?}"
		);
	}
}

/// The old window can be far too large. Give the model a min-RTT filter window to forget
/// the 20 Mb/s path, then watch a full probe cycle on the 2 Mb/s path with a permanent backlog.
#[test]
fn a_trunk_backs_off_when_the_link_returns_narrower() {
	const NARROW: u64 = RATE / 10;
	let _guard = subscribe();
	for down in [Down::Both, Down::ToClient] {
		for queue in [Queue::Short, Queue::Bloated] {
			for (name, cc) in [("KBR", bbr3::Config::kbr()), ("BBR3", bbr3::Config::default())] {
				entropy::reseed(0);
				let Trunk {
					mut pair, chs, mut mux, ..
				} = outage(down, queue, cc);
				pair.to_client.bottleneck.as_mut().unwrap().set_rate(NARROW);
				let back = pair.time;
				run(&mut pair, chs, &mut mux, back.saturating_add(Duration::from_secs(10)));

				pair.to_client.bottleneck.as_mut().unwrap().stats = Default::default();
				let before = pair.client_conn_mut(chs.0).stats().udp_rx.bytes;
				let start = pair.time;
				run(&mut pair, chs, &mut mux, back.saturating_add(AFTER));
				let received = pair.client_conn_mut(chs.0).stats().udp_rx.bytes - before;
				let elapsed = pair.time - start;
				let stats = pair.to_client.bottleneck.unwrap().stats;
				// Keep delivering even at ProbeRTT's half-BDP target. Probe losses stay below
				// BBR's 2% loss threshold and the queue spends most of the time below half full.
				assert!(
					received * 2 >= NARROW * elapsed.as_secs(),
					"{name} {down:?} {queue:?}: {received} bytes"
				);
				assert!(
					100 * stats.dropped < 2 * (stats.dropped + u64::from(stats.queued)),
					"{name} {down:?} {queue:?}: {stats:?}"
				);
				assert!(stats.congested < elapsed / 2, "{name} {down:?} {queue:?}: {stats:?}");
			}
		}
	}
}
