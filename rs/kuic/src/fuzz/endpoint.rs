use std::{
	net::{Ipv6Addr, SocketAddr},
	sync::LazyLock,
};

use bytes::BytesMut;
use rand::{SeedableRng, rngs::StdRng};

use super::{Plaintext, Seed, connection::CID_LEN};
use crate::{
	ConnectionId, Instant, UNIX_EPOCH,
	crypto::{HandshakeTokenKey, provider::TokenKey},
	endpoint::{self, DatagramEvent, Dial, Endpoint, Received},
	packet::{FixedLengthConnectionIdParser, Header, PartialDecode},
	token::{Token, TokenPayload},
};

const CLIENT: SocketAddr = SocketAddr::V6(std::net::SocketAddrV6::new(Ipv6Addr::LOCALHOST, 4433, 0, 0));
const SERVER: SocketAddr = SocketAddr::V6(std::net::SocketAddrV6::new(Ipv6Addr::LOCALHOST, 4434, 0, 0));

static TOKEN_KEY: LazyLock<TokenKey> =
	LazyLock::new(|| TokenKey::new(&moq_crypto::provider::rind(), &[0x51; 64]).unwrap());

/// Send raw datagrams to an endpoint, or decode bytes with the harness's token key.
pub fn endpoint(data: &[u8]) -> bool {
	let Some((&mode, data)) = data.split_first() else {
		return false;
	};
	let now = Instant::ZERO;
	let mut buf = Vec::new();
	match mode & 3 {
		0 => {
			let mut ep = Endpoint::new(
				endpoint::Config {
					server: Some(Plaintext::server()),
					rng_seed: Some([1; 32]),
					..Default::default()
				},
				true,
			)
			.unwrap();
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
			let mut ep = Endpoint::new(
				endpoint::Config {
					rng_seed: Some([0; 32]),
					..Default::default()
				},
				true,
			)
			.unwrap();
			let (handle, mut conn) = ep
				.connect(
					now,
					Dial {
						config: &Plaintext::client(),
						remote: SERVER,
						server_name: "localhost",
					},
				)
				.unwrap();
			let _ = conn.transmit(now, 1, &mut buf);
			buf.clear();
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
	let (initial, _) = PartialDecode::new(
		BytesMut::from(datagrams[0].as_slice()),
		&FixedLengthConnectionIdParser::new(CID_LEN),
		false,
	)
	.unwrap();
	let initial = initial.initial_header().unwrap();
	let retry_cid = ConnectionId::new(&[0x19; CID_LEN]);
	let mut rng = StdRng::seed_from_u64(0);
	let retry = Token::new(
		TokenPayload::Retry {
			address: CLIENT,
			orig_dst_cid: initial.dst_cid,
			issued: UNIX_EPOCH,
		},
		&mut rng,
	)
	.encode(&*TOKEN_KEY);
	let validation = Token::new(
		TokenPayload::Validation {
			ip: CLIENT.ip(),
			issued: UNIX_EPOCH,
		},
		&mut rng,
	)
	.encode(&*TOKEN_KEY);
	push(2, &retry);
	push(2, &validation);
	let mut packet = Vec::new();
	Header::Retry {
		src_cid: retry_cid,
		dst_cid: initial.src_cid,
		version: initial.version,
	}
	.encode(&mut packet, 0);
	packet.extend_from_slice(&retry);
	packet.extend_from_slice(&[0; 16]); // Plaintext's Retry integrity tag.
	push(1, &packet);
	seeds
}
