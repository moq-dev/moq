use super::*;
use super::{receive::PacketTime, spaces::NumberSpace};
use crate::{
	Frame, Side, TransportErrorCode, client,
	endpoint::{self, Dial, Endpoint},
	packet::{FixedLengthConnectionIdParser, PartialDecode},
};

fn client_config() -> client::Config {
	let key = rind_rcgen::KeyPair::generate_for(&rcgen::PKCS_ECDSA_P256_SHA256).unwrap();
	let mut params = rcgen::CertificateParams::new(vec!["localhost".into()]).unwrap();
	params.serial_number = Some(1u64.into());
	let cert = params.self_signed(&key).unwrap();
	let mut roots = rustls::RootCertStore::empty();
	roots.add(cert.der().clone()).unwrap();
	client::Config::with_root_certificates(Arc::new(roots)).unwrap()
}

#[test]
fn unnumbered_packets_do_not_extend_idle() {
	let config = client_config();
	let mut endpoint = Endpoint::new(endpoint::Config::default(), true).unwrap();
	let now = Instant::ZERO;
	let (_, mut conn) = endpoint
		.connect(
			now,
			Dial {
				config: &config,
				remote: "[::1]:4433".parse().unwrap(),
				server_name: "localhost",
			},
		)
		.unwrap();
	let conn = conn.one();
	let later = Duration::from_secs(1);

	let handshake_deadline = conn.timers.get(Timer::Idle);
	let now = now.saturating_add(later);
	conn.on_packet_authenticated(
		PacketTime::live(now),
		route::OnlyPath,
		SpaceId::Initial,
		None,
		None,
		false,
	);
	assert_eq!(conn.timers.get(Timer::Idle), handshake_deadline);

	conn.state.establish();
	conn.idle_timeout = Some(Duration::from_secs(10));
	conn.on_packet_authenticated(
		PacketTime::live(now),
		route::OnlyPath,
		SpaceId::Data,
		None,
		Some(0),
		false,
	);
	let deadline = conn.timers.get(Timer::Idle).unwrap();
	conn.permit_idle_reset = false;

	// Version Negotiation and Retry go through the receive accounting without a packet number.
	conn.on_packet_authenticated(
		PacketTime::live(now.saturating_add(later)),
		route::OnlyPath,
		SpaceId::Initial,
		None,
		None,
		false,
	);
	assert_eq!(conn.timers.get(Timer::Idle), Some(deadline));
	assert!(!conn.permit_idle_reset);
	conn.handle_timeout(deadline);
	assert!(matches!(conn.error(), Some(Error::TimedOut)));
}

#[test]
fn large_initial_token_leaves_room_for_close() {
	let config = client_config();
	// With 40 bytes of header overhead, a 16-byte tag, and a 35-byte ACK,
	// a 1084-byte token leaves exactly ConnectionClose::SIZE_BOUND bytes.
	for (token_len, ack_fits) in [
		(1083, true),
		(1084, true),
		(1085, false),
		(1100, false),
		// Exactly enough frame space for CONNECTION_CLOSE alone.
		(1119, false),
	] {
		config.token_store.insert("localhost", vec![0; token_len].into());
		let mut endpoint = Endpoint::new(endpoint::Config::default(), true).unwrap();
		let now = Instant::now();
		let (_, mut conn) = endpoint
			.connect(
				now,
				Dial {
					config: &config,
					remote: "[::1]:4433".parse().unwrap(),
					server_name: "localhost",
				},
			)
			.unwrap();
		let conn = conn.one();
		let keys = conn.crypto.initial_keys(conn.orig_dst_cid, Side::Server);
		let space = &mut conn.paths[route::OnlyPath].spaces[SpaceId::Initial];
		for pn in (0..32).step_by(2) {
			space.pending_acks.insert_one(pn, now);
			space.dedup.insert(pn);
			space.pending_acks.packet_received(now, pn, true, &space.dedup);
		}
		conn.close(now, 0u32.into(), String::new());
		let mut buf = Vec::new();
		assert!(conn.transmit(now, 1, &mut buf).is_some());
		assert!(buf.len() <= 1200);
		assert!(matches!(conn.state.phase(), Phase::Closed { send_close: false, .. }));

		let (packet, rest) =
			PartialDecode::new(buf.as_slice().into(), &FixedLengthConnectionIdParser::new(0), false).unwrap();
		assert!(rest.is_none());
		let mut packet = packet.finish(Some(&*keys.header.remote)).unwrap();
		assert_eq!(packet.header_data.len(), 40 + token_len);
		keys.packet
			.remote
			.decrypt(crate::path::Id::ZERO, 0, &packet.header_data, &mut packet.payload)
			.unwrap();
		let mut frames = frame::Iter::new(packet.payload.freeze(), false)
			.unwrap()
			.map(Result::unwrap)
			.filter(|frame| !matches!(frame, Frame::Padding));
		if ack_fits {
			assert!(matches!(frames.next(), Some(Frame::Ack(_))), "token {token_len}");
		}
		assert!(
			matches!(
				frames.next(),
				Some(Frame::Close(Close::Connection(frame::ConnectionClose {
					error_code: TransportErrorCode::APPLICATION_ERROR,
					..
				})))
			),
			"token {token_len}"
		);
		assert!(frames.next().is_none());
	}
}

