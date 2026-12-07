//! The work a server does for unauthenticated datagrams, the cost an attacker can make it pay: short
//! header datagrams for no connection, Initial floods it ignores or refuses on real TLS, and the
//! token log each address validation token is checked against.

use std::{
	hint::black_box,
	net::{Ipv6Addr, SocketAddr},
	sync::{Arc, LazyLock},
};

use bytes::BytesMut;
use criterion::{BatchSize, BenchmarkId, Criterion, Throughput, criterion_group, criterion_main};
use kio::clock::Instant;
use kuic::{
	client,
	endpoint::{self, DatagramEvent, Dial, Endpoint, Received},
	fuzz::TokenLog,
	server,
};
use rustls::pki_types::{CertificateDer, PrivateKeyDer, PrivatePkcs8KeyDer};

#[allow(
	dead_code,
	reason = "a harness shared by several benches, each using only part of it"
)]
mod common;

use common::ThreadCpu;

/// Datagrams handled per iteration.
const BATCH: usize = 256;

const SERVER: SocketAddr = SocketAddr::new(std::net::IpAddr::V6(Ipv6Addr::LOCALHOST), 4433);

fn remote(index: usize) -> SocketAddr {
	SocketAddr::new(std::net::IpAddr::V6(Ipv6Addr::LOCALHOST), 10_000 + index as u16)
}

/// A self-signed certificate for `localhost`, the server name the client dials, and its key.
static IDENTITY: LazyLock<(CertificateDer<'static>, Vec<u8>)> = LazyLock::new(|| {
	let key = rind_rcgen::KeyPair::generate_for(&rcgen::PKCS_ECDSA_P256_SHA256).expect("key");
	let mut params = rcgen::CertificateParams::new(vec!["localhost".to_string()]).expect("params");
	params.serial_number = Some(1u64.into());
	let cert = params.self_signed(&key).expect("certificate");
	(cert.der().clone(), key.serialize_der())
});

/// A server endpoint on real TLS.
fn server() -> Endpoint {
	let (cert, key) = &*IDENTITY;
	let key = PrivateKeyDer::Pkcs8(PrivatePkcs8KeyDer::from(key.clone()));
	let config = server::Config::with_single_cert(vec![cert.clone()], key).expect("server TLS");
	let mut endpoint = endpoint::Config::default();
	endpoint.server = Some(config);
	Endpoint::new(endpoint, true).expect("endpoint")
}

/// The first datagram a real TLS client sends: its padded Initial.
fn initial() -> BytesMut {
	let mut roots = rustls::RootCertStore::empty();
	roots.add(IDENTITY.0.clone()).expect("root");
	let config = client::Config::with_root_certificates(Arc::new(roots)).expect("client TLS");
	let mut endpoint = Endpoint::new(endpoint::Config::default(), true).expect("endpoint");
	let (_, mut conn) = endpoint
		.connect(
			Instant::ZERO,
			Dial {
				config: &config,
				remote: SERVER,
				server_name: "localhost",
			},
		)
		.expect("dial");
	let mut buf = Vec::new();
	let std::task::Poll::Ready(transmit) = conn.poll_transmit(&kio::Waiter::noop(), Instant::ZERO, 1, &mut buf) else {
		panic!("the client sent no Initial");
	};
	BytesMut::from(&buf[..transmit.size])
}

fn received(remote: SocketAddr, data: BytesMut) -> Received {
	Received {
		remote,
		local_ip: None,
		ecn: None,
		data,
		arrival: None,
	}
}

