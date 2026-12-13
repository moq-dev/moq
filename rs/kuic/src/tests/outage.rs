//! A trunk through a link outage: a server streaming a constant multiplex to a client over a
//! 20 Mb/s, 100 ms path loses one or both directions for 5 s, and the path coming back is used
//! within about a round trip, with the outage leaving no trace in the round-trip estimate

use super::*;
use crate::sim::{Bottleneck, Link};

/// The path's round trip
const RTT: Duration = Duration::from_millis(100);
/// The bottleneck's rate, 20 Mb/s
const RATE: u64 = 2_500_000;
/// The multiplex's rate, 9.95 Mb/s
const MUX: u64 = 1_243_750;
/// How often the server writes the multiplex
const TICK: Duration = Duration::from_millis(10);
/// How long each stream carries the multiplex, as MoQ opens one per group
const GROUP: Duration = Duration::from_secs(1);
/// How long the link is down
const OUTAGE: Duration = Duration::from_secs(5);
/// moq-tokio's idle timeout, from which the keep-alive interval derives
const IDLE: Duration = Duration::from_secs(10);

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
struct Recovery {
	/// From the return until the client first heard the server
	heard: Duration,
	/// From the return until the client held every stream the server opened before it
	caught_up: Option<Duration>,
	/// The server's smoothed round trip before the outage, and the most it reached after
	rtt: (Duration, Duration),
	/// The datagrams the server sent during the outage
	sent_down: u64,
}

/// The server's multiplex: one stream per [`GROUP`], written every [`TICK`]
struct Mux {
	stream: Option<(StreamId, Instant)>,
	next: Instant,
	/// The bytes the server's streams took
	written: u64,
	/// The client's streams still open
	reading: Vec<StreamId>,
	/// The last stream opened before the return, once the link is back
	cut: Option<StreamId>,
	/// The bytes the client read of streams up to `cut`, or of all before it is set
	read: u64,
}

impl Mux {
	fn new(now: Instant) -> Self {
		Self {
			stream: None,
			next: now,
			written: 0,
			reading: Vec::new(),
			cut: None,
			read: 0,
		}
	}

	/// End the group the link comes back in, so the streams opened before the return hold all
	/// and only what was written before it
	fn cut(&mut self, pair: &mut Pair, server_ch: ConnectionHandle) {
		if let Some((s, _)) = self.stream.take() {
			let _ = pair.server_send(server_ch, s).finish();
			self.cut = Some(s);
		}
	}

	/// Write what is due by `now` and read what arrived
	fn pump(&mut self, pair: &mut Pair, (client_ch, server_ch): (ConnectionHandle, ConnectionHandle)) {
		while self.next <= pair.time {
			let at = self.next;
			self.next = at.saturating_add(TICK);
			if let Some((s, opened)) = self.stream
				&& at - opened >= GROUP
			{
				let _ = pair.server_send(server_ch, s).finish();
				self.stream = None;
			}
			let s = match self.stream {
				Some((s, _)) => s,
				None => {
					let Some(s) = pair.server_streams(server_ch).open(Dir::Uni, Default::default()) else {
						continue;
					};
					self.stream = Some((s, at));
					s
				}
			};
			let chunk = vec![0u8; (MUX * TICK.as_millis() as u64 / 1000) as usize];
			if let Poll::Ready(Ok(n)) = pair.server_send(server_ch, s).try_write(&mut &chunk[..]) {
				self.written += n as u64;
			}
		}
		while let Some(id) = pair.client_streams(client_ch).accept(Dir::Uni) {
			self.reading.push(id);
		}
		let mut read = 0;
		let cut = self.cut;
		self.reading.retain(|&id| {
			let counted = cut.is_none_or(|cut| id <= cut);
			let mut recv = pair.client_recv(client_ch, id);
			let mut chunks = recv.test_reader();
			loop {
				match chunks.try_next(usize::MAX) {
					Poll::Ready(Ok(Some(chunk))) => read += counted as u64 * chunk.len() as u64,
					Poll::Ready(Ok(None)) => return false,
					_ => return true,
				}
			}
		});
		self.read += read;
	}
}

/// Step `pair` until `until`, writing and reading the multiplex at each step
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

fn trunk(down: Down, queue: Queue) -> Recovery {
	let mut server = server_config();
	server.transport.idle_timeout = Some(IDLE);
	let mut client = client_config();
	client.transport.idle_timeout = Some(IDLE);
	let mut pair = Pair::new(Default::default(), server);
	pair.latency = RTT / 2;
	pair.to_client = queue.link();
	pair.to_server = queue.link();
	let chs = pair.connect_with(client);
	let (client_ch, server_ch) = chs;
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
	let back = pair.time;
	mux.cut(&mut pair, server_ch);
	let sent_down = pair.server_conn_mut(server_ch).stats().udp_tx.datagrams - sent_before;
	let backlog = mux.written;

	let heard_before = pair.client_conn_mut(client_ch).stats().udp_rx.datagrams;
	let mut heard = None;
	let mut caught_up = None;
	let mut rtt_after = Duration::ZERO;
	let end = back.saturating_add(Duration::from_secs(10));
	while pair.time < end {
		let step = pair.time.saturating_add(Duration::from_millis(1));
		run(&mut pair, chs, &mut mux, step);
		let now = pair.time - back;
		if heard.is_none() && pair.client_conn_mut(client_ch).stats().udp_rx.datagrams > heard_before {
			heard = Some(now);
		}
		if caught_up.is_none() && mux.read >= backlog {
			caught_up = Some(now);
		}
		rtt_after = rtt_after.max(pair.server_conn_mut(server_ch).rtt());
	}
	assert!(
		!pair.server_conn_mut(server_ch).is_closed(),
		"the outage closed the connection"
	);
	Recovery {
		heard: heard.expect("the client never heard the server again"),
		caught_up,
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
				let recovery = trunk(down, queue);
				println!("{queue:?} {down:?} seed {seed}: {recovery:?}");
			}
		}
	}
}

/// The first ACK after a two-way outage can repeat one the outage swallowed, its packet sent
/// before the outage, and the peer's report of how long it held it shows that, so the smoothed
/// round trip leaves it out instead of taking the outage as a round trip. Queueing still raises
/// it: a bufferbloated queue delays the ACK, not the peer's report.
#[test]
fn a_two_way_outage_leaves_the_rtt() {
	let _guard = subscribe();
	let Recovery {
		rtt: (before, after), ..
	} = trunk(Down::Both, Queue::Short);
	assert!(
		after < 2 * before,
		"the smoothed round trip went from {before:?} to {after:?}"
	);
	let Recovery {
		rtt: (before, after), ..
	} = trunk(Down::Both, Queue::Bloated);
	assert!(
		after > before + RTT / 2 && after < 3 * before,
		"behind a bufferbloated queue, the smoothed round trip went from {before:?} to {after:?}"
	);
}
