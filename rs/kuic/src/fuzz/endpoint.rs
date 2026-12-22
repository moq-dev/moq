use std::{
	net::{Ipv6Addr, SocketAddr},
	sync::{Arc, LazyLock},
};

use bytes::BytesMut;
use rand::{SeedableRng, rngs::StdRng};

use super::{Plaintext, Seed, connection::CID_LEN};
use crate::{
	ConnectionId, Instant, RandomConnectionIdGenerator, UNIX_EPOCH,
	connection::Connection,
	crypto::{HandshakeTokenKey, provider::TokenKey},
	endpoint::{self, ConnectionHandle, DatagramEvent, Dial, Endpoint, Received},
	sim::Clock,
	token::{Token, TokenPayload},
};

const CLIENT: SocketAddr = SocketAddr::V6(std::net::SocketAddrV6::new(Ipv6Addr::LOCALHOST, 4433, 0, 0));
const SERVER: SocketAddr = SocketAddr::V6(std::net::SocketAddrV6::new(Ipv6Addr::LOCALHOST, 4434, 0, 0));

/// The secret behind the token key the server seals with and the tokens decode under.
const TOKEN_SECRET: [u8; 64] = [0x51; 64];

static TOKEN_KEY: LazyLock<TokenKey> = LazyLock::new(token_key);

fn token_key() -> TokenKey {
	TokenKey::new(&moq_crypto::provider::rind(), &TOKEN_SECRET).unwrap()
}

/// A server whose keys are fixed, so a token or Retry from a seed run still decodes on replay,
/// and whose connection IDs need no authentication, so a short header for no connection reaches
/// the stateless reset.
fn server() -> Endpoint {
	let mut server = Plaintext::server();
	server.token_key = Some(Arc::new(token_key()));
	let mut config = endpoint::Config {
		server: Some(server),
		rng_seed: Some([1; 32]),
		..Default::default()
	};
	config.reset_secret = Some([0x52; 32]);
	config.cid_generator = Some(Arc::new(|| Box::new(RandomConnectionIdGenerator::new(CID_LEN))));
	Endpoint::new(config, true).unwrap()
}

/// A client dialing [`SERVER`] with zero-length connection IDs, which route the server's packets
/// by address alone, and a fixed Initial destination ID, which the server's parameters echo, so a
/// seed run's packets reach and authenticate to a replay's connection; and its first datagram.
fn client() -> (Endpoint, ConnectionHandle, Connection, Vec<u8>) {
	let mut config = endpoint::Config {
		rng_seed: Some([0; 32]),
		..Default::default()
	};
	config.cid_generator = Some(Arc::new(|| Box::new(RandomConnectionIdGenerator::new(0))));
	let mut ep = Endpoint::new(config, true).unwrap();
	let mut dial = Plaintext::client();
	dial.initial_dst_cid_provider = Arc::new(|| ConnectionId::new(&[0x1d; CID_LEN]));
	// Multipath refuses zero-length CIDs, whatever path limit the tests give every config
	dial.transport.max_paths = None;
	let (handle, mut conn) = ep
		.connect(
			Instant::ZERO,
			Dial {
				config: &dial,
				remote: SERVER,
				server_name: "localhost",
			},
		)
		.unwrap();
	let mut buf = Vec::new();
	let (transmit, _) = conn.transmit(Instant::ZERO, 1, &mut buf).expect("the client's Initial");
	buf.truncate(transmit.size);
	(ep, handle, conn, buf)
}

/// A mode byte, then a datagram from a client to a server, a datagram from a server to a dialing
/// client, or a token: raw, or as the payload to seal under the harness's key.
pub fn endpoint(data: &[u8]) -> bool {
	let Some((&mode, data)) = data.split_first() else {
		return false;
	};
	let now = Instant::ZERO;
	// A fixed wall time, so the tokens a run checks expire alike on every replay
	let clock = Clock::new(now);
	let _clock = clock.enter(now);
	let mut buf = Vec::new();
	match mode & 3 {
		0 => {
			let mut ep = server();
			match ep.handle(now, received(CLIENT, data), &mut buf) {
				Some(DatagramEvent::NewConnection(incoming)) => {
					if let Ok(accepting) = ep.start_accept(incoming, now, &mut buf) {
						// Until finish_accept, a retransmitted Initial belongs in the pending buffer.
						buf.clear();
						assert!(ep.handle(now, received(CLIENT, data), &mut buf).is_none());
						let accepted = ep.finish_accept(accepting.accept(), &mut buf);
						assert_eq!(ep.open_connections(), usize::from(accepted.is_ok()));
					}
					true
				}
				event => event.is_some(),
			}
		}
		1 => {
			let (mut ep, handle, mut conn, _) = client();
			if let Some(DatagramEvent::ConnectionEvent(routed, event)) =
				ep.handle(now, received(SERVER, data), &mut buf)
			{
				assert_eq!(routed, handle);
				conn.handle_event(event);
				true
			} else {
				false
			}
		}
		2 => decode_token(data),
		_ => {
			// Locally authenticate the bytes so mutations reach the parser behind the AEAD check.
			let nonce = [0; 16];
			let mut sealed = data.to_vec();
			TOKEN_KEY.aead_from_hkdf(&nonce).seal(&mut sealed, &[]).unwrap();
			sealed.extend_from_slice(&nonce);
			decode_token(&sealed)
		}
	}
}

