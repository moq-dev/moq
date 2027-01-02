use bytes::{Buf, BufMut, Bytes};

use super::*;
use crate::{
	StreamId, TransportErrorCode, coding::BufMutExt, connection::waits::Counter, frame::FrameType, recv, send,
};

/// Two connections joined by an in-memory transport, on a clock the test advances
struct Pair {
	client: Connection,
	server: Connection,
	now: Instant,
}

impl Pair {
	fn new(config: Config) -> Self {
		Self::with(config.clone(), config)
	}

	fn with(client: Config, server: Config) -> Self {
		let now = Instant::now();
		let mut pair = Self {
			client: Connection::new(client, Side::Client, now),
			server: Connection::new(server, Side::Server, now),
			now,
		};
		pair.drive();
		pair
	}

	/// Exchange records until neither side has anything to write
	fn drive(&mut self) {
		loop {
			let mut idle = true;
			while let Some(record) = self.client.transmit(self.now) {
				self.server.handle_record(record, self.now);
				idle = false;
			}
			while let Some(record) = self.server.transmit(self.now) {
				self.client.handle_record(record, self.now);
				idle = false;
			}
			if idle {
				return;
			}
		}
	}

	fn advance(&mut self, by: Duration) {
		self.now = self.now.saturating_add(by);
		self.client.handle_timeout(self.now);
		self.server.handle_timeout(self.now);
	}
}

fn config(version: Version) -> Config {
	Config {
		version,
		..Config::default()
	}
}

/// Read every byte currently available on `id`
fn read_all(conn: &mut Connection, id: StreamId) -> (Vec<u8>, bool) {
	let mut recv = conn.recv_stream(id);
	let mut lease = match recv.try_lease(1) {
		Poll::Pending => return (Vec::new(), false),
		Poll::Ready(result) => result.expect("read"),
	};
	let fin = lease.is_fin();
	let data = lease.copy_to_bytes(lease.remaining()).to_vec();
	recv.release(lease);
	(data, fin)
}

fn lost(conn: &mut Connection) -> Option<ConnectionError> {
	conn.error().cloned()
}

#[test]
fn handshake() {
	for &version in Version::ALL {
		let mut pair = Pair::new(config(version));
		assert!(pair.client.is_established(), "{version:?}");
		assert!(pair.server.is_established(), "{version:?}");
		for conn in [&mut pair.client, &mut pair.server] {
			assert_eq!(conn.poll_connected(&kio::Waiter::noop()), Poll::Ready(Ok(())));
			assert!(conn.error().is_none());
		}
	}
}

#[test]
fn streams_carry_data_and_fin() {
	for &version in Version::ALL {
		let mut pair = Pair::new(config(version));
		let id = pair.client.streams().open(Dir::Bi, send::Options::default()).unwrap();
		let payload = vec![7u8; 100_000];
		let mut sent = 0;
		while sent < payload.len() {
			sent += pair.client.send_stream(id).write(&mut &payload[sent..]).unwrap();
			pair.drive();
		}
		pair.client.send_stream(id).finish().unwrap();
		let end = Counter::new();
		assert!(pair.client.send_stream(id).poll_end(&end).is_pending());
		pair.drive();

		assert_eq!(pair.server.streams().accept(Dir::Bi), Some(id));
		let mut received = Vec::new();
		loop {
			let (data, fin) = read_all(&mut pair.server, id);
			received.extend(data);
			pair.drive();
			if fin {
				break;
			}
		}
		assert_eq!(received, payload, "{version:?}");
		// Serializing the FIN acknowledged it
		assert_eq!(end.wakes(), 1);
		assert_eq!(
			pair.client.send_stream(id).poll_end(&end),
			Poll::Ready(Ok(send::End::Finished))
		);
	}
}

/// Every byte received returns its connection credit, whether read, dropped unread, or
/// arriving after STOP_SENDING, so a long-lived session never stalls on MAX_DATA
#[test]
fn credit_returns_for_unread_and_stopped_streams() {
	let mut cfg = config(Version::QMux02);
	cfg.limits.receive_window = NonZeroU64::new(64 << 10);
	cfg.limits.stream_receive_window = NonZeroU64::new(32 << 10);
	let mut pair = Pair::new(cfg);
	let chunk = vec![1u8; 16 << 10];

	// Far more than the connection window, a stream at a time
	for round in 0..64 {
		let id = pair.client.streams().open(Dir::Uni, send::Options::default()).unwrap();
		assert_eq!(
			pair.client.send_stream(id).write(&mut &chunk[..]).unwrap(),
			chunk.len(),
			"round {round}"
		);
		pair.drive();

		let accepted = pair.server.streams().accept(Dir::Uni).unwrap();
		match round % 2 {
			// Stopped before the rest arrives, which then arrives anyway
			0 => {
				pair.server.recv_stream(accepted).stop(VarInt::from_u32(1)).unwrap();
				let _ = pair.client.send_stream(id).try_write(&mut &chunk[..]);
			}
			// Read to the end
			_ => {
				pair.client.send_stream(id).finish().unwrap();
				pair.drive();
				let (data, fin) = read_all(&mut pair.server, accepted);
				assert_eq!(data.len(), chunk.len());
				assert!(fin);
			}
		}
		pair.drive();
	}
	assert!(pair.client.is_established());
	assert!(pair.server.is_established());
}

/// Bidirectional streams start with the smaller window they are given, and a waiting read brings
/// the rest
/// A reader between polls is about to read what arrived meanwhile, so a full connection window
/// never evicts its stream ([#13449](https://github.com/moq-dev/moq/issues/13449)).
#[test]
fn a_reader_between_polls_keeps_its_stream() {
	let mut cfg = config(Version::QMux02);
	cfg.limits.receive_window = NonZeroU64::new(1024);
	let mut pair = Pair::new(cfg);
	let id = pair.client.streams().open(Dir::Uni, send::Options::default()).unwrap();
	for round in 0..3 {
		assert_eq!(pair.client.send_stream(id).write(&mut &[7; 1024][..]).unwrap(), 1024);
		pair.drive();
		pair.server.streams().accept(Dir::Uni);
		assert_eq!(read_all(&mut pair.server, id).0.len(), 1024, "round {round}");
		pair.drive();
	}
}

/// One stream may spend the connection window alone, as with moq-tokio's and moq-uring's
/// defaults, and it still keeps its stream, whether its reader leased it all or left some.
#[test]
fn a_stream_window_as_large_as_the_connections_never_evicts() {
	const WINDOW: usize = 4 << 20;
	let mut cfg = config(Version::QMux02);
	cfg.limits.receive_window = NonZeroU64::new(WINDOW as u64);
	cfg.limits.stream_receive_window = NonZeroU64::new(WINDOW as u64);
	let mut pair = Pair::new(cfg);
	let id = pair.client.streams().open(Dir::Uni, send::Options::default()).unwrap();
	let data = vec![7; WINDOW];
	let mut read = 0;
	for round in 0..4 {
		// Fill whatever credit there is, all of it while the reader is away.
		while let Poll::Ready(Ok(_)) = pair.client.send_stream(id).try_write(&mut &data[..]) {
			pair.drive();
		}
		pair.server.streams().accept(Dir::Uni);
		assert_eq!(pair.server.streams.credit_stats().available, 0, "round {round}: spent");
		let mut recv = pair.server.recv_stream(id);
		let mut lease = recv.lease(1).expect("the reader was only away");
		let take = lease.remaining() - round * 1000;
		read += take;
		lease.advance(take);
		recv.release(lease);
		pair.drive();
	}
	assert_eq!(pair.server.streams.credit_stats().evicted, 0);
	assert!(read > 3 * WINDOW);
}

