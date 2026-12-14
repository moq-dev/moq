//! The work a server does for unauthenticated datagrams, the cost an attacker can make it pay: short
//! header datagrams for no connection, Initial floods it ignores or refuses on real TLS, and the
//! token log each address validation token is checked against.

use std::{
	fmt,
	hint::black_box,
	net::{Ipv6Addr, SocketAddr},
	sync::{Arc, LazyLock},
};

use bytes::BytesMut;
use kio::clock::Instant;
use kuic::{
	client,
	endpoint::{self, DatagramEvent, Dial, Endpoint, Received},
	server,
};
use rustls::pki_types::{CertificateDer, PrivateKeyDer, PrivatePkcs8KeyDer};
use swole::bench;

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
fn client_initial() -> BytesMut {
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

/// A server endpoint, the datagrams each call hands it, and what the last call left of them.
struct Flood {
	endpoint: Endpoint,
	datagrams: Vec<BytesMut>,
	pending: Vec<BytesMut>,
	buf: Vec<u8>,
}

impl Flood {
	fn new(datagrams: Vec<BytesMut>) -> Self {
		Self {
			endpoint: server(),
			datagrams,
			pending: Vec::with_capacity(BATCH),
			buf: Vec::new(),
		}
	}
}

/// Hands the next call a fresh copy of the datagrams, which it consumes.
fn refill(flood: &mut Flood) {
	flood.pending.clone_from(&flood.datagrams);
}

/// Short header datagrams whose connection IDs the server never issued: they miss every route
/// (connection IDs, path IDs, and reset tokens), then fail the authenticated generator's check.
mod dos_miss {
	use std::hint::black_box;

	use bytes::BytesMut;
	use kio::clock::Instant;
	use swole::bench;

	use super::{BATCH, Flood, received, refill, remote};

	fn flood() -> Flood {
		// A fixed-seed LCG, so both sides of a comparison send the same connection IDs.
		let mut state = 0x9e37_79b9_7f4a_7c15u64;
		let datagrams = (0..BATCH)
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
		Flood::new(datagrams)
	}

	#[bench(setup = flood, before = refill, items = BATCH)]
	fn short_header(flood: &mut Flood) {
		for (index, datagram) in flood.pending.drain(..).enumerate() {
			let event = flood
				.endpoint
				.handle(Instant::ZERO, received(remote(index), datagram), &mut flood.buf);
			black_box(event);
		}
	}
}

/// Whether a flooded server drops each attempt silently or refuses it.
#[derive(Clone, Copy)]
struct Answer {
	refuse: bool,
}

impl fmt::Display for Answer {
	fn fmt(&self, f: &mut fmt::Formatter) -> fmt::Result {
		f.write_str(if self.refuse { "refuse" } else { "ignore" })
	}
}

const ANSWERS: [Answer; 2] = [Answer { refuse: false }, Answer { refuse: true }];

fn initial_flood(answer: Answer) -> (Answer, Flood) {
	(answer, Flood::new(vec![client_initial(); BATCH]))
}

fn initial_refill((_, flood): &mut (Answer, Flood)) {
	refill(flood);
}

/// Every attempt the call started ended with it.
fn drained((_, flood): &mut (Answer, Flood)) {
	assert_eq!(flood.endpoint.open_connections(), 0);
}

/// What a server under an Initial flood does with each: decode and decrypt it, then drop the
/// attempt silently or refuse it with a sealed CONNECTION_CLOSE.
#[bench(args = ANSWERS, setup = initial_flood, before = initial_refill, after = drained, items = |_: Answer| BATCH)]
fn dos_initial((answer, flood): &mut (Answer, Flood)) {
	for (index, datagram) in flood.pending.drain(..).enumerate() {
		let Some(DatagramEvent::NewConnection(incoming)) =
			flood
				.endpoint
				.handle(Instant::ZERO, received(remote(index), datagram), &mut flood.buf)
		else {
			panic!("the Initial started no attempt");
		};
		if answer.refuse {
			black_box(flood.endpoint.refuse(incoming, &mut flood.buf).size);
		} else {
			flood.endpoint.ignore(incoming);
		}
	}
}

/// Address validation tokens checked into a log of 64 KiB: inserts while it holds a set, a fill
/// that converts the set to bloom filters, and inserts into the filters.
mod dos_token_log {
	use std::hint::black_box;

	use kuic::fuzz::TokenLog;
	use swole::bench;

	const MAX_BYTES: usize = 64 << 10;
	const EXPECTED: u64 = 100_000;
	/// Tokens per call, which a fresh log still holds in its set.
	const INSERTS: u128 = 1024;
	/// Tokens past the set's 32 KiB, so the fill converts it.
	const FILL: u128 = 8192;

	fn fresh() -> TokenLog {
		TokenLog::new(MAX_BYTES, EXPECTED)
	}

	#[bench(setup = fresh, items = INSERTS)]
	fn set(log: TokenLog) -> TokenLog {
		for nonce in 0..INSERTS {
			black_box(log.insert(nonce));
		}
		log
	}

	#[bench(setup = fresh, items = FILL)]
	fn convert(log: TokenLog) -> TokenLog {
		for nonce in 0..FILL {
			black_box(log.insert(nonce));
		}
		log
	}

	/// A converted log and the next nonce to insert.
	fn converted() -> (TokenLog, u128) {
		let log = fresh();
		for nonce in 0..FILL {
			log.insert(nonce);
		}
		(log, FILL)
	}

	#[bench(setup = converted, items = INSERTS)]
	fn bloom((log, next): &mut (TokenLog, u128)) {
		for _ in 0..INSERTS {
			black_box(log.insert(*next));
			*next += 1;
		}
	}
}

fn main() {
	swole::main();
}