/// Short header datagrams whose connection IDs the server never issued: they miss every route
/// (connection IDs, path IDs, and reset tokens), then fail the authenticated generator's check.
fn bench_miss(c: &mut Criterion<ThreadCpu>) {
	let mut group = c.benchmark_group("dos_miss");
	group.throughput(Throughput::Elements(BATCH as u64));
	let mut endpoint = server();
	// A fixed-seed LCG, so both sides of a comparison send the same connection IDs.
	let mut state = 0x9e37_79b9_7f4a_7c15u64;
	let datagrams: Vec<BytesMut> = (0..BATCH)
		.map(|_| {
			state = state
				.wrapping_mul(6364136223846793005)
				.wrapping_add(1442695040888963407);
			let mut datagram = BytesMut::zeroed(1200);
			datagram[0] = 0x43;
			datagram[1..9].copy_from_slice(&state.to_be_bytes());
			datagram
		})
		.collect();
	group.bench_function("short_header", |b| {
		let mut buf = Vec::new();
		b.iter_batched(
			|| datagrams.clone(),
			|datagrams| {
				for (index, datagram) in datagrams.into_iter().enumerate() {
					let event = endpoint.handle(Instant::ZERO, received(remote(index), datagram), &mut buf);
					black_box(event);
				}
			},
			BatchSize::SmallInput,
		);
	});
	group.finish();
}

/// What a server under an Initial flood does with each: decode and decrypt it, then drop the
/// attempt silently or refuse it with a sealed CONNECTION_CLOSE.
fn bench_initial(c: &mut Criterion<ThreadCpu>) {
	let mut group = c.benchmark_group("dos_initial");
	group.throughput(Throughput::Elements(BATCH as u64));
	let initial = initial();
	for refuse in [false, true] {
		let mut endpoint = server();
		let name = if refuse { "refuse" } else { "ignore" };
		group.bench_function(BenchmarkId::from_parameter(name), |b| {
			let mut buf = Vec::new();
			b.iter_batched(
				|| vec![initial.clone(); BATCH],
				|datagrams| {
					for (index, datagram) in datagrams.into_iter().enumerate() {
						let Some(DatagramEvent::NewConnection(incoming)) =
							endpoint.handle(Instant::ZERO, received(remote(index), datagram), &mut buf)
						else {
							panic!("the Initial started no attempt");
						};
						if refuse {
							black_box(endpoint.refuse(incoming, &mut buf).size);
						} else {
							endpoint.ignore(incoming);
						}
					}
				},
				BatchSize::SmallInput,
			);
			assert_eq!(endpoint.open_connections(), 0);
		});
	}
	group.finish();
}

/// Address validation tokens checked into a log of 64 KiB: inserts while it holds a set, a fill
/// that converts the set to bloom filters, and inserts into the filters.
fn bench_token_log(c: &mut Criterion<ThreadCpu>) {
	const MAX_BYTES: usize = 64 << 10;
	const EXPECTED: u64 = 100_000;
	/// Tokens per iteration, which a fresh log still holds in its set.
	const INSERTS: u128 = 1024;
	/// Tokens past the set's 32 KiB, so the fill converts it.
	const FILL: u128 = 8192;

	let mut group = c.benchmark_group("dos_token_log");
	group.throughput(Throughput::Elements(INSERTS as u64));
	group.bench_function("set", |b| {
		b.iter_batched(
			|| TokenLog::new(MAX_BYTES, EXPECTED),
			|log| {
				for nonce in 0..INSERTS {
					black_box(log.insert(nonce));
				}
				log
			},
			BatchSize::SmallInput,
		);
	});
	group.throughput(Throughput::Elements(FILL as u64));
	group.bench_function("convert", |b| {
		b.iter_batched(
			|| TokenLog::new(MAX_BYTES, EXPECTED),
			|log| {
				for nonce in 0..FILL {
					black_box(log.insert(nonce));
				}
				log
			},
			BatchSize::SmallInput,
		);
	});
	group.throughput(Throughput::Elements(INSERTS as u64));
	let log = TokenLog::new(MAX_BYTES, EXPECTED);
	for nonce in 0..FILL {
		log.insert(nonce);
	}
	let mut next = FILL;
	group.bench_function("bloom", |b| {
		b.iter(|| {
			for _ in 0..INSERTS {
				black_box(log.insert(next));
				next += 1;
			}
		});
	});
	group.finish();
}

criterion_group! {
	name = group;
	config = common::config();
	targets = bench_miss, bench_initial, bench_token_log
}
criterion_main!(group);