#[test]
fn bidirectional_streams_start_with_their_initial_window() {
	for &version in Version::ALL {
		let mut cfg = config(version);
		cfg.limits.stream_receive_window = NonZeroU64::new(4000);
		cfg.limits.initial_bidi_window = NonZeroU64::new(500);
		let mut pair = Pair::new(cfg);
		let msg = [1u8; 8000];

		let id = pair.client.streams().open(Dir::Uni, send::Options::default()).unwrap();
		assert_eq!(pair.client.send_stream(id).write(&mut &msg[..]).unwrap(), 4000);

		let id = pair.client.streams().open(Dir::Bi, send::Options::default()).unwrap();
		assert_eq!(pair.client.send_stream(id).write(&mut &msg[..]).unwrap(), 500);
		pair.drive();
		assert!(pair.client.send_stream(id).try_write(&mut &msg[..]).is_pending());
		assert_eq!(read_all(&mut pair.server, id).0.len(), 500);
		assert!(read_all(&mut pair.server, id).0.is_empty());
		pair.drive();
		assert_eq!(
			pair.client.send_stream(id).write(&mut &msg[..]).unwrap(),
			4000,
			"{version:?}"
		);
	}
}

#[test]
fn close_delivers_application_close() {
	let mut pair = Pair::new(config(Version::QMux02));
	pair.client.close(VarInt::from_u32(42), "bye".to_string());
	// The first close wins
	pair.client.close(VarInt::from_u32(7), String::new());
	assert!(!pair.client.is_drained());
	pair.drive();
	assert!(pair.client.is_drained());
	match lost(&mut pair.server) {
		Some(ConnectionError::ApplicationClosed(close)) => {
			assert_eq!(close.error_code, VarInt::from_u32(42));
			assert_eq!(close.reason, "bye");
		}
		other => panic!("unexpected {other:?}"),
	}
	assert!(matches!(
		lost(&mut pair.client),
		Some(ConnectionError::LocallyClosed { code, reason }) if code == VarInt::from_u32(42) && reason == "bye"
	));
}

/// A record carrying the peer's parameters, then `frame`
/// A close the transport parameters leave no room for goes in the next record
#[test]
fn close_spills_past_the_transport_parameters() {
	let now = Instant::now();
	let mut conn = Connection::new(config(Version::QMux01), Side::Client, now);
	conn.close(VarInt::from_u32(7), "bye".into());
	let mut params = Vec::new();
	conn.local_params().encode(&mut params);
	let mut buf = BytesMut::new();
	assert!(
		conn.fill_into(&mut buf, wire::transport_parameters_size(&params), now)
			.is_some()
	);
	assert!(matches!(conn.end, End::Closing { frame: Some(_), .. }));

	buf.clear();
	let budget = conn.budget();
	assert!(conn.fill_into(&mut buf, budget, now).is_some());
	assert!(matches!(conn.end, End::Closed(_)));
	let frames: Vec<_> = crate::frame::Iter::new(buf.freeze(), false).unwrap().collect();
	assert_matches::assert_matches!(
		&frames[..],
		[Ok(frame::Frame::Close(Close::Application(close)))] if close.reason == "bye"
	);
}

fn after_params(version: Version, frame: &[u8]) -> Bytes {
	let mut peer = Connection::new(config(version), Side::Client, Instant::now());
	let mut record = peer.transmit(Instant::now()).unwrap().to_vec();
	record.extend_from_slice(frame);
	record.into()
}

fn transport_error(conn: &mut Connection) -> TransportError {
	match lost(conn) {
		Some(ConnectionError::TransportError(err)) => err,
		other => panic!("expected a transport error, got {other:?}"),
	}
}

#[test]
fn rejects_prohibited_frames() {
	// PING, ACK, CRYPTO, HANDSHAKE_DONE
	let frames: &[(&[u8], FrameType)] = &[
		(&[0x01], FrameType::PING),
		(&[0x02, 0x00, 0x00, 0x00, 0x00], FrameType::ACK),
		(&[0x06, 0x00, 0x00], FrameType::CRYPTO),
		(&[0x1e], FrameType::HANDSHAKE_DONE),
	];
	for &(frame, expected_ty) in frames {
		let now = Instant::now();
		let mut server = Connection::new(config(Version::QMux02), Side::Server, now);
		server.handle_record(after_params(Version::QMux02, frame), now);
		let err = transport_error(&mut server);
		assert_eq!(err.code, TransportErrorCode::FRAME_ENCODING_ERROR, "{frame:?}");
		assert_eq!(err.frame, Some(expected_ty), "{frame:?}");
		// The error goes out as a CONNECTION_CLOSE after our parameters
		let record = server.transmit(now).unwrap();
		let mut rest = record.clone();
		assert!(matches!(
			wire::next_frame(&mut rest).unwrap(),
			Some(wire::Frame::TransportParameters(_))
		));
		assert_matches::assert_matches!(
			wire::next_frame(&mut rest).unwrap(),
			Some(wire::Frame::Quic(frame::Frame::Close(Close::Connection(close))))
				if close.error_code == TransportErrorCode::FRAME_ENCODING_ERROR
					&& close.frame_type == Some(expected_ty)
		);
		assert!(server.is_drained());
	}
}

/// RFC 9000 section 19.13: the peer can only be blocked on a stream it may send on
#[test]
fn stream_data_blocked_names_a_stream_the_peer_sends_on() {
	let mut limited = config(Version::QMux02);
	limited.limits.max_streams = std::num::NonZeroU64::new(4);
	for (initiator, dir, index, expected) in [
		(Side::Server, Dir::Uni, 0, Some(TransportErrorCode::STREAM_STATE_ERROR)),
		(Side::Server, Dir::Bi, 0, None),
		(Side::Server, Dir::Bi, 1, Some(TransportErrorCode::STREAM_STATE_ERROR)),
		(Side::Client, Dir::Uni, 3, None),
		(Side::Client, Dir::Uni, 4, Some(TransportErrorCode::STREAM_LIMIT_ERROR)),
		(Side::Client, Dir::Bi, 3, None),
		(Side::Client, Dir::Bi, 4, Some(TransportErrorCode::STREAM_LIMIT_ERROR)),
	] {
		let mut pair = Pair::new(limited.clone());
		pair.server.streams().open(Dir::Uni, send::Options::default()).unwrap();
		pair.server.streams().open(Dir::Bi, send::Options::default()).unwrap();

		let id = StreamId::new(initiator, dir, index);
		let mut frame = Vec::new();
		frame.write_var(0x15);
		frame.write(id);
		frame.write_var(0);
		pair.server.handle_record(frame.into(), pair.now);
		match expected {
			Some(code) => assert_eq!(transport_error(&mut pair.server).code, code, "{id:?}"),
			None => assert!(!pair.server.is_closed(), "{id:?}"),
		}
	}
}

#[test]
fn draft02_requires_params_first() {
	let now = Instant::now();
	let mut server = Connection::new(config(Version::QMux02), Side::Server, now);
	// MAX_DATA before the parameters
	server.handle_record(Bytes::from_static(&[0x10, 0x01]), now);
	assert_eq!(
		transport_error(&mut server).code,
		TransportErrorCode::PROTOCOL_VIOLATION
	);

	// Draft-01 tolerates it
	let mut server = Connection::new(config(Version::QMux01), Side::Server, now);
	server.handle_record(Bytes::from_static(&[0x10, 0x01]), now);
	assert!(!server.is_closed());

	// A second QX_TRANSPORT_PARAMETERS is a violation on every version
	for &version in Version::ALL {
		let mut pair = Pair::new(config(version));
		let mut repeat = Connection::new(config(version), Side::Client, now);
		let params = repeat.transmit(now).unwrap();
		pair.server.handle_record(params, pair.now);
		assert_eq!(
			transport_error(&mut pair.server).code,
			TransportErrorCode::PROTOCOL_VIOLATION
		);
	}
}

#[test]
fn rejects_empty_records() {
	let mut pair = Pair::new(config(Version::QMux02));
	pair.server.handle_record(Bytes::new(), pair.now);
	assert_eq!(
		transport_error(&mut pair.server).code,
		TransportErrorCode::FRAME_ENCODING_ERROR
	);
}