fn received(remote: SocketAddr, data: &[u8]) -> Received {
	Received {
		remote,
		local_ip: Some(Ipv6Addr::LOCALHOST.into()),
		ecn: None,
		data: BytesMut::from(data),
		arrival: None,
	}
}

fn decode_token(data: &[u8]) -> bool {
	let Some(token) = Token::decode(&*TOKEN_KEY, data) else {
		return false;
	};
	assert_eq!(
		token.encode(&*TOKEN_KEY),
		data,
		"decoded token changed across a re-encode"
	);
	true
}

#[expect(clippy::panic, reason = "fuzzing must report invariant violations as crashes")]
pub(super) fn seeds(datagrams: &[Vec<u8>]) -> Vec<Seed> {
	let mut seeds = Vec::new();
	let mut push = |mode, bytes: &[u8]| {
		let mut data = vec![mode];
		data.extend_from_slice(bytes);
		seeds.push(Seed {
			target: "endpoint",
			data,
		});
	};
	for datagram in datagrams {
		push(0, datagram);
	}

	let now = Instant::ZERO;
	let clock = Clock::new(now);
	let _clock = clock.enter(now);
	let mut buf = Vec::new();

	// The server retries the client, which answers with an Initial carrying the Retry token.
	let (mut client_ep, _, mut conn, initial) = client();
	push(0, &initial);
	let mut ep = server();
	let Some(DatagramEvent::NewConnection(incoming)) = ep.handle(now, received(CLIENT, &initial), &mut buf) else {
		panic!("the client's Initial started no attempt");
	};
	let transmit = ep.retry(incoming, &mut buf).expect("a first Initial may retry");
	let retry = buf[..transmit.size].to_vec();
	push(1, &retry);
	let Some(DatagramEvent::ConnectionEvent(_, event)) = client_ep.handle(now, received(SERVER, &retry), &mut buf)
	else {
		panic!("the Retry reached no connection");
	};
	conn.handle_event(event);
	buf.clear();
	// Pacing holds the second Initial until the client's next timer.
	let paced = conn.poll_timeout().expect("the pacer's timer");
	let (transmit, _) = conn.transmit(paced, 1, &mut buf).expect("the Initial after the Retry");
	push(0, &buf[..transmit.size]);

	// The server accepts, and its first flight answers the client.
	let (_, _, _, initial) = client();
	let mut ep = server();
	let Some(DatagramEvent::NewConnection(incoming)) = ep.handle(now, received(CLIENT, &initial), &mut buf) else {
		panic!("the client's Initial started no attempt");
	};
	let (_, mut accepted) = ep.accept(incoming, now, &mut buf).expect("accepted");
	buf.clear();
	while let Some((transmit, _)) = accepted.transmit(now, 1, &mut buf) {
		push(1, &buf[..transmit.size]);
		buf.clear();
	}

	// Tokens, sealed and as the payloads mode 3 seals.
	let mut rng = StdRng::seed_from_u64(0);
	let payloads = [
		TokenPayload::Retry {
			address: CLIENT,
			orig_dst_cid: ConnectionId::new(&[0x19; CID_LEN]),
			issued: UNIX_EPOCH,
		},
		TokenPayload::Validation {
			ip: CLIENT.ip(),
			issued: UNIX_EPOCH,
		},
	];
	for payload in payloads {
		let token = Token::new(payload, &mut rng).encode(&*TOKEN_KEY);
		push(2, &token);
		let (sealed, nonce) = token.split_at(token.len() - 16);
		let mut sealed = sealed.to_vec();
		let plain = TOKEN_KEY.aead_from_hkdf(nonce).open(&mut sealed, &[]).unwrap();
		push(3, plain);
	}
	seeds
}

#[cfg(test)]
mod tests {
	use super::*;

	/// The seeds reach past routing on a replay: each server datagram reaches the dialing client's
	/// connection without closing it, the Initial answering the Retry validates the client's
	/// address, and each token decodes.
	#[test]
	fn seeds_replay() {
		let seeds = seeds(&super::super::connection::datagrams());
		let clock = Clock::new(Instant::ZERO);
		let _clock = clock.enter(Instant::ZERO);
		let mut flight = 0;
		let mut validated = false;
		for seed in &seeds {
			let (&mode, data) = seed.data.split_first().unwrap();
			match mode {
				0 => {
					let mut buf = Vec::new();
					if let Some(DatagramEvent::NewConnection(incoming)) =
						server().handle(Instant::ZERO, received(CLIENT, data), &mut buf)
					{
						validated |= incoming.remote_address_validated();
					}
				}
				1 => {
					let (mut ep, _, mut conn, _) = client();
					let Some(DatagramEvent::ConnectionEvent(_, event)) =
						ep.handle(Instant::ZERO, received(SERVER, data), &mut Vec::new())
					else {
						panic!("a server datagram reached no connection");
					};
					conn.handle_event(event);
					assert!(conn.error().is_none(), "the client refused a seed: {:?}", conn.error());
					flight += 1;
				}
				_ => assert!(endpoint(&seed.data), "a mode {mode} seed did not decode"),
			}
		}
		assert!(flight >= 2, "the Retry and the server's first flight");
		assert!(validated, "no Initial carried a valid Retry token");
	}
}
