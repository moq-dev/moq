//! Endpoint handshakes and routing short header datagrams to the connection that owns their CID.
//!
//! Only `Endpoint::handle` is timed; the routed event is dropped before the connection sees it,
//! so the same datagrams replay every iteration.

use std::hint::black_box;

use bytes::{BufMut, BytesMut};
use criterion::{BatchSize, BenchmarkId, Criterion, Throughput, criterion_group, criterion_main};
use kuic::endpoint::{DatagramEvent, Received};

#[allow(
	dead_code,
	reason = "a harness shared by several benches, each using only part of it"
)]
mod common;

use common::{Pair, Setup, ThreadCpu, WriteNow};

/// Datagrams dispatched per iteration, drawn across every CID the server issued.
const BATCH: usize = 1024;

/// Connections against CIDs per connection. A client with zero-length CIDs advertises an
/// `active_connection_id_limit` of 2, otherwise 5, and the server issues that many.
fn bench_route(c: &mut Criterion<ThreadCpu>) {
	let mut group = c.benchmark_group("endpoint_route");
	group.throughput(Throughput::Elements(BATCH as u64));
	for connections in [16, 256, 4096] {
		for cids in [2, 5] {
			let mut setup = None;
			group.bench_function(
				BenchmarkId::new(format!("connections_{connections}"), format!("cids_{cids}")),
				|b| {
					let (pair, datagrams) = setup.get_or_insert_with(|| route(connections, cids));
					let remote = pair.clients[0].addr;
					let now = pair.now;
					let mut buf = Vec::new();
					b.iter_batched(
						|| datagrams.clone(),
						|datagrams| {
							for datagram in datagrams {
								let event = pair.server.endpoint.handle(
									now,
									Received {
										remote,
										local_ip: None,
										ecn: None,
										data: datagram,
										arrival: None,
									},
									&mut buf,
								);
								assert!(matches!(event, Some(DatagramEvent::ConnectionEvent(..))));
								black_box(event);
							}
						},
						BatchSize::SmallInput,
					);
				},
			);
		}
	}
	group.finish();
}

/// Connects the clients and forges one 1-RTT datagram per issued CID, in a scattered order.
fn route(connections: usize, cids: usize) -> (Pair, Vec<BytesMut>) {
	let pair = Pair::new(Setup {
		clients: connections,
		client_cid_len: if cids == 2 { 0 } else { 8 },
		// One path whatever `MOQ_QUIC_BENCH_PATHS` asks, as a path limit issues more CIDs
		server_paths: None,
		client_paths: None,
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
	(pair, datagrams)
}

fn bench_handshake(c: &mut Criterion<ThreadCpu>) {
	const HANDSHAKES: usize = 64;
	let mut group = c.benchmark_group("endpoint_handshake");
	group.throughput(Throughput::Elements(HANDSHAKES as u64));
	group.bench_function("plaintext", |b| {
		// Start each handshake from fresh endpoints. Return the pairs so their drop is untimed.
		b.iter_batched(
			|| (),
			|()| std::array::from_fn::<_, HANDSHAKES, _>(|_| Pair::new(Setup::default())),
			BatchSize::PerIteration,
		);
	});
	group.finish();
}

/// [`bench_handshake`]'s handshakes negotiating multipath with a limit of 1 or 4 paths, the
/// many-path route's own budget (`rs/kuic/README.md`)
fn bench_handshake_negotiated(c: &mut Criterion<ThreadCpu>) {
	const HANDSHAKES: usize = 64;
	let mut group = c.benchmark_group("endpoint_handshake_negotiated");
	group.throughput(Throughput::Elements(HANDSHAKES as u64));
	for paths in [1, 4] {
		group.bench_function(format!("paths_{paths}"), |b| {
			b.iter_batched(
				|| (),
				|()| std::array::from_fn::<_, HANDSHAKES, _>(|_| Pair::new(Setup::negotiated(paths))),
				BatchSize::PerIteration,
			);
		});
	}
	group.finish();
}

/// TLS 1.3 on the default rustls provider: handshakes, and 1-RTT packets sealed and opened on a
/// warmed connection, since the other benches run plaintext crypto.
fn bench_tls(c: &mut Criterion<ThreadCpu>) {
	const HANDSHAKES: usize = 16;
	const WARM: usize = 64;
	const COUNTED: usize = 64;
	let setup = || Setup {
		tls: true,
		..Setup::default()
	};
	let mut group = c.benchmark_group("endpoint_tls");
	group.throughput(Throughput::Elements(HANDSHAKES as u64));
	group.bench_function("handshake", |b| {
		b.iter_batched(
			|| (),
			|()| std::array::from_fn::<_, HANDSHAKES, _>(|_| Pair::new(setup())),
			BatchSize::PerIteration,
		);
	});
	// One stream of one packet's data at a time, so each round seals and opens a few 1-RTT packets
	let data = bytes::Bytes::from(vec![0x5a; 1000]);
	let mut pair = None;
	group.throughput(Throughput::Bytes((COUNTED * data.len()) as u64));
	group.bench_function("one_rtt", |b| {
		let pair = pair.get_or_insert_with(|| {
			let mut pair = Pair::new(setup());
			for _ in 0..WARM {
				stream(&mut pair, &data);
			}
			pair
		});
		// CodSpeed counts one call, so put the steady-state loop inside it.
		b.iter(|| {
			for _ in 0..COUNTED {
				stream(pair, &data);
			}
		});
	});
	group.finish();
}

/// Send `data` on a stream of its own and wait for the server to read it all
fn stream(pair: &mut Pair, data: &bytes::Bytes) {
	let target = pair.server.received.finished + 1;
	let conn = pair.client();
	let id = conn
		.streams()
		.open(kuic::stream::Dir::Uni, Default::default())
		.expect("stream limit");
	let mut stream = conn.send_stream(id);
	assert_eq!(stream.write_now(&mut data.clone()), data.len());
	stream.finish().unwrap();
	stream.release();
	pair.drive_until(|pair| pair.server.received.finished >= target);
	pair.settle();
}

criterion_group! {
	name = benches;
	config = common::config();
	targets = bench_route, bench_handshake, bench_handshake_negotiated, bench_tls
}
criterion_main!(benches);