#[test]
fn draft00_counts_each_padding_byte_as_a_frame() {
	let mut pair = Pair::new(config(Version::QMux00));
	pair.server.handle_record(Bytes::from_static(&[0x00]), pair.now);
	assert!(!pair.server.is_closed());
	pair.server.handle_record(Bytes::from_static(&[0x00, 0x00]), pair.now);
	assert_eq!(
		transport_error(&mut pair.server).code,
		TransportErrorCode::FRAME_ENCODING_ERROR
	);
}

#[test]
fn draft00_rejects_qx_ping() {
	for ty in [0x348c67529ef8c7bd_u64, 0x348c67529ef8c7be] {
		let mut pair = Pair::new(config(Version::QMux00));
		let mut ping = Vec::new();
		ping.write_var(ty);
		ping.write_var(0);
		pair.server.handle_record(ping.into(), pair.now);
		assert_eq!(
			transport_error(&mut pair.server).code,
			TransportErrorCode::FRAME_ENCODING_ERROR
		);
	}
}

#[test]
fn rejects_oversized_records() {
	let now = Instant::now();
	for (version, size) in [
		(Version::QMux02, DEFAULT_MAX_RECORD_SIZE as usize),
		(Version::QMux01, DEFAULT_MAX_RECORD_SIZE as usize),
		(Version::QMux00, MAX_FRAME_SIZE),
	] {
		let mut server = Connection::new(config(version), Side::Server, now);
		server.handle_record(vec![0; size + 1].into(), now);
		assert_eq!(
			transport_error(&mut server).code,
			TransportErrorCode::FRAME_ENCODING_ERROR
		);
	}
}

#[test]
fn records_stay_under_the_stream_ceiling() {
	let mut cfg = config(Version::QMux02);
	cfg.max_record_size = VarInt::from_u32(1 << 20);
	let mut pair = Pair::new(cfg);
	let id = pair.client.streams().open(Dir::Uni, send::Options::default()).unwrap();
	pair.client.send_stream(id).write(&mut &[0; 100_000][..]).unwrap();
	while let Some(record) = pair.client.transmit(pair.now) {
		assert!(record.len() <= MAX_RECORD_BUDGET);
		pair.server.handle_record(record, pair.now);
	}
}

#[test]
fn draft00_sends_one_length_prefixed_frame_per_message() {
	let now = Instant::now();
	let mut client = Connection::new(config(Version::QMux00), Side::Client, now);
	let mut server = Connection::new(config(Version::QMux00), Side::Server, now);
	while let Some(frame) = server.transmit(now) {
		client.handle_record(frame, now);
	}
	let id = client.streams().open(Dir::Uni, send::Options::default()).unwrap();
	client.send_stream(id).write(&mut &[3; 40_000][..]).unwrap();
	client.send_stream(id).finish().unwrap();
	let mut messages = 0;
	while let Some(message) = client.transmit(now) {
		assert!(message.len() <= MAX_FRAME_SIZE);
		let ty = message[0];
		if (0x08..=0x0f).contains(&ty) {
			assert_ne!(ty & 0x02, 0, "STREAM frame without a Length field");
		}
		let mut rest = message.clone();
		wire::next_frame(&mut rest).unwrap().unwrap();
		assert!(rest.is_empty(), "more than one frame in a message");
		server.handle_record(message, now);
		messages += 1;
	}
	assert!(messages > 3);
	assert!(!server.is_closed());
	assert_eq!(server.streams().accept(Dir::Uni), Some(id));
	let (data, fin) = read_all(&mut server, id);
	assert_eq!(data.len(), 40_000);
	assert!(fin);
}

/// A record's stream data is acknowledged only once the transport takes it, so a session that
/// fails with records still unsent never reports them delivered. On draft-00 that holds for
/// each frame split from one batch, not only the first. A stream reset between handing a record
/// out and the transport taking it still counts the record's data.
#[test]
fn stream_data_is_acknowledged_once_the_transport_takes_it() {
	for &version in Version::ALL {
		let mut pair = Pair::new(config(version));
		let a = pair.client.streams().open(Dir::Uni, send::Options::default()).unwrap();
		let b = pair.client.streams().open(Dir::Uni, send::Options::default()).unwrap();
		pair.client.send_stream(a).write(&mut &b"first"[..]).unwrap();
		pair.client.send_stream(b).write(&mut &b"second"[..]).unwrap();
		let acked = |pair: &mut Pair| {
			(
				pair.client.send_stream(a).acked_len(),
				pair.client.send_stream(b).acked_len(),
			)
		};

		let mut records = Vec::new();
		while let Poll::Ready(record) = pair.client.poll_transmit(&kio::Waiter::noop(), pair.now) {
			records.push(record);
		}
		assert_eq!(acked(&mut pair), (0, 0), "{version:?}: handed out, none taken");
		pair.client.send_stream(b).reset(VarInt::from_u32(1)).unwrap();
		pair.client.transmitted();
		let first = acked(&mut pair);
		assert!(first.0 + first.1 > 0, "{version:?}: the first record taken");
		if version == Version::QMux00 {
			assert_eq!(records.len(), 2, "one frame per stream");
			assert!(
				first.0 == 0 || first.1 == 0,
				"{version:?}: the second frame is not taken yet"
			);
		}
		for _ in 1..records.len() {
			pair.client.transmitted();
		}
		assert_eq!(acked(&mut pair), (5, 6), "{version:?}: every record taken");
	}
}

#[test]
fn stream_offsets_follow_the_transport_order() {
	let now = Instant::now();
	// A STREAM frame on stream 2 (client uni) at offset 5, before any data
	let mut gap = Vec::new();
	gap.write_var(0x0e); // OFF | LEN
	gap.write_var(2);
	gap.write_var(5);
	gap.write_var(1);
	gap.put_u8(0);
	let mut first = Vec::new();
	frame::StreamMeta {
		id: StreamId(2),
		offsets: 0..3,
		fin: false,
	}
	.encode(true, &mut first);
	first.extend_from_slice(b"abc");

	let mut server = Connection::new(config(Version::QMux01), Side::Server, now);
	server.handle_record(after_params(Version::QMux01, &first), now);
	server.handle_record(gap.clone().into(), now);
	assert_eq!(
		transport_error(&mut server).code,
		TransportErrorCode::PROTOCOL_VIOLATION
	);

	// Including as the stream's first frame
	let mut server = Connection::new(config(Version::QMux01), Side::Server, now);
	server.handle_record(after_params(Version::QMux01, &gap), now);
	assert_eq!(
		transport_error(&mut server).code,
		TransportErrorCode::PROTOCOL_VIOLATION
	);

	// Released senders omit the offset on every frame, which continues the stream
	let mut server = Connection::new(config(Version::QMux01), Side::Server, now);
	server.handle_record(after_params(Version::QMux01, &first), now);
	server.handle_record(Bytes::from(first.clone()), now);
	assert!(!server.is_closed());
	let id = server.streams().accept(Dir::Uni).unwrap();
	assert_eq!(read_all(&mut server, id).0, b"abcabc");
}

#[test]
fn reset_stream_at_delivers_the_prefix() {
	let mut pair = Pair::new(config(Version::QMux02));
	let id = pair.client.streams().open(Dir::Uni, send::Options::default()).unwrap();
	pair.client.send_stream(id).write(&mut &b"header"[..]).unwrap();
	pair.client.send_stream(id).write(&mut &b"payload"[..]).unwrap();
	let mut stream = pair.client.send_stream(id);
	let at = stream.offset().rewind(6);
	stream.reset_at(at, VarInt::from_u32(9)).unwrap();
	pair.drive();

	let accepted = pair.server.streams().accept(Dir::Uni).unwrap();
	let mut recv = pair.server.recv_stream(accepted);
	let mut lease = recv.lease(1).unwrap();
	let data = lease.copy_to_bytes(lease.remaining());
	recv.release(lease);
	assert!(data.starts_with(b"header"));
	assert_eq!(recv.received_reset(), Ok(Some(VarInt::from_u32(9))));
	assert_eq!(recv.lease(1).unwrap_err(), recv::Error::Reset(VarInt::from_u32(9)));
	assert_eq!(recv.received_reset(), Err(recv::Error::Closed));
}

