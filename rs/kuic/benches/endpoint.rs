//! Endpoint handshakes, routing short header datagrams to the connection that owns their CID, and
//! real TLS.
//!
//! Routing times only `Endpoint::handle`; the routed event is dropped before the connection sees
//! it, so the same datagrams replay every call.

use std::{fmt, hint::black_box};

use bytes::{BufMut, BytesMut};
use kuic::endpoint::{DatagramEvent, Received};
use swole::bench;

#[expect(
	dead_code,
	reason = "a harness shared by several benches, each using only part of it"
)]
mod common;

use common::{Pair, Setup};

/// Datagrams dispatched per call, drawn across every CID the server issued.
const BATCH: usize = 1024;

/// Connections against CIDs per connection. A client with zero-length CIDs advertises an
/// `active_connection_id_limit` of 2, otherwise 5, and the server issues that many.
#[derive(Clone, Copy)]
struct Case {
	connections: usize,
	cids: usize,
}

impl fmt::Display for Case {
	fn fmt(&self, f: &mut fmt::Formatter) -> fmt::Result {
		write!(f, "connections_{}/cids_{}", self.connections, self.cids)
	}
}

fn cases() -> Vec<Case> {
	[16, 256, 4096]
		.into_iter()
		.flat_map(|connections| [2, 5].map(|cids| Case { connections, cids }))
		.collect()
}

/// A connected server, the datagrams it routes, and the copy the next call consumes.
struct Route {
	pair: Pair,
	datagrams: Vec<BytesMut>,
	pending: Vec<BytesMut>,
	buf: Vec<u8>,
}

/// Refills the datagrams a call consumes, outside the measurement.
fn refill(route: &mut Route) {
	route.pending.clone_from(&route.datagrams);
}

#[bench(args = cases(), setup = route, before = refill, items = |_: Case| BATCH)]
fn endpoint_route(route: &mut Route) {
	let remote = route.pair.clients[0].addr;
	let now = route.pair.now;
	for datagram in route.pending.drain(..) {
		let event = route.pair.server.endpoint.handle(
			now,
			Received {
				remote,
				local_ip: None,
				ecn: None,
				data: datagram,
				arrival: None,
			},
			&mut route.buf,
		);
		assert!(matches!(event, Some(DatagramEvent::ConnectionEvent(..))));
		black_box(event);
	}
}

/// Connects the clients and forges one 1-RTT datagram per issued CID, in a scattered order.
fn route(case: Case) -> Route {
	let Case { connections, cids } = case;
	let pair = Pair::new(Setup {
		clients: connections,
		client_cid_len: if cids == 2 { 0 } else { 8 },
		..Default::default()
	});
	let issued = pair.server_cids.lock().unwrap().clone();
	assert_eq!(
		issued.len(),
		connections * cids,
		"server issued an unexpected number of CIDs"
	);

	// A fixed-seed LCG, so both sides of a comparison route the same scattered sequence.
	let mut state = 0x2545_f491_4f6c_dd1du64;
	let datagrams = (0..BATCH)
		.map(|_| {
			state = state
				.wrapping_mul(6364136223846793005)
				.wrapping_add(1442695040888963407);
			let cid = issued[(state >> 33) as usize % issued.len()];
			let mut datagram = BytesMut::with_capacity(1200);
			datagram.put_u8(0x40 | 0x03);
			datagram.put_slice(&cid);
			datagram.resize(1200, 0);
			datagram
		})
		.collect();
	Route {
		pair,
		datagrams,
		pending: Vec::new(),
		buf: Vec::new(),
	}
}

mod endpoint_handshake {
	use swole::bench;

	use super::common::{Pair, Setup};

	/// Handshakes completed per call.
	const HANDSHAKES: usize = 64;

	/// Each handshake starts from fresh endpoints. Returns the pairs, so their drop stays outside
	/// the measurement.
	#[bench(items = HANDSHAKES)]
	fn plaintext() -> [Pair; HANDSHAKES] {
		std::array::from_fn(|_| Pair::new(Setup::default()))
	}

	/// [`plaintext`]'s handshakes negotiating multipath at a limit of one path, which move to the
	/// many-path route as they complete
	#[bench(items = HANDSHAKES)]
	fn plaintext_negotiated() -> [Pair; HANDSHAKES] {
		std::array::from_fn(|_| Pair::new(Setup::negotiated(1)))
	}

	/// [`plaintext_negotiated`] at a limit of four paths, which issues a connection ID for each
	/// path ID either end may open
	#[bench(items = HANDSHAKES)]
	fn plaintext_negotiated4() -> [Pair; HANDSHAKES] {
		std::array::from_fn(|_| Pair::new(Setup::negotiated(4)))
	}
}

/// TLS 1.3 on the process's rustls provider, since the other benches run plaintext crypto.
mod endpoint_tls {
	use swole::bench;

	use super::common::{Pair, Setup, StreamsNow, WriteNow};

	/// Handshakes completed per call.
	const HANDSHAKES: usize = 16;
	/// Streams sent before timing, to warm the connection past its first key update.
	const WARM: usize = 64;
	/// Streams sent per call.
	const COUNTED: usize = 16;
	/// One stream's payload: the 64 KiB `send_write_counted` sends on plaintext crypto.
	const STREAM: usize = 64 << 10;

	fn setup() -> Setup {
		Setup {
			tls: true,
			..Setup::default()
		}
	}

	/// Each pair builds its own configs, so no handshake resumes a session an earlier one cached.
	/// Returns the pairs, so their drop stays outside the measurement.
	#[bench(items = HANDSHAKES)]
	fn handshake() -> [Pair; HANDSHAKES] {
		std::array::from_fn(|_| Pair::new(setup()))
	}

	/// A connected pair past its first key update, and the payload each stream carries.
	struct Warm {
		pair: Pair,
		data: bytes::Bytes,
	}

	fn warm() -> Warm {
		let data = bytes::Bytes::from(vec![0x5a; STREAM]);
		let mut pair = Pair::new(setup());
		for _ in 0..WARM {
			stream(&mut pair, &data);
		}
		// A connection's first key update comes within its first 1000 1-RTT packets, at a count
		// its seed picks (`key_phase_size`), so warm well past it to keep it out of the count.
		let sent = pair.client().stats().path.sent_packets;
		assert!(sent > 2000, "warmed by only {sent} packets");
		Warm { pair, data }
	}

	/// Full 1-RTT packets sealed and opened on a warmed connection.
	#[bench(setup = warm, bytes = COUNTED * STREAM)]
	fn one_rtt(warm: &mut Warm) {
		for _ in 0..COUNTED {
			stream(&mut warm.pair, &warm.data);
		}
	}

	/// Send `data` on a stream of its own and wait for the server to read it all
	fn stream(pair: &mut Pair, data: &bytes::Bytes) {
		let target = pair.server.received.finished + 1;
		let conn = pair.client();
		let id = conn.streams().open_now(kuic::stream::Dir::Uni, Default::default());
		let mut stream = conn.send_stream(id);
		assert_eq!(stream.write_now(&mut data.clone()), data.len());
		stream.finish().unwrap();
		stream.release();
		pair.drive_until(|pair| pair.server.received.finished >= target);
		pair.settle();
	}
}

fn main() {
	swole::main();
}