#[test]
fn negotiate_max_idle_timeout_commutative() {
	let test_params = [
		(None, None, None),
		(None, Some(VarInt(0)), None),
		(None, Some(VarInt(2)), Some(Duration::from_millis(2))),
		(Some(VarInt(0)), Some(VarInt(0)), None),
		(Some(VarInt(2)), Some(VarInt(0)), Some(Duration::from_millis(2))),
		(Some(VarInt(1)), Some(VarInt(4)), Some(Duration::from_millis(1))),
	];

	for (left, right, result) in test_params {
		assert_eq!(negotiate_max_idle_timeout(left, right), result);
		assert_eq!(negotiate_max_idle_timeout(right, left), result);
	}
}

/// An ACK whose ranges leave no room for the Receive Timestamps field, or only room reserved for
/// other frames, goes out plain rather than not at all, one with room reports what fits, and
/// either way the log forgets every arrival the ACK covered
#[test]
fn ack_fits_receive_timestamps_to_its_room() {
	let now = Instant::now();
	let mut space = NumberSpace::new(now);
	for pn in [0, 2, 4] {
		space.pending_acks.insert_one(pn, now);
	}
	let ranges = space.pending_acks.ranges().clone();
	let header = |timestamps| {
		let mut buf = Vec::new();
		frame::Ack::encode(0, &ranges, None, timestamps, &mut buf);
		buf.len()
	};
	for (room, reserve, ty, reported) in [
		(header(true), 0, frame::FrameType::ACK, 0),
		(header(true) + 1, 0, frame::FrameType::ACK_RECEIVE_TIMESTAMPS, 0),
		(1200, 0, frame::FrameType::ACK_RECEIVE_TIMESTAMPS, 3),
		(1200, 1200 - header(true), frame::FrameType::ACK, 0),
	] {
		let mut log = receive_timestamps::Log::new(32, 0);
		for pn in [0, 2, 4] {
			log.received(pn, now, usize::MAX);
		}
		let mut sent = SentFrames::default();
		let mut buf = Vec::new();
		Conn::<One>::try_populate_acks(
			now,
			None,
			false,
			Some(&mut log),
			&mut sent,
			&mut space,
			&mut buf,
			&mut stats::FrameCounters::default(),
			room,
			reserve,
			false,
		);
		assert_eq!(sent.largest_acked, Some(4), "room {room}, reserve {reserve}");
		assert!(buf.len() <= room, "room {room}, reserve {reserve}");
		let frames = frame::Iter::new(buf.into(), false)
			.unwrap()
			.collect::<Result<Vec<_>, _>>()
			.unwrap();
		let [Frame::Ack(ack)] = &frames[..] else {
			panic!("incorrect frames {frames:?}");
		};
		assert_eq!(frames[0].ty(), ty, "room {room}, reserve {reserve}");
		assert_eq!(
			ack.receive_timestamps().map_or(0, Iterator::count),
			reported,
			"room {room}, reserve {reserve}"
		);
		assert!(!log.any(&ranges), "room {room}, reserve {reserve}");
	}
}