#[test]
fn plain_reset_at_skips_the_queued_prefix() {
	let mut pair = Pair::new(config(Version::QMux01));
	let id = pair.client.streams().open(Dir::Uni, send::Options::default()).unwrap();
	let mut stream = pair.client.send_stream(id);
	stream.write(&mut &b"header"[..]).unwrap();
	stream.reset_at(stream.offset(), VarInt::from_u32(9)).unwrap();

	let mut record = pair.client.transmit(pair.now).unwrap();
	let Some(wire::Frame::Quic(frame::Frame::ResetStream(reset))) = wire::next_frame(&mut record).unwrap() else {
		panic!("expected RESET_STREAM before any data");
	};
	assert_eq!(reset.reliable_size, None);
	assert_eq!(reset.final_offset, VarInt::from_u32(0));
	assert_eq!(pair.client.streams().send_streams(), 0);
}

/// On an ordered transport a RESET_STREAM_AT follows the data below its Reliable Size, or the
/// peer would read a Reliable Size ahead of the bytes it promises, which some peers reject
#[test]
fn reset_stream_at_follows_its_prefix() {
	let mut pair = Pair::new(config(Version::QMux02));
	let id = pair.client.streams().open(Dir::Uni, send::Options::default()).unwrap();
	let mut stream = pair.client.send_stream(id);
	stream.write(&mut &[7u8; 10_000][..]).unwrap();
	let at = stream.offset().rewind(9000);
	stream.reset_at(at, VarInt::from_u32(9)).unwrap();

	let mut delivered = 0;
	let mut reset = None;
	let mut accepted = None;
	loop {
		let mut idle = true;
		while let Some(record) = pair.client.transmit(pair.now) {
			idle = false;
			let mut bytes = record.clone();
			while let Some(frame) = wire::next_frame(&mut bytes).unwrap() {
				match frame {
					wire::Frame::Quic(frame::Frame::Stream(stream)) | wire::Frame::Continue(stream) => {
						assert!(reset.is_none(), "data after the reset");
						delivered = stream.offset + stream.data.len() as u64;
					}
					wire::Frame::Quic(frame::Frame::ResetStream(frame)) => {
						let reliable = frame.reliable_size.expect("a RESET_STREAM_AT").into_inner();
						assert_eq!(frame.final_offset.into_inner(), reliable);
						assert!(delivered >= reliable, "reset at {reliable} ahead of {delivered} bytes");
						reset = Some(reliable);
					}
					_ => {}
				}
			}
			pair.server.handle_record(record, pair.now);
		}
		if accepted.is_none() {
			accepted = pair.server.streams().accept(Dir::Uni);
		}
		if let Some(accepted) = accepted {
			let mut recv = pair.server.recv_stream(accepted);
			if let Poll::Ready(Ok(mut lease)) = recv.try_lease(1) {
				lease.advance(lease.remaining());
				recv.release(lease);
			}
		}
		while let Some(record) = pair.server.transmit(pair.now) {
			idle = false;
			pair.client.handle_record(record, pair.now);
		}
		if idle {
			break;
		}
	}
	assert_eq!(reset, Some(9000));
}

/// A reset frees its stream once the transport takes the record carrying it, not once it is
/// only serialized
#[test]
fn resets_are_acknowledged_once_the_transport_takes_them() {
	for &version in Version::ALL {
		let mut pair = Pair::new(config(version));
		let id = pair.client.streams().open(Dir::Uni, send::Options::default()).unwrap();
		pair.client.send_stream(id).reset(VarInt::from_u32(1)).unwrap();
		let mut records = 0;
		while pair.client.poll_transmit(&kio::Waiter::noop(), pair.now).is_ready() {
			records += 1;
		}
		assert!(records > 0, "{version:?}");
		assert_eq!(pair.client.streams().send_streams(), 1, "{version:?}: not taken yet");
		for _ in 0..records {
			pair.client.transmitted();
		}
		assert_eq!(pair.client.streams().send_streams(), 0, "{version:?}: taken");
	}
}

/// A one-way sender whose peer only answers still probes it, so the idle timeout never
/// reclaims a healthy session, even without RTT probes
#[test]
fn a_one_way_sender_draws_answers_before_its_idle_timeout() {
	let quiet = Config {
		rtt_interval: None,
		..config(Version::QMux02)
	};
	let mut pair = Pair::new(quiet);
	let id = pair.client.streams().open(Dir::Uni, send::Options::default()).unwrap();
	for _ in 0..120 {
		pair.now = pair.now.saturating_add(Duration::from_secs(1));
		// Only the sender runs its timers: the receiver never speaks unprompted.
		pair.client.handle_timeout(pair.now);
		pair.client.send_stream(id).write(&mut &b"x"[..]).unwrap();
		pair.drive();
		assert!(!pair.client.is_closed(), "{:?}", lost(&mut pair.client));
	}
	let accepted = pair.server.streams().accept(Dir::Uni).unwrap();
	assert_eq!(read_all(&mut pair.server, accepted).0.len(), 120);
}

/// A ping waits for the next record rather than overflow one
#[test]
fn a_ping_respects_the_record_budget() {
	let now = Instant::now();
	let mut conn = Connection::new(config(Version::QMux02), Side::Client, now);
	conn.ping_request = true;
	let mut params = Vec::new();
	conn.local_params().encode(&mut params);
	let budget = wire::transport_parameters_size(&params);
	let mut buf = BytesMut::new();
	assert!(conn.fill_into(&mut buf, budget, now).is_some());
	assert_eq!(buf.len(), budget, "only the parameters");
	assert!(conn.ping_request, "the ping waits");

	buf.clear();
	assert!(conn.fill_into(&mut buf, budget, now).is_some());
	assert!(!conn.ping_request);
	assert!(matches!(
		wire::next_frame(&mut buf.freeze()),
		Ok(Some(wire::Frame::PingRequest(_)))
	));
}

/// A due ping wakes whoever waits to transmit
#[test]
fn a_due_ping_wakes_the_transmitter() {
	let mut pair = Pair::new(config(Version::QMux02));
	let woken = Counter::new();
	assert!(pair.client.poll_transmit(&woken, pair.now).is_pending());
	pair.advance(Duration::from_secs(1));
	assert_eq!(woken.wakes(), 1);
	assert!(pair.client.poll_transmit(&kio::Waiter::noop(), pair.now).is_ready());
}

#[test]
fn reset_stream_at_needs_draft02() {
	let mut reset = Vec::new();
	reset.write(FrameType::RESET_STREAM_AT);
	reset.write_var(2);
	reset.write_var(0);
	reset.write_var(4);
	reset.write_var(2);
	let now = Instant::now();
	let mut server = Connection::new(config(Version::QMux01), Side::Server, now);
	server.handle_record(after_params(Version::QMux01, &reset), now);
	assert_eq!(
		transport_error(&mut server).code,
		TransportErrorCode::FRAME_ENCODING_ERROR
	);
}

#[test]
fn datagrams() {
	let mut pair = Pair::new(config(Version::QMux02));
	let max = pair.client.datagrams().max_size().unwrap();
	assert!(max > 16_000);
	let waiter = Counter::new();
	assert!(pair.server.datagrams().poll_recv(&waiter).is_pending());
	pair.client
		.datagrams()
		.send(Bytes::from_static(b"hello"), send::Options::default())
		.unwrap();
	pair.drive();
	assert_eq!(waiter.wakes(), 1);
	assert_eq!(pair.server.datagrams().recv().unwrap(), &b"hello"[..]);

	// One that waits for room hears once the transport took enough, or that it never will
	let fill = |pair: &mut Pair| {
		let waiter = Counter::new();
		while pair
			.client
			.datagrams()
			.poll_ready(&waiter, Default::default())
			.is_ready()
		{
			let payload = Bytes::from(vec![0; 1000]);
			pair.client.datagrams().send(payload, Default::default()).unwrap();
		}
		waiter
	};
	let waiter = fill(&mut pair);
	pair.drive();
	assert_eq!(waiter.wakes(), 1);
	let waiter = fill(&mut pair);

	// Nothing follows a close, even one still to be written
	pair.client.close(VarInt::from_u32(0), String::new());
	assert_eq!(
		pair.client
			.datagrams()
			.send(Bytes::from_static(b"late"), send::Options::default()),
		Err(datagram::Error::ConnectionLost)
	);
	assert_eq!(waiter.wakes(), 1);
	let ready = pair.client.datagrams().poll_ready(&waiter, Default::default());
	assert!(matches!(ready, Poll::Ready(Err(_))));

	// Draft-00 has none
	let mut pair = Pair::new(config(Version::QMux00));
	assert_eq!(
		pair.client
			.datagrams()
			.send(Bytes::from_static(b"hello"), send::Options::default()),
		Err(datagram::Error::Unsupported)
	);
}

#[test]
fn datagram_limits_count_the_encoded_frame() {
	let mut limited = config(Version::QMux02);
	limited.max_datagram_frame_size = Some(VarInt::from_u32(1200));

	// A frame without its Length field may fill the limit exactly
	let mut pair = Pair::with(config(Version::QMux02), limited.clone());
	let mut fits = vec![0x30];
	fits.resize(1200, 7);
	pair.server.handle_record(fits.into(), pair.now);
	assert_eq!(pair.server.datagrams().recv().unwrap().len(), 1199);
	let mut over = vec![0x30];
	over.resize(1201, 7);
	pair.server.handle_record(over.into(), pair.now);
	assert_eq!(
		transport_error(&mut pair.server).code,
		TransportErrorCode::PROTOCOL_VIOLATION
	);

	// Sending sizes the Length field exactly: 1200 bytes carry 1197
	let mut pair = Pair::with(config(Version::QMux02), limited);
	assert_eq!(pair.client.datagrams().max_size(), Some(1197));
	pair.client
		.datagrams()
		.send(Bytes::from(vec![7; 1197]), send::Options::default())
		.unwrap();
	pair.drive();
	assert_eq!(pair.server.datagrams().recv().unwrap().len(), 1197);

	// A limit too small for an empty frame takes none
	let mut tiny = config(Version::QMux02);
	tiny.max_datagram_frame_size = Some(VarInt::from_u32(1));
	let mut pair = Pair::with(config(Version::QMux02), tiny);
	assert_eq!(pair.client.datagrams().max_size(), None);
	assert!(
		pair.client
			.datagrams()
			.send(Bytes::new(), send::Options::default())
			.is_err()
	);
}

#[test]
fn a_small_datagram_does_not_pin_its_record() {
	let mut pair = Pair::new(config(Version::QMux02));
	let mut record = Vec::new();
	record.write_var(0x31); // DATAGRAM with a length
	record.write_var(1);
	record.put_u8(7);
	record.resize(DEFAULT_MAX_RECORD_SIZE as usize, 0); // PADDING
	let record = Bytes::from(record);
	let span = record.as_ptr_range();
	pair.server.handle_record(record.clone(), pair.now);

	let datagram = pair.server.datagrams().recv().unwrap();
	assert_eq!(datagram, &[7][..]);
	assert!(
		!span.contains(&datagram.as_ptr()),
		"the datagram still points into its record"
	);
}

#[test]
fn negotiates_the_servers_preference() {
	let mut client = config(Version::QMux01);
	client.protocols = Some(vec!["a".into(), "b".into(), "c".into()]);
	let mut server = config(Version::QMux01);
	server.protocols = Some(vec!["c".into(), "b".into()]);
	let pair = Pair::with(client.clone(), server);
	assert_eq!(pair.client.protocol(), Some("c"));
	assert_eq!(pair.server.protocol(), Some("c"));

	// An offer the other side did not ask for is an error
	let mut pair = Pair::with(client.clone(), config(Version::QMux01));
	assert_eq!(
		transport_error(&mut pair.server).code,
		TransportErrorCode::TRANSPORT_PARAMETER_ERROR
	);

	// So is agreeing on nothing
	let mut server = config(Version::QMux01);
	server.protocols = Some(vec!["d".into()]);
	let mut pair = Pair::with(client, server);
	assert_eq!(
		transport_error(&mut pair.server).code,
		TransportErrorCode::TRANSPORT_PARAMETER_ERROR
	);
}

#[test]
fn keepalive_holds_an_idle_session_open() {
	let mut pair = Pair::new(config(Version::QMux02));
	for _ in 0..30 {
		pair.advance(Duration::from_secs(5));
		pair.drive();
	}
	assert!(pair.client.is_established());
	assert!(pair.client.rtt().is_some());
	assert_eq!(pair.client.min_rtt(), Some(Duration::ZERO));
}

#[test]
fn idle_timeout_reclaims_a_silent_peer() {
	let mut pair = Pair::new(config(Version::QMux02));
	// The server never hears back: its keep-alives go out, nothing answers
	for _ in 0..10 {
		pair.advance(Duration::from_secs(5));
		while pair.server.transmit(pair.now).is_some() {}
		while pair.client.transmit(pair.now).is_some() {}
	}
	assert!(matches!(lost(&mut pair.server), Some(ConnectionError::TimedOut)));
}

#[test]
fn backpressure_defers_the_idle_timeout_once() {
	let mut pair = Pair::new(config(Version::QMux02));
	pair.server.set_backpressured(true);
	pair.advance(Duration::from_secs(31));
	assert!(!pair.server.is_closed());
	pair.advance(Duration::from_secs(31));
	assert!(matches!(lost(&mut pair.server), Some(ConnectionError::TimedOut)));
}

/// Running the timers at their deadline always moves it later or closes the session, including
/// when a send restarts an idle timeout that backpressure already deferred
#[test]
fn a_handled_deadline_moves_later_or_closes() {
	let ms = Duration::from_millis;
	let start = Instant::now();
	let mut timer = Timer::new(None, None, start);
	timer.established(Some(ms(30_000)), Some(ms(30_000)), Some(ms(1_000)), true, start);
	timer.set_backpressured(true);

	let mut sent = false;
	let closed = loop {
		let now = timer.next().unwrap();
		let due = timer.poll(now);
		if due.idle {
			break now - start;
		}
		assert!(timer.next().unwrap() > now, "due again at {:?}", now - start);
		// The transport takes one record partway through the deferral.
		if !sent && now - start >= ms(45_000) {
			timer.set_backpressured(false);
			timer.on_send(now);
			timer.set_backpressured(true);
			sent = true;
		}
	};
	// A full window after that send, which came within one probe of 45 s.
	assert!((ms(75_000)..=ms(76_000)).contains(&closed), "{closed:?}");
}

/// Probe every `interval` on `conn`
fn probe_every(conn: &mut Connection, interval: Duration) {
	conn.set_limits(Limits {
		ping_interval: Some(interval),
		..Limits::default()
	})
	.unwrap();
}

/// After one overdue burst, both default RTT probes and keep-alives alone spread out.
#[test]
fn probes_spread_after_a_shared_stall() {
	crate::entropy::reseed(11);
	let interval = Duration::from_secs(1);
	for rtt_interval in [Config::default().rtt_interval, None] {
		let mut gaps = Vec::new();
		for _ in 0..16 {
			let mut pair = Pair::new(Config {
				rtt_interval,
				..Config::default()
			});
			if rtt_interval.is_none() {
				probe_every(&mut pair.client, interval);
			}
			pair.advance(5 * interval);
			pair.drive();
			assert_eq!(pair.client.next_ping, 1);
			let gap = pair.client.poll_timeout().unwrap() - pair.now;
			assert!((interval * 7 / 8..=interval).contains(&gap), "{gap:?}");
			pair.advance(gap);
			pair.drive();
			assert_eq!(pair.client.next_ping, 2);
			gaps.push(gap);
		}
		let spread = *gaps.iter().max().unwrap() - *gaps.iter().min().unwrap();
		assert!(spread >= interval / 16, "RTT {rtt_interval:?} bunched: {gaps:?}");
	}
}

/// A silent peer turns stale after two probe intervals and live again on its next record, and
/// only the idle timeout closes the session
#[test]
fn a_silent_peer_turns_stale_then_live_and_only_idles_out() {
	let ms = Duration::from_millis;
	// Without RTT probes, every QX_PING is the keep-alive's.
	let mut pair = Pair::new(Config {
		rtt_interval: None,
		..config(Version::QMux02)
	});
	assert!(pair.server.probes());
	probe_every(&mut pair.server, ms(1_000));

	// An idle, answering peer stays live, drawing one QX_PING per interval.
	let before = pair.server.next_ping;
	for _ in 0..40 {
		pair.advance(ms(250));
		pair.drive();
		assert!(!pair.server.is_stale());
	}
	let pings = pair.server.next_ping - before;
	assert!((9..=11).contains(&pings), "{pings} pings in 10 s");

	// The client stops answering: the server's records go nowhere.
	let woken = Counter::new();
	assert!(pair.server.poll_stale(&woken, false).is_pending());
	let silent = pair.now;
	let mut stale_at = None;
	while pair.now < silent.saturating_add(ms(4_000)) {
		pair.advance(ms(50));
		while pair.server.transmit(pair.now).is_some() {}
		if stale_at.is_none() && pair.server.is_stale() {
			stale_at = Some(pair.now);
		}
	}
	let stale_after = stale_at.expect("turned stale") - silent;
	assert_eq!(stale_after, ms(2_000));
	assert_eq!(woken.wakes(), 1);
	assert!(pair.server.poll_stale(&kio::Waiter::noop(), true).is_pending());

	// It heals: the server's next QX_PING draws a response, turning it live again.
	let healed = pair.now;
	while pair.server.is_stale() {
		pair.advance(ms(50));
		pair.drive();
		assert!(pair.now - healed <= ms(1_000), "still stale after healing");
	}
	assert!(matches!(
		pair.server.poll_stale(&kio::Waiter::noop(), true),
		Poll::Ready(false)
	));

	// Then it goes silent for good: only the 30 s idle timeout closes the session, which the first
	// send after the last record restarted, at most one interval later.
	let silent = pair.now;
	while !pair.server.is_closed() {
		pair.advance(ms(50));
		while pair.server.transmit(pair.now).is_some() {}
		assert!(pair.now - silent <= ms(31_050), "still open past the idle timeout");
	}
	assert!(pair.now - silent >= ms(30_000));
	assert!(matches!(lost(&mut pair.server), Some(ConnectionError::TimedOut)));
}

/// A probe answered late, as a retransmitted TCP segment is, but within the next interval leaves
/// the peer live
#[test]
fn a_late_probe_answer_leaves_the_peer_live() {
	let ms = Duration::from_millis;
	let mut pair = Pair::new(Config {
		rtt_interval: None,
		..config(Version::QMux02)
	});
	probe_every(&mut pair.server, ms(1_000));
	pair.drive();

	// The first probe goes out after an interval unheard, and its answer is held back.
	let before = pair.server.next_ping;
	pair.advance(ms(1_000));
	let held: Vec<_> = std::iter::from_fn(|| pair.server.transmit(pair.now)).collect();
	assert_eq!(pair.server.next_ping, before + 1);
	// It arrives most of an interval later, with the answer straight back.
	pair.advance(ms(900));
	assert!(!pair.server.is_stale());
	for record in held {
		pair.client.handle_record(record, pair.now);
	}
	pair.drive();
	for _ in 0..40 {
		pair.advance(ms(100));
		pair.drive();
		assert!(!pair.server.is_stale());
	}
}

/// A peer advertising a 1 ms idle timeout can't drive our probe rate: QMux floors the idle timeout
/// the probe interval derives from at `MUX_MIN_IDLE_TIMEOUT`
#[test]
fn a_tiny_peer_idle_timeout_cant_raise_the_probe_rate() {
	let ms = Duration::from_millis;
	let quiet = Config {
		rtt_interval: None,
		..config(Version::QMux02)
	};
	let tiny = Config {
		idle_timeout: Some(ms(1)),
		..quiet.clone()
	};
	let mut pair = Pair::with(tiny, quiet);
	let before = pair.server.next_ping;
	for _ in 0..1_000 {
		pair.advance(ms(10));
		pair.drive();
		assert!(!pair.server.is_closed(), "{:?}", lost(&mut pair.server));
		assert!(!pair.server.is_stale());
	}
	// The 300 ms interval derived from the 1 s floor can fire up to an eighth early.
	let pings = pair.server.next_ping - before;
	let min_gap = ms(300) * 7 / 8;
	assert!(
		u128::from(pings) <= ms(10_000).as_nanos() / min_gap.as_nanos(),
		"{pings} pings in 10 s"
	);
}

/// A peer advertising a shorter idle timeout is probed sooner but doesn't turn stale sooner: that
/// follows our own idle timeout or PING interval
#[test]
fn a_short_peer_idle_timeout_doesnt_decide_staleness() {
	let ms = Duration::from_millis;
	for (idle, ping_interval, stale_after) in [
		(Some(ms(30_000)), None, None),
		(None, None, None),
		(Some(ms(30_000)), Some(ms(10_000)), None),
		(Some(ms(30_000)), Some(ms(1_000)), Some(ms(2_000))),
	] {
		let mut ours = Config {
			idle_timeout: idle,
			rtt_interval: None,
			..config(Version::QMux02)
		};
		ours.limits.ping_interval = ping_interval;
		let short = Config {
			idle_timeout: Some(ms(5_000)),
			..ours.clone()
		};
		let mut pair = Pair::with(short, ours);
		pair.drive();

		// The client goes silent, so only the 5 s it advertised closes the session.
		let (silent, before) = (pair.now, pair.server.next_ping);
		let mut stale = None;
		while !pair.server.is_closed() {
			pair.advance(ms(50));
			while pair.server.transmit(pair.now).is_some() {}
			if pair.server.is_stale() {
				stale.get_or_insert(pair.now - silent);
			}
			assert!(pair.now - silent <= ms(7_000), "still open past the idle timeout");
		}
		assert_eq!(stale, stale_after, "idle {idle:?}, ping {ping_interval:?}");
		assert!(pair.server.next_ping > before, "never probed");
	}
}

/// Without an idle timeout of our own, a peer advertising a long one can't put our probes off past
/// the stale deadline, so an idle peer that answers stays live
#[test]
fn a_long_peer_idle_timeout_doesnt_put_off_probes() {
	let ours = Config {
		idle_timeout: None,
		rtt_interval: None,
		..config(Version::QMux02)
	};
	let long = Config {
		idle_timeout: Some(Duration::from_secs(600)),
		..ours.clone()
	};
	let mut pair = Pair::with(long, ours);
	for _ in 0..200 {
		pair.advance(Duration::from_secs(1));
		pair.drive();
		assert!(!pair.server.is_stale() && !pair.client.is_stale());
	}
}

/// With neither side's idle timeout, and no configured interval or RTT probe, a quiet session
/// sends nothing, so a server that sleeps between messages stays asleep; configuring an interval
/// starts probing again
#[test]
fn no_idle_timeout_sends_nothing() {
	let quiet = Config {
		idle_timeout: None,
		rtt_interval: None,
		..config(Version::QMux02)
	};
	let mut pair = Pair::with(quiet.clone(), quiet);
	pair.drive();
	let before = pair.server.next_ping;
	for _ in 0..100 {
		pair.advance(Duration::from_secs(10));
		assert!(pair.server.transmit(pair.now).is_none());
		assert!(pair.client.transmit(pair.now).is_none());
	}
	assert_eq!(pair.server.next_ping, before);
	assert!(!pair.server.is_stale());

	probe_every(&mut pair.server, Duration::from_secs(1));
	pair.advance(Duration::from_secs(1));
	pair.drive();
	assert_eq!(pair.server.next_ping, before + 1);
}

/// Draft-00 has no QX_PING, so it never probes or reports a peer stale
#[test]
fn draft00_never_probes() {
	let mut pair = Pair::new(config(Version::QMux00));
	assert!(!pair.client.probes());
	probe_every(&mut pair.client, Duration::from_millis(100));
	for _ in 0..100 {
		pair.advance(Duration::from_secs(1));
		while pair.client.transmit(pair.now).is_some() {}
	}
	assert!(!pair.client.is_stale());
	assert!(!pair.client.is_closed());
}

#[test]
fn handshake_timeout() {
	let now = Instant::now();
	let mut server = Connection::new(config(Version::QMux02), Side::Server, now);
	let deadline = server.poll_timeout().unwrap();
	server.handle_timeout(deadline);
	assert!(matches!(lost(&mut server), Some(ConnectionError::HandshakeTimeout)));
}

#[test]
fn transport_end_without_close() {
	let mut pair = Pair::new(config(Version::QMux02));
	pair.server.transport_closed();
	assert!(matches!(lost(&mut pair.server), Some(ConnectionError::Reset)));
	assert!(pair.server.is_drained());
}

/// The first record of a default client, byte for byte, in the order qmux 0.6 encodes, so a
/// codec change shows up as a wire change
#[test]
fn golden_transport_parameters() {
	let expected = [
		(
			Version::QMux02,
			concat!(
				"ff5153300d0a0d0a370104800075300404801000000504800400000604800400",
				"00070480040000080240640902406420027ffec571c59429cd0845027ffe1d00",
			),
		),
		(
			Version::QMux01,
			concat!(
				"ff5153300d0a0d0a350104800075300404801000000504800400000604800400",
				"00070480040000080240640902406420027ffec571c59429cd0845027ffe",
			),
		),
		(
			Version::QMux00,
			concat!(
				"ff5153300d0a0d0a2b0404801000000504800400000604800400000704800400",
				"000802406409024064c571c59429cd0845027ffe",
			),
		),
	];
	for (version, hex) in expected {
		let mut client = Connection::new(config(version), Side::Client, Instant::now());
		let record = client.transmit(Instant::now()).unwrap();
		let actual: String = record.iter().map(|b| format!("{b:02x}")).collect();
		assert_eq!(actual, hex, "{version:?}");
	}
}

/// An established client's records for a finished stream, a reset, and a close, byte for
/// byte, so a framing change shows up as a wire change. Every version frames them alike:
/// the record header is the transport's.
#[test]
fn golden_records() {
	for &version in Version::ALL {
		let mut pair = Pair::new(config(version));
		let record = |conn: &mut Connection, now| {
			let record = conn.transmit(now).unwrap();
			assert!(conn.transmit(now).is_none());
			record.iter().map(|b| format!("{b:02x}")).collect::<String>()
		};

		let id = pair.client.streams().open(Dir::Uni, send::Options::default()).unwrap();
		pair.client.send_stream(id).write(&mut &b"hi"[..]).unwrap();
		pair.client.send_stream(id).finish().unwrap();
		let stream = record(&mut pair.client, pair.now);

		let id = pair.client.streams().open(Dir::Uni, send::Options::default()).unwrap();
		pair.client.send_stream(id).write(&mut &b"x"[..]).unwrap();
		pair.client.send_stream(id).reset(VarInt::from_u32(5)).unwrap();
		let reset = record(&mut pair.client, pair.now);

		pair.client.close(VarInt::from_u32(42), "bye".to_string());
		let close = record(&mut pair.client, pair.now);

		// STREAM(OFF=0, LEN, FIN) id 2 "hi"; RESET_STREAM id 6 code 5 final size 0 (unsent "x");
		// CONNECTION_CLOSE(application) code 42 "bye"
		assert_eq!(
			[stream, reset, close],
			["0b02026869", "04060500", "1d2a03627965"],
			"{version:?}"
		);
	}
}

/// The client's STREAM bytes in the order its records carry them, as `(stream, bytes)` runs
fn stream_order(pair: &mut Pair) -> Vec<(u64, usize)> {
	let mut order: Vec<(u64, usize)> = Vec::new();
	while let Some(record) = pair.client.transmit(pair.now) {
		let mut rest = record.clone();
		while let Some(frame) = wire::next_frame(&mut rest).unwrap() {
			let (wire::Frame::Quic(frame::Frame::Stream(stream)) | wire::Frame::Continue(stream)) = frame else {
				continue;
			};
			let id = u64::from(stream.id);
			match order.last_mut() {
				Some((last, len)) if *last == id => *len += stream.data.len(),
				_ => order.push((id, stream.data.len())),
			}
		}
		pair.server.handle_record(record, pair.now);
	}
	order
}

/// Open a client uni stream with `options` and queue `len` bytes and a FIN on it
fn queue(pair: &mut Pair, options: send::Options<'_>, len: usize) -> u64 {
	let id = pair.client.streams().open(Dir::Uni, options).unwrap();
	assert_eq!(pair.client.send_stream(id).write(&mut &vec![0; len][..]).unwrap(), len);
	pair.client.send_stream(id).finish().unwrap();
	u64::from(id)
}

/// The record writer is QUIC's scheduler: a higher priority preempts a lower one.
#[test]
fn records_follow_strict_priority() {
	let mut pair = Pair::new(config(Version::QMux02));
	let low = queue(
		&mut pair,
		send::Options {
			group: None,
			priority: 0,
		},
		30_000,
	);
	let high = queue(
		&mut pair,
		send::Options {
			group: None,
			priority: 1,
		},
		30_000,
	);
	assert_eq!(stream_order(&mut pair), [(high, 30_000), (low, 30_000)]);
}

/// Streams of equal priority share the records instead of one draining first.
#[test]
fn records_share_equal_priority() {
	let mut pair = Pair::new(config(Version::QMux02));
	let a = queue(&mut pair, send::Options::default(), 30_000);
	let b = queue(&mut pair, send::Options::default(), 30_000);
	let order = stream_order(&mut pair);
	assert!(order.len() >= 4, "{order:?}");
	for (id, _) in &order {
		assert!([a, b].contains(id));
	}
	for stream in [a, b] {
		let sent: usize = order.iter().filter(|(id, _)| *id == stream).map(|(_, len)| len).sum();
		assert_eq!(sent, 30_000);
	}
}

/// Ungrouped streams go before every send group, and groups order by their own priority.
#[test]
fn records_order_send_groups() {
	let mut pair = Pair::new(config(Version::QMux02));
	let low = pair.client.send_groups().open(0);
	let high = pair.client.send_groups().open(1);
	let in_low = queue(
		&mut pair,
		send::Options {
			group: Some(&low),
			priority: 0,
		},
		20_000,
	);
	let in_high = queue(
		&mut pair,
		send::Options {
			group: Some(&high),
			priority: 0,
		},
		20_000,
	);
	let ungrouped = queue(&mut pair, send::Options::default(), 20_000);
	assert_eq!(
		stream_order(&mut pair),
		[(ungrouped, 20_000), (in_high, 20_000), (in_low, 20_000)]
	);

	// Raising a group's priority reorders what it has left to send.
	let first = queue(
		&mut pair,
		send::Options {
			group: Some(&high),
			priority: 0,
		},
		20_000,
	);
	let second = queue(
		&mut pair,
		send::Options {
			group: Some(&low),
			priority: 0,
		},
		20_000,
	);
	pair.client.send_groups().set_priority(&low, 2);
	assert_eq!(stream_order(&mut pair), [(second, 20_000), (first, 20_000)]);
}

/// The waits work over QMux as over QUIC: arrivals wake them, and a close wakes them to drain
/// what arrived and then fail
#[test]
fn waits_drain_then_fail() {
	use std::task::Poll;

	use crate::connection::waits::Counter;

	let mut pair = Pair::new(config(Version::QMux02));
	let (accept, closed) = (Counter::new(), Counter::new());
	assert_eq!(pair.server.poll_connected(&accept), Poll::Ready(Ok(())));
	assert!(pair.server.streams().poll_accept(&accept, Dir::Uni).is_pending());
	assert!(pair.server.poll_closed(&closed).is_pending());

	let id = pair.client.streams().open(Dir::Uni, send::Options::default()).unwrap();
	pair.client.send_stream(id).write(&mut &b"a"[..]).unwrap();
	pair.drive();
	assert_eq!(accept.wakes(), 1);

	pair.client.close(VarInt::from_u32(42), "bye".to_string());
	pair.drive();
	assert_eq!(closed.wakes(), 1);
	let reason = match pair.server.poll_closed(&closed) {
		Poll::Ready(reason) => reason,
		Poll::Pending => panic!("still open"),
	};
	assert_eq!(
		pair.server.streams().poll_accept(&accept, Dir::Uni),
		Poll::Ready(Ok(id))
	);
	assert_eq!(
		pair.server.streams().poll_accept(&accept, Dir::Uni),
		Poll::Ready(Err(reason))
	);
	let mut recv = pair.server.recv_stream(id);
	let Poll::Ready(Ok(mut lease)) = recv.poll_lease(&accept, 1) else {
		panic!("data arrived before loss")
	};
	lease.advance(lease.remaining());
	recv.release(lease);
	assert!(matches!(
		recv.poll_lease(&accept, 1),
		Poll::Ready(Err(recv::Error::ConnectionLost))
	));
}

/// After MAX_DATA arrives there need be no more traffic to reclaim a dead writer's grant.
#[test]
fn late_writer_reclaims_idle_grant() {
	let mut cfg = config(Version::QMux02);
	cfg.limits.receive_window = NonZeroU64::new(1024);
	let mut pair = Pair::new(cfg);
	let c = &mut pair.client;
	let first = c.streams().open(Dir::Uni, Default::default()).unwrap();
	let late = c.streams().open(Dir::Uni, Default::default()).unwrap();
	let bytes = [1; 1024];
	c.send_stream(first).write(&mut &bytes[..]).unwrap();
	let dead = Counter::new();
	assert!(c.send_stream(first).poll_write(&dead, &mut &bytes[..]).is_pending());
	pair.drive();
	read_all(&mut pair.server, first);
	pair.drive();
	assert_eq!(dead.wakes(), 1);
	let c = &mut pair.client;
	let idle = c.poll_timeout();
	let driver = Counter::new();
	assert!(c.poll_transmit(&driver, pair.now).is_pending());
	let writer = Counter::new();
	assert!(c.send_stream(late).poll_write(&writer, &mut &bytes[..]).is_pending());
	assert_eq!(driver.wakes(), 1);
	let expiry = c.poll_timeout().unwrap();
	assert!(idle.is_none_or(|at| expiry < at));
	c.handle_timeout(expiry);
	assert_eq!(writer.wakes(), 1);
	assert_eq!(c.send_stream(late).write(&mut &bytes[..]).unwrap(), bytes.len());
}

/// Opens wait on this end's own `max_streams` while the transport has not taken the end of the
/// streams before them, however many the peer allows, and so does the peer's next slot.
#[test]
fn unflushed_ends_hold_slots() {
	for &version in Version::ALL {
		let mut server = config(version);
		server.limits.max_streams = NonZeroU64::new(1 << 20);
		let mut client = config(version);
		client.limits.max_streams = NonZeroU64::new(8);
		let mut pair = Pair::with(client, server);

		let open = Counter::new();
		let mut opened = 0;
		while let Poll::Ready(id) = pair
			.client
			.streams()
			.poll_open(&open, Dir::Bi, send::Options::default())
		{
			let id = id.unwrap();
			pair.client.send_stream(id).reset(VarInt::from_u32(1)).unwrap();
			pair.client.send_stream(id).release();
			pair.client.recv_stream(id).stop(VarInt::from_u32(1)).unwrap();
			opened += 1;
			assert!(opened <= 8, "{version:?}");
		}
		assert_eq!(opened, 8, "{version:?}");

		// Handed out, but not taken yet
		let mut records = Vec::new();
		while let Some(record) = pair.client.take(pair.now) {
			records.push(record);
		}
		for index in 0..8 {
			let id = StreamId::new(Side::Client, Dir::Bi, index);
			for record in std::mem::take(&mut records) {
				pair.server.handle_record(record, pair.now);
			}
			assert_eq!(pair.server.streams().accept(Dir::Bi), Some(id));
			pair.server.send_stream(id).reset(VarInt::from_u32(1)).unwrap();
			pair.server.send_stream(id).release();
		}
		while let Some(record) = pair.server.transmit(pair.now) {
			pair.client.handle_record(record, pair.now);
		}
		assert_eq!(open.wakes(), 0, "{version:?}: not taken yet");
		assert_eq!(pair.client.streams().open(Dir::Bi, send::Options::default()), None);

		while !pair.client.unconfirmed.is_empty() {
			pair.client.transmitted();
		}
		assert_eq!(open.wakes(), 1, "{version:?}: taken");
		assert!(pair.client.streams().open(Dir::Bi, send::Options::default()).is_some());
		assert!(pair.client.error().is_none(), "{version:?}");
	}
}

/// `max_local_streams` limits the streams opened here in place of `max_streams`, at construction
/// and live, while the peer keeps `max_streams`
#[test]
fn max_local_streams_splits_our_limit_from_the_peers() {
	fn openable(conn: &mut Connection) -> [usize; 2] {
		[Dir::Uni, Dir::Bi].map(|dir| std::iter::from_fn(|| conn.streams().open(dir, send::Options::default())).count())
	}
	for &version in Version::ALL {
		let mut server = config(version);
		server.limits.max_streams = NonZeroU64::new(2);
		server.limits.max_local_streams = NonZeroU64::new(4);
		let mut pair = Pair::with(config(version), server);
		assert_eq!(openable(&mut pair.server), [4; 2], "{version:?}");
		assert_eq!(openable(&mut pair.client), [2; 2], "{version:?}");

		let waiting = [Counter::new(), Counter::new()];
		for (dir, waiter) in [Dir::Uni, Dir::Bi].into_iter().zip(&waiting) {
			let open = pair.server.streams().poll_open(waiter, dir, send::Options::default());
			assert!(open.is_pending(), "{version:?}");
		}
		let set = |conn: &mut Connection, max_streams, max_local_streams| {
			conn.set_limits(Limits {
				max_streams: NonZeroU64::new(max_streams),
				max_local_streams: NonZeroU64::new(max_local_streams),
				..Limits::default()
			})
			.unwrap()
		};
		// Zero leaves a limit as it is.
		set(&mut pair.server, 3, 0);
		assert_eq!(waiting.each_ref().map(|w| w.wakes()), [0; 2], "{version:?}");
		set(&mut pair.server, 0, 6);
		assert_eq!(waiting.each_ref().map(|w| w.wakes()), [1; 2], "{version:?}");
		assert_eq!(openable(&mut pair.server), [2; 2], "{version:?}");
		pair.drive();
		assert_eq!(openable(&mut pair.client), [1; 2], "{version:?}");
	}
}
