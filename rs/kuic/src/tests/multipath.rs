//! Multipath (RFC 10069) at a limit of one path: negotiating it, the move to the many-path route
//! at authenticated handshake completion, and the frames path 0 takes there

use std::num::NonZeroU8;

use super::*;
use crate::{
	coding::BufMutExt,
	crypto,
	endpoint::ConnectError,
	frame::{EcnCounts, NewConnectionId, PathAbandon, PathAck, PathStatus, RetireConnectionId},
	path::{self, Id as PathId, Status},
};

/// Writes one frame
type Encode<'a> = &'a dyn Fn(&mut Vec<u8>);

/// Negotiate multipath without room for an extra path
const ONE: Option<NonZeroU8> = Some(NonZeroU8::MIN);

fn with_paths(transport: &mut transport::Config, paths: Option<NonZeroU8>) {
	transport.max_paths = paths;
}

/// A pair whose server keeps up to `server` paths, and the client config to dial it keeping up to
/// `client`, each `None` to refuse multipath
fn pair(server: Option<NonZeroU8>, client: Option<NonZeroU8>) -> (Pair, client::Config) {
	let mut server_config = server_config();
	with_paths(&mut server_config.transport, server);
	let pair = Pair::new(Default::default(), server_config);
	let mut client_config = client_config();
	with_paths(&mut client_config.transport, client);
	(pair, client_config)
}

/// A path ID obtained on a multipath connection never aliases the only path of another.
#[test]
fn path_handles_and_frame_counters() {
	let _guard = subscribe();
	let limit = NonZeroU8::new(2);
	let (mut multi, config) = pair(limit, limit);
	let (client_ch, server_ch) = multi.connect_with(config);
	multi.drive();
	let local = path::Local(42);
	multi.add_path(local);
	let mut open = path::Open::new(local, multi.server.addr);
	assert_eq!(open.status, Status::Available);
	open.status = Status::Backup;
	let now = multi.time;
	let client = multi.client_conn_mut(client_ch);
	let id = client.open_path(now, open).unwrap();
	assert_eq!(id.index(), 1);
	assert_eq!(client.open_path(now, open), Err(path::Error::Limit));
	multi.drive();
	let client = multi.client_conn_mut(client_ch);
	assert_eq!(client.path_state(id), Some(path::State::Live));
	assert!(client.path_stats(id).unwrap().sent_packets > 0);
	let tx = client.stats().frame_tx;
	let rx = multi.server_conn_mut(server_ch).stats().frame_rx;
	assert_eq!((tx.path_status, tx.paths_blocked), (1, 1));
	assert_eq!((rx.path_status, rx.paths_blocked), (1, 1));

	let now = multi.time;
	multi.client_conn_mut(client_ch).abandon_path(now, id).unwrap();
	multi.drive();
	assert_eq!(multi.client_conn_mut(client_ch).stats().frame_tx.path_abandon, 1);
	assert_eq!(multi.server_conn_mut(server_ch).stats().frame_rx.path_abandon, 1);

	let (mut single, config) = pair(None, None);
	let (ch, _) = single.connect_with(config);
	let now = single.time;
	let conn = single.client_conn_mut(ch);
	assert_eq!(conn.paths(), [PathId::default()]);
	assert!(conn.path_stats(PathId::default()).is_some());
	assert!(conn.path_stats(id).is_none());
	assert_eq!(conn.path_state(id), None);
	assert_eq!(conn.abandon_path(now, id), Err(path::Error::Unknown));
	let stats = conn.stats();
	for frames in [stats.frame_tx, stats.frame_rx] {
		assert_eq!(frames.path_abandon, 0);
		assert_eq!(frames.path_status, 0);
		assert_eq!(frames.max_path_id, 0);
		assert_eq!(frames.paths_blocked, 0);
		assert_eq!(frames.path_cids_blocked, 0);
	}
}

/// A connected pair that negotiated multipath at a limit of one path
fn connected() -> (Pair, ConnectionHandle, ConnectionHandle) {
	let (mut pair, config) = pair(ONE, ONE);
	let (client_ch, server_ch) = pair.connect_with(config);
	assert!(pair.client_conn_mut(client_ch).is_many());
	assert!(pair.server_conn_mut(server_ch).is_many());
	(pair, client_ch, server_ch)
}

/// Deliver `frames` to the server in a 1-RTT packet of the client's, and drive both
fn client_sends(pair: &mut Pair, client_ch: ConnectionHandle, frames: &[u8]) {
	let now = pair.time;
	let packet = pair.client_conn_mut(client_ch).forge_packet(now, SpaceId::Data, frames);
	pair.server.inbound.push_back((now, None, packet.as_slice().into()));
	pair.drive();
}

/// The transport error code the server's connection closed with, if it did
fn server_error(pair: &mut Pair, server_ch: ConnectionHandle) -> Option<TransportErrorCode> {
	match pair.server_conn_mut(server_ch).error()? {
		ConnectionError::TransportError(err) => Some(err.code),
		err => panic!("closed with {err:?}"),
	}
}

/// Both ends negotiate multipath only when both set a path limit, and the connection runs the
/// many-path route only then
#[test]
fn negotiates_only_when_both_ends_opt_in() {
	let _guard = subscribe();
	for (server, client) in [(ONE, ONE), (None, ONE), (ONE, None), (None, None)] {
		let negotiated = server.is_some() && client.is_some();
		let (mut pair, config) = pair(server, client);
		let (client_ch, server_ch) = pair.connect_with(config);
		let client_conn = pair.client_conn_mut(client_ch);
		assert_eq!(
			(client_conn.max_paths(), client_conn.is_many()),
			(client.filter(|_| negotiated), negotiated),
			"{server:?} {client:?}"
		);
		let server_conn = pair.server_conn_mut(server_ch);
		assert_eq!(
			(server_conn.max_paths(), server_conn.is_many()),
			(server.filter(|_| negotiated), negotiated),
			"{server:?} {client:?}"
		);
		// Each end advertises its limit whether or not the other end takes it
		assert_eq!(
			pair.client_conn_mut(client_ch).peer_initial_max_path_id().is_some(),
			server.is_some()
		);
		assert_eq!(
			pair.server_conn_mut(server_ch).peer_initial_max_path_id().is_some(),
			client.is_some()
		);
	}
}

/// A connection takes the many-path route as its handshake completes, and only then: a server's
/// stays on one path through the client's first flight and moves on the client's Finished
#[test]
fn route_changes_at_handshake_completion() {
	let _guard = subscribe();
	let (mut pair, config) = pair(ONE, ONE);
	let client_ch = pair.begin_connect(config);
	pair.drive_client();
	pair.drive_server();
	let server_ch = pair.server.assert_accept();
	assert!(
		!pair.server_conn_mut(server_ch).is_many(),
		"on the client's first Initial"
	);
	assert!(!pair.client_conn_mut(client_ch).is_many(), "before the server's flight");
	pair.drive();
	assert!(pair.client_conn_mut(client_ch).is_many());
	assert!(pair.server_conn_mut(server_ch).is_many());
}

/// The client's 1-RTT packets that overtake its Finished wait for the server's route change,
/// including one carrying a multipath frame only the many-path route decodes
#[test]
fn one_rtt_ahead_of_the_finished_waits_for_the_route() {
	let _guard = subscribe();
	let (mut pair, config) = pair(ONE, ONE);
	let client_ch = pair.begin_connect(config);
	pair.drive_client();
	pair.drive_server();
	let server_ch = pair.server.assert_accept();
	// The client completes the handshake on the server's flight; hold its Finished back
	pair.client.drive(pair.time, pair.server.addr);
	assert!(pair.client_conn_mut(client_ch).is_many());
	pair.client.delay_outbound();

	let s = pair
		.client_streams(client_ch)
		.open(Dir::Uni, Default::default())
		.unwrap();
	const MSG: &[u8] = b"hello";
	pair.client_send(client_ch, s).write(&mut &MSG[..]).unwrap();
	pair.client_send(client_ch, s).finish().unwrap();
	// Once the pacer lets the data go, after the handshake flights
	pair.time = pair.client.next_wakeup().unwrap();
	pair.client.drive(pair.time, pair.server.addr);
	let early = pair.client.outbound.len();
	assert!(early > 0);

	// The 1-RTT datagrams reach the server first, which buffers them on the one-path route, with
	// a PATH_STATUS that route would refuse as an unknown frame type
	pair.client.finish_delay();
	pair.drive_client();
	let rest = pair.server.inbound.split_off(early);
	let mut status = Vec::new();
	PathStatus {
		path: VarInt(0),
		sequence: VarInt(1),
		status: Status::Backup,
	}
	.encode(&mut status);
	let now = pair.time;
	let packet = pair
		.client_conn_mut(client_ch)
		.forge_packet(now, SpaceId::Data, &status);
	pair.server.inbound.push_back((now, None, packet.as_slice().into()));
	pair.drive_server();
	let server = pair.server_conn_mut(server_ch);
	assert!(server.is_handshaking());
	assert!(!server.is_many());

	// The Finished moves it, then the buffered packets run
	pair.server.inbound.extend(rest);
	pair.drive();
	let server = pair.server_conn_mut(server_ch);
	assert!(server.is_many());
	assert!(server.error().is_none());
	assert_eq!(pair.client_conn_mut(client_ch).stats().path.lost_packets, 0);
	let mut recv = pair.server_recv(server_ch, s);
	let mut chunks = recv.test_reader();
	assert_matches!(chunks.next(usize::MAX), Ok(Some(chunk)) if chunk == MSG);
}

/// A close queued while the Finished is outstanding ends the connection whichever end queued it:
/// the client's rides after its Finished, which still moves the server; the server's comes before
/// it, and a closed connection has no route to take
#[test]
fn close_queued_while_the_finished_is_outstanding() {
	let _guard = subscribe();
	const REASON: &str = "bye";

	let (mut pair, config) = pair(ONE, ONE);
	let client_ch = pair.begin_connect(config);
	pair.drive_client();
	pair.drive_server();
	pair.client.drive(pair.time, pair.server.addr);
	pair.client.delay_outbound();
	let now = pair.time;
	pair.client_conn_mut(client_ch).close(now, VarInt(42), REASON.into());
	pair.client.drive(pair.time, pair.server.addr);
	pair.client.finish_delay();
	pair.drive();
	let server_ch = pair.server.assert_accept();
	let server = pair.server_conn_mut(server_ch);
	assert!(is_connected(server));
	assert!(server.is_many());
	assert_matches!(server.error(),
		Some(ConnectionError::ApplicationClosed(ApplicationClose { error_code: VarInt(42), reason }))
			if reason == REASON);

	let (mut second, config) = self::pair(ONE, ONE);
	let client_ch = second.begin_connect(config);
	second.drive_client();
	second.drive_server();
	let server_ch = second.server.assert_accept();
	let now = second.time;
	second.server_conn_mut(server_ch).close(now, VarInt(7), REASON.into());
	second.drive();
	assert!(!second.server_conn_mut(server_ch).is_many());
	// Before the handshake completes, an application close goes as a transport one (RFC 9000
	// section 10.2.3)
	assert_matches!(second.client_conn_mut(client_ch).error(),
		Some(ConnectionError::ConnectionClosed(close)) if close.error_code == TransportErrorCode::APPLICATION_ERROR);
}

/// A Retry restarts the handshake on a new connection ID, after which both ends still move routes
/// at its completion and carry data
#[test]
fn route_changes_after_a_retry() {
	let _guard = subscribe();
	let (mut pair, config) = pair(ONE, ONE);
	pair.server.handle_incoming = Box::new(|incoming| match incoming.remote_address_validated() {
		true => IncomingConnectionBehavior::Accept,
		false => IncomingConnectionBehavior::Retry,
	});
	let (client_ch, server_ch) = pair.connect_with(config);
	assert!(pair.client_conn_mut(client_ch).is_many());
	assert!(pair.server_conn_mut(server_ch).is_many());
	let s = pair
		.client_streams(client_ch)
		.open(Dir::Uni, Default::default())
		.unwrap();
	pair.client_send(client_ch, s).write(&mut &b"after retry"[..]).unwrap();
	pair.drive();
	let mut recv = pair.server_recv(server_ch, s);
	let mut chunks = recv.test_reader();
	assert_matches!(chunks.next(usize::MAX), Ok(Some(chunk)) if &chunk[..] == b"after retry");
}

/// Every datagram a negotiated connection's handshake and first transfer send, on plaintext
/// crypto from a fixed seed, with each connection built on the many-path route or moving there
fn route_trace(many_route: bool) -> Vec<Bytes> {
	crate::entropy::reseed(5);
	let transport = |base: transport::Config| transport::Config {
		max_paths: ONE,
		deterministic_packet_numbers: true,
		many_route,
		..base
	};
	let mut server = crate::fuzz::Plaintext::server();
	server.transport = transport(server.transport);
	let mut client = crate::fuzz::Plaintext::client();
	client.transport = transport(client.transport);
	let mut pair = Pair::new(Default::default(), server);
	pair.sent = Some(Vec::new());
	// Plaintext crypto has no handshake data, which `connect_with` waits on
	let client_ch = pair.begin_connect(client);
	pair.drive();
	let server_ch = pair.server.assert_accept();
	assert!(pair.client_conn_mut(client_ch).is_many());
	assert!(pair.server_conn_mut(server_ch).is_many());
	assert!(pair.client_conn_mut(client_ch).max_paths().is_some());
	let s = pair
		.client_streams(client_ch)
		.open(Dir::Bi, Default::default())
		.unwrap();
	pair.client_send(client_ch, s).write(&mut &[7; 20_000][..]).unwrap();
	pair.client_send(client_ch, s).finish().unwrap();
	pair.drive();
	pair.sent.take().unwrap()
}

/// A connection that moves to the many-path route at handshake completion sends what one built
/// on it sends, byte for byte, so the move changes nothing on the wire
#[test]
fn moving_routes_sends_what_one_built_there_sends() {
	let _guard = subscribe();
	let moved = route_trace(false);
	let built = route_trace(true);
	assert!(moved.len() > 10, "a handshake and a transfer");
	assert_eq!(moved.len(), built.len());
	for (i, (moved, built)) in moved.iter().zip(&built).enumerate() {
		assert_eq!(moved, built, "datagram {i}");
	}
}

/// Each of RFC 10069's frames naming path 1 is refused under a limit of one path, which allows
/// path 0 alone (section 4)
#[test]
fn refuses_a_path_past_the_limit() {
	let _guard = subscribe();
	let path = PathId(1);
	let wire = VarInt::from(path);
	let mut ranges = ArrayRangeSet::new();
	ranges.insert(0..1);
	let frames: [Encode<'_>; 8] = [
		&|buf| PathAck::encode(path, 0, &ranges, None, buf),
		&|buf| {
			PathAbandon {
				path: wire,
				error_code: VarInt(0),
			}
			.encode(buf)
		},
		&|buf| {
			PathStatus {
				path: wire,
				sequence: VarInt(1),
				status: Status::Available,
			}
			.encode(buf)
		},
		&|buf| {
			NewConnectionId {
				path: Some(wire),
				sequence: 0,
				retire_prior_to: 0,
				id: ConnectionId::new(&[0xab; 8]),
				reset_token: [0xcd; crate::RESET_TOKEN_SIZE].into(),
			}
			.encode(buf)
		},
		&|buf| {
			RetireConnectionId {
				path: Some(wire),
				sequence: 0,
			}
			.encode(buf)
		},
		&|buf| frame::encode_paths_blocked(path, buf),
		&|buf| frame::encode_path_cids_blocked(path, VarInt(0), buf),
		// Past the 32 bits a path ID has (section 2.1)
		&|buf| {
			buf.write(FrameType::PATH_STATUS_AVAILABLE);
			buf.write(VarInt::from_u64(1 << 32).unwrap());
			buf.write(VarInt(1));
		},
	];
	for (i, encode) in frames.iter().enumerate() {
		let (mut pair, client_ch, server_ch) = connected();
		let mut frame = Vec::new();
		encode(&mut frame);
		client_sends(&mut pair, client_ch, &frame);
		assert_eq!(
			server_error(&mut pair, server_ch),
			Some(TransportErrorCode::PROTOCOL_VIOLATION),
			"frame {i}"
		);
	}
}

/// Path 0's frames are taken: a PATH_STATUS or PATHS_BLOCKED is noted, and a raised MAX_PATH_ID
/// is recorded while a later lower one is ignored (RFC 10069 section 4.6)
#[test]
fn path_zero_frames_are_taken() {
	let _guard = subscribe();
	let (mut pair, client_ch, server_ch) = connected();
	let mut frames = Vec::new();
	PathStatus {
		path: VarInt(0),
		sequence: VarInt(1),
		status: Status::Backup,
	}
	.encode(&mut frames);
	frame::encode_paths_blocked(PathId::ZERO, &mut frames);
	frame::encode_max_path_id(PathId(7), &mut frames);
	frame::encode_max_path_id(PathId(3), &mut frames);
	client_sends(&mut pair, client_ch, &frames);
	let server = pair.server_conn_mut(server_ch);
	assert_eq!(server.error(), None);
	assert_eq!(server.remote_max_path_id(), Some(PathId(7)));
	let rx = server.stats().frame_rx;
	assert_eq!(rx.path_status, 1);
	assert_eq!(rx.paths_blocked, 1);
	assert_eq!(rx.max_path_id, 2);
}

/// The PATH_ forms of the connection ID frames naming path 0 act as their RFC 9000 forms (RFC
/// 10069 section 3.2): each overflowing the peer's limit, or retiring a sequence never issued,
/// fails as the RFC 9000 form does
#[test]
fn path_cid_frames_act_as_their_rfc9000_forms() {
	let _guard = subscribe();
	for path in [None, Some(VarInt(0))] {
		let (mut pair, client_ch, server_ch) = connected();
		let mut frame = Vec::new();
		NewConnectionId {
			path,
			sequence: 100,
			retire_prior_to: 0,
			id: ConnectionId::new(&[0xab; 8]),
			reset_token: [0xcd; crate::RESET_TOKEN_SIZE].into(),
		}
		.encode(&mut frame);
		client_sends(&mut pair, client_ch, &frame);
		assert_eq!(
			server_error(&mut pair, server_ch),
			Some(TransportErrorCode::CONNECTION_ID_LIMIT_ERROR),
			"{path:?}"
		);

		let (mut pair, client_ch, server_ch) = connected();
		let mut frame = Vec::new();
		RetireConnectionId { path, sequence: 100 }.encode(&mut frame);
		client_sends(&mut pair, client_ch, &frame);
		assert_eq!(
			server_error(&mut pair, server_ch),
			Some(TransportErrorCode::PROTOCOL_VIOLATION),
			"{path:?}"
		);
	}
}

/// A MAX_PATH_ID below the peer's initial limit is refused (RFC 10069 section 4.6)
#[test]
fn max_path_id_below_the_initial_limit_is_refused() {
	let _guard = subscribe();
	let (mut pair, config) = pair(ONE, ONE);
	// The server advertises path ID 2 as its initial limit
	let mut server_config = server_config();
	with_paths(&mut server_config.transport, NonZeroU8::new(3));
	pair.server.endpoint.set_server_config(Some(server_config));
	let (client_ch, server_ch) = pair.connect_with(config);
	assert_eq!(pair.client_conn_mut(client_ch).remote_max_path_id(), Some(PathId(2)));
	let mut frame = Vec::new();
	frame::encode_max_path_id(PathId(1), &mut frame);
	let now = pair.time;
	let packet = pair.server_conn_mut(server_ch).forge_packet(now, SpaceId::Data, &frame);
	pair.client.inbound.push_back((now, None, packet.as_slice().into()));
	pair.drive();
	assert_matches!(
		pair.client_conn_mut(client_ch).error(),
		Some(ConnectionError::TransportError(TransportError {
			code: TransportErrorCode::PROTOCOL_VIOLATION,
			..
		}))
	);
}

/// A PATH_CIDS_BLOCKED may name the next sequence number this end issues for path 0, but not past
/// it (RFC 10069 section 4.7)
#[test]
fn path_cids_blocked_past_what_was_issued_is_refused() {
	let _guard = subscribe();
	for past in [false, true] {
		let (mut pair, client_ch, server_ch) = connected();
		let next = pair.server_conn_mut(server_ch).issued_cids() + u64::from(past);
		let mut frame = Vec::new();
		frame::encode_path_cids_blocked(PathId::ZERO, VarInt::from_u64(next).unwrap(), &mut frame);
		client_sends(&mut pair, client_ch, &frame);
		let expected = past.then_some(TransportErrorCode::PROTOCOL_VIOLATION);
		assert_eq!(server_error(&mut pair, server_ch), expected, "{past}");
	}
}

/// A peer that abandons path 0, the only path, closes the connection with NO_VIABLE_PATH
#[test]
fn peer_abandoning_the_only_path_closes() {
	let _guard = subscribe();
	let (mut pair, client_ch, server_ch) = connected();
	let mut frame = Vec::new();
	PathAbandon {
		path: VarInt(0),
		error_code: VarInt(0),
	}
	.encode(&mut frame);
	client_sends(&mut pair, client_ch, &frame);
	assert_eq!(
		server_error(&mut pair, server_ch),
		Some(TransportErrorCode::NO_VIABLE_PATH)
	);
}

/// A multipath frame is an unknown frame type to a connection that did not negotiate multipath,
/// on the one-path route
#[test]
fn refuses_multipath_frames_without_multipath() {
	let _guard = subscribe();
	let (mut pair, config) = pair(None, ONE);
	let (client_ch, server_ch) = pair.connect_with(config);
	assert!(!pair.server_conn_mut(server_ch).is_many());
	let mut frame = Vec::new();
	frame::encode_max_path_id(PathId(4), &mut frame);
	client_sends(&mut pair, client_ch, &frame);
	assert_eq!(
		server_error(&mut pair, server_ch),
		Some(TransportErrorCode::FRAME_ENCODING_ERROR)
	);
}

/// Each end's path 0 drops the handshake's packet number spaces once the handshake is confirmed,
/// including a server's, which discarded them before it changed routes
#[test]
fn route_change_keeps_no_discarded_handshake_spaces() {
	let _guard = subscribe();
	let (mut pair, client_ch, server_ch) = connected();
	assert!(!pair.server_conn_mut(server_ch).holds_handshake_spaces());
	assert!(!pair.client_conn_mut(client_ch).holds_handshake_spaces());
}

/// What a negotiated connection's server can run on from its first datagram: the one-path route,
/// with no path limit; the many-path route it moves to; and the many-path route it is built on
const ROUTES: [(Option<NonZeroU8>, bool); 3] = [(None, false), (ONE, false), (ONE, true)];

/// The datagram that completes the handshake counts once, whichever route reads the packets in
/// it, when packets follow the one that changes routes, as a peer that coalesces an Initial, its
/// Finished, and 1-RTT data sends
#[test]
fn route_change_counts_its_datagram_once() {
	let _guard = subscribe();
	for (paths, many_route) in ROUTES {
		let mut server_config = server_config();
		with_paths(&mut server_config.transport, paths);
		server_config.transport.many_route = many_route;
		let mut pair = Pair::new(Default::default(), server_config);
		let mut config = client_config();
		with_paths(&mut config.transport, paths);
		config.transport.many_route = many_route;
		let server_addr = pair.server.addr;
		let client_ch = pair.begin_connect(config);
		pair.drive_client();
		pair.drive_server();
		// The client takes the server's flight without answering yet, so it still holds its
		// Initial keys, then sends its Finished
		let now = pair.time;
		pair.client.receive_only(now, server_addr);
		let initial = pair
			.client_conn_mut(client_ch)
			.forge_packet(now, SpaceId::Initial, &[0x01]);
		pair.drive_client();
		let (at, ecn, finished) = pair.server.inbound.pop_front().unwrap();
		let one_rtt = pair
			.client_conn_mut(client_ch)
			.forge_packet(now, SpaceId::Data, &[0; 64]);
		let mut datagram = initial;
		datagram.extend_from_slice(&finished);
		datagram.extend_from_slice(&one_rtt);
		let server_ch = *pair.server.connections.keys().next().unwrap();
		let before = pair.server_conn_mut(server_ch).stats().udp_rx;
		pair.server.inbound.push_front((at, ecn, datagram.as_slice().into()));
		pair.drive_server();
		let server = pair.server_conn_mut(server_ch);
		assert_eq!(server.is_many(), paths.is_some(), "{paths:?} {many_route}");
		let after = server.stats().udp_rx;
		assert_eq!(after.datagrams - before.datagrams, 1, "{paths:?} {many_route}");
		assert_eq!(
			after.bytes - before.bytes,
			datagram.len() as u64,
			"{paths:?} {many_route}"
		);
	}
}

/// A server that keeps a path limit sends a client using zero-length connection IDs none, which
/// RFC 10069 section 2.1 has that client refuse
#[test]
fn zero_length_cid_client_hears_no_path_limit() {
	let _guard = subscribe();
	let mut server_config = server_config();
	with_paths(&mut server_config.transport, ONE);
	let server = Endpoint::new(
		endpoint::Config {
			server: Some(server_config),
			..endpoint::Config::default()
		},
		true,
	)
	.unwrap();
	let client = Endpoint::new(
		endpoint::Config {
			cid_generator: Some(Arc::new(|| Box::new(RandomConnectionIdGenerator::new(0)))),
			..endpoint::Config::default()
		},
		true,
	)
	.unwrap();
	let mut pair = Pair::new_from_endpoint(client, server);
	// The client keeps one path, as zero-length connection IDs require
	let (client_ch, server_ch) = pair.connect_with(one_path_client_config());
	assert_eq!(pair.client_conn_mut(client_ch).peer_initial_max_path_id(), None);
	assert!(!pair.client_conn_mut(client_ch).is_closed());
	assert!(!pair.server_conn_mut(server_ch).is_closed());
}

/// A client's crypto that refuses to protect packets on any path but 0, as a provider without
/// rustls's per-path methods does
struct NoPaths(Arc<dyn crypto::ClientConfig>);

impl crypto::ClientConfig for NoPaths {
	fn provider(&self) -> Option<&Arc<rustls::crypto::CryptoProvider>> {
		self.0.provider()
	}

	fn start_session(
		self: Arc<Self>,
		version: crate::Version,
		server_name: &str,
		params: &TransportParameters,
	) -> Result<Box<dyn crypto::Session>, ConnectError> {
		self.0.clone().start_session(version, server_name, params)
	}

	fn multipath(&self) -> bool {
		false
	}
}

/// [`NoPaths`] for a server
struct NoServerPaths(Arc<dyn crypto::ServerConfig>);

impl crypto::ServerConfig for NoServerPaths {
	fn provider(&self) -> Option<&Arc<rustls::crypto::CryptoProvider>> {
		self.0.provider()
	}

	fn initial_keys(&self, version: crate::Version, dst_cid: ConnectionId) -> Option<crypto::Keys> {
		self.0.initial_keys(version, dst_cid)
	}

	fn retry_tag(&self, version: crate::Version, orig_dst_cid: ConnectionId, packet: &[u8]) -> [u8; 16] {
		self.0.retry_tag(version, orig_dst_cid, packet)
	}

	fn start_session(
		self: Arc<Self>,
		version: crate::Version,
		params: &TransportParameters,
	) -> Result<Box<dyn crypto::Session>, TransportError> {
		self.0.clone().start_session(version, params)
	}

	fn multipath(&self) -> bool {
		false
	}
}

/// A path limit on crypto that cannot seal per path, or with zero-length connection IDs, or on a
/// client with receive timestamps, is refused where the config is checked, so nothing is
/// advertised that the connection could not honor; without a limit the same configs run
#[test]
fn multipath_configs_are_refused_where_checked() {
	let _guard = subscribe();
	let remote = SocketAddr::new(Ipv6Addr::LOCALHOST.into(), 4433);
	let dial = |endpoint: &mut Endpoint, config: &client::Config| {
		endpoint
			.connect(
				Instant::now(),
				Dial {
					config,
					remote,
					server_name: "localhost",
				},
			)
			.map(|_| ())
	};
	let refused = |result: Result<(), ConnectError>| {
		assert_matches!(result, Err(ConnectError::Config(ConfigError::Multipath)));
	};
	let mut endpoint = Endpoint::new(endpoint::Config::default(), true).unwrap();

	let quic = Arc::new(crypto::rustls::QuicClientConfig::new(Arc::new(client_crypto())));
	let mut no_paths = client::Config::from_crypto(Arc::new(NoPaths(quic)));
	with_paths(&mut no_paths.transport, ONE);
	refused(dial(&mut endpoint, &no_paths));
	with_paths(&mut no_paths.transport, None);
	dial(&mut endpoint, &no_paths).unwrap();

	let mut timestamps = client_config();
	with_paths(&mut timestamps.transport, ONE);
	timestamps.transport.receive_timestamps = NonZeroU32::new(8);
	refused(dial(&mut endpoint, &timestamps));
	with_paths(&mut timestamps.transport, None);
	dial(&mut endpoint, &timestamps).unwrap();

	// A limit over one path is served
	let mut more = client_config();
	with_paths(&mut more.transport, NonZeroU8::new(4));
	dial(&mut endpoint, &more).unwrap();

	let empty = || -> Box<dyn ConnectionIdGenerator> { Box::new(RandomConnectionIdGenerator::new(0)) };
	let mut empty_cids = Endpoint::new(
		endpoint::Config {
			cid_generator: Some(Arc::new(empty)),
			..endpoint::Config::default()
		},
		true,
	)
	.unwrap();
	let mut config = client_config();
	with_paths(&mut config.transport, ONE);
	refused(dial(&mut empty_cids, &config));

	// A server, at its endpoint
	let serve = |crypto: Arc<dyn crypto::ServerConfig>, cids: Option<fn() -> Box<dyn ConnectionIdGenerator>>| {
		let mut server = server::Config::from_crypto(crypto);
		with_paths(&mut server.transport, ONE);
		Endpoint::new(
			endpoint::Config {
				server: Some(server),
				cid_generator: cids.map(|cids| Arc::new(cids) as crate::endpoint::CidGenerator),
				..endpoint::Config::default()
			},
			true,
		)
		.map(|_| ())
	};
	let rustls = || -> Arc<dyn crypto::ServerConfig> {
		Arc::new(crypto::rustls::QuicServerConfig::new(Arc::new(server_crypto())))
	};
	serve(rustls(), None).unwrap();
	assert_eq!(
		serve(Arc::new(NoServerPaths(rustls())), None),
		Err(ConfigError::Multipath)
	);
	assert_eq!(serve(rustls(), Some(empty)), Err(ConfigError::Multipath));
}

/// A server that keeps receive timestamps and a path limit keeps them on a connection that did
/// not negotiate multipath, while neither end of one that did emits them, though the server asked
/// for them
#[test]
fn receive_timestamps_stay_on_the_one_path_route() {
	let _guard = subscribe();
	let mut server_config = server_config();
	with_paths(&mut server_config.transport, ONE);
	server_config.transport.receive_timestamps = NonZeroU32::new(8);
	let mut pair = Pair::new(Default::default(), server_config);

	let mut one = client_config();
	with_paths(&mut one.transport, None);
	one.transport.receive_timestamps = NonZeroU32::new(8);
	let (client_ch, server_ch) = pair.connect_with(one);
	assert!(!pair.server_conn_mut(server_ch).is_many());
	assert!(pair.server_conn_mut(server_ch).logs_receive_timestamps());
	assert!(pair.client_conn_mut(client_ch).logs_receive_timestamps());

	let mut many = client_config();
	with_paths(&mut many.transport, ONE);
	let (client_ch, server_ch) = pair.connect_with(many);
	assert!(pair.server_conn_mut(server_ch).is_many());
	assert!(!pair.server_conn_mut(server_ch).logs_receive_timestamps());
	assert!(!pair.client_conn_mut(client_ch).logs_receive_timestamps());
}

/// A PATH_ACK_RECEIVE_TIMESTAMPS of path 0, from a peer that sends RFC 10069's ACKs with their
/// receive timestamps, acknowledges its ranges and drops its timestamps, at an end that asked for
/// them; an end that did not refuses it, as it does an ACK_RECEIVE_TIMESTAMPS, and so does one that
/// asked for fewer timestamps than it carries, with or without ECN counts
#[test]
fn path_ack_receive_timestamps() {
	let _guard = subscribe();
	for (limit, ecn) in [(16, false), (16, true), (0, false), (4, false), (4, true)] {
		let mut server_config = server_config();
		with_paths(&mut server_config.transport, ONE);
		server_config.transport.receive_timestamps = NonZeroU32::new(limit);
		// The forged frame acknowledges every number below `next`, so none may be a skipped one.
		server_config.transport.deterministic_packet_numbers = true;
		let mut pair = Pair::new(Default::default(), server_config);
		let mut config = client_config();
		with_paths(&mut config.transport, ONE);
		let (client_ch, server_ch) = pair.connect_with(config);

		// Data the client acknowledges only with the forged frame below
		let s = pair
			.server_streams(server_ch)
			.open(Dir::Uni, Default::default())
			.unwrap();
		pair.server_send(server_ch, s).write(&mut &[1; 3000][..]).unwrap();
		pair.drive_server();
		pair.client.inbound.clear();
		let (next, _) = pair.server_conn_mut(server_ch).packet_numbers(SpaceId::Data);
		assert!(pair.server_conn_mut(server_ch).bytes_in_flight() > 0);
		// One timestamp a packet, so more than four and no more than sixteen
		assert!((5..=16).contains(&next), "{next} packets");

		let mut ranges = ArrayRangeSet::new();
		ranges.insert(0..next);
		let mut frame = Vec::new();
		let received = (0..next).rev().map(|packet| (packet, 1000 + packet));
		let counts = ecn.then_some(EcnCounts::ZERO);
		PathAck::encode_receive_timestamps(PathId::ZERO, 0, &ranges, counts.as_ref(), received, &mut frame);
		let now = pair.time;
		let packet = pair.client_conn_mut(client_ch).forge_packet(now, SpaceId::Data, &frame);
		pair.server.inbound.push_back((now, None, packet.as_slice().into()));
		pair.drive_server();
		let server = pair.server_conn_mut(server_ch);
		match u64::from(limit) >= next {
			true => {
				assert!(server.error().is_none(), "limit {limit} ecn {ecn}");
				assert_eq!(server.bytes_in_flight(), 0, "its ranges acknowledged everything");
				assert_eq!(server.packet_numbers(SpaceId::Data).1, Some(next - 1));
			}
			false => assert_matches!(
				server.error(),
				Some(ConnectionError::TransportError(TransportError {
					code: TransportErrorCode::PROTOCOL_VIOLATION,
					..
				})),
				"limit {limit} ecn {ecn}"
			),
		}
	}
}

/// RFC 10069 section 4 refuses a multipath frame in any packet but 1-RTT. A 0-RTT packet never
/// reaches a connection, alone or coalesced ahead of a 1-RTT packet, so one carrying a multipath
/// frame after the route change does nothing while the 1-RTT packet behind it is read.
#[test]
fn zero_rtt_multipath_frame_never_reaches_the_connection() {
	let _guard = subscribe();
	let (mut pair, client_ch, server_ch) = connected();
	// A PATH_ABANDON of the only path, which would close the connection were it read
	let mut abandon = Vec::new();
	PathAbandon {
		path: VarInt(0),
		error_code: VarInt(0),
	}
	.encode(&mut abandon);
	let zero_rtt = {
		let cid = [0x5a; 8];
		let mut packet = vec![0xd0];
		packet.extend_from_slice(&crate::Version::V1.wire().to_be_bytes());
		packet.push(cid.len() as u8);
		packet.extend_from_slice(&cid);
		packet.push(cid.len() as u8);
		packet.extend_from_slice(&cid);
		// The length, a one-byte packet number, then the frame
		packet.write_var(1 + abandon.len() as u64);
		packet.push(0);
		packet.extend_from_slice(&abandon);
		packet
	};
	let pings = |pair: &mut Pair| pair.server_conn_mut(server_ch).stats().frame_rx.ping;
	let before = pings(&mut pair);

	let now = pair.time;
	pair.server.inbound.push_back((now, None, zero_rtt.as_slice().into()));
	pair.drive();
	assert!(pair.server_conn_mut(server_ch).error().is_none());

	let ping = pair
		.client_conn_mut(client_ch)
		.forge_packet(now, SpaceId::Data, &[0x01]);
	let mut datagram = zero_rtt;
	datagram.extend_from_slice(&ping);
	let now = pair.time;
	pair.server.inbound.push_back((now, None, datagram.as_slice().into()));
	pair.drive();
	assert!(pair.server_conn_mut(server_ch).error().is_none());
	assert_eq!(pings(&mut pair), before + 1, "the 1-RTT packet behind it was read");
}

/// The client moves to another port while a server packet is in flight, and the server runs its
/// timers before it sends anything on the new 4-tuple, whose fresh counters hold nothing in flight
/// (moq-dev/moq#11210): the loss detection timer armed for the old 4-tuple's packet no longer fires
fn migration_then_pto(server: Option<NonZeroU8>, client: Option<NonZeroU8>) {
	let (mut pair, config) = pair(server, client);
	let (client_ch, server_ch) = pair.connect_with(config);
	pair.drive();
	// A packet of the server's the client never acknowledges
	let s = pair
		.server_streams(server_ch)
		.open(Dir::Uni, Default::default())
		.unwrap();
	pair.server_send(server_ch, s).write(&mut &b"in flight"[..]).unwrap();
	pair.drive_server();
	pair.client.inbound.clear();

	pair.client.addr = SocketAddr::new(Ipv4Addr::LOCALHOST.into(), pair.next_port());
	pair.client_conn_mut(client_ch).ping();
	pair.drive_client();
	let now = pair.time;
	pair.server.receive_only(now, pair.client.addr);
	assert_eq!(pair.server_conn_mut(server_ch).remote_address(), pair.client.addr);

	// Every timer the server runs before it sends again, the loss detection one among them
	let until = now.saturating_add(Duration::from_secs(1));
	while let Some(at) = pair.server_conn_mut(server_ch).poll_timeout().filter(|&at| at <= until) {
		pair.time = pair.time.max(at);
		pair.server_conn_mut(server_ch).handle_timeout(at);
	}
	pair.drive();
	assert_eq!(pair.server_conn_mut(server_ch).error(), None);
	assert_eq!(pair.client_conn_mut(client_ch).error(), None);
	let mut recv = pair.client_recv(client_ch, s);
	let mut chunks = recv.test_reader();
	assert_matches!(chunks.next(usize::MAX), Ok(Some(chunk)) if &chunk[..] == b"in flight");
}

/// [`migration_then_pto`] on the one-path route
#[test]
fn migration_then_pto_on_one_path() {
	let _guard = subscribe();
	migration_then_pto(None, None);
}

/// [`migration_then_pto`] on the many-path route, which no longer holds the handshake's spaces
#[test]
fn migration_then_pto_on_the_many_path_route() {
	let _guard = subscribe();
	migration_then_pto(ONE, ONE);
}

/// A loss detection timer that fires with nothing in flight, once the peer validated this end's
/// address, probes no handshake space, which the many-path route no longer holds
/// (moq-dev/moq#11210)
fn stale_loss_timer(server: Option<NonZeroU8>, client: Option<NonZeroU8>) {
	let (mut pair, config) = pair(server, client);
	let (client_ch, server_ch) = pair.connect_with(config);
	pair.drive();
	let now = pair.time;
	pair.server_conn_mut(server_ch).arm_loss_detection(now);
	pair.server_conn_mut(server_ch).handle_timeout(now);
	pair.drive();
	assert_eq!(pair.server_conn_mut(server_ch).error(), None);
	assert_eq!(pair.client_conn_mut(client_ch).error(), None);
}

/// [`stale_loss_timer`] on the one-path route
#[test]
fn stale_loss_timer_on_one_path() {
	let _guard = subscribe();
	stale_loss_timer(None, None);
}

/// [`stale_loss_timer`] on the many-path route
#[test]
fn stale_loss_timer_on_the_many_path_route() {
	let _guard = subscribe();
	stale_loss_timer(ONE, ONE);
}

/// A Version Negotiation or Retry packet naming an established connection, marked ECT(0) or CE,
/// changes nothing at either end: unprotected, it belongs to no packet number space whose ACKs
/// report ECN counts (RFC 9000 section 13.4.1), and the many-path route holds no Initial space for
/// it to be counted in
fn unprotected_packet_with_ecn(server: Option<NonZeroU8>, client: Option<NonZeroU8>) {
	for ecn in [EcnCodepoint::Ect0, EcnCodepoint::Ce] {
		for retry in [false, true] {
			for to_server in [false, true] {
				let (mut pair, config) = pair(server, client);
				// A path that bleaches ECN, so nothing else tells either end of it
				pair.rewrite_ecn = Some(None);
				let (client_ch, server_ch) = pair.connect_with(config);
				pair.drive();
				let now = pair.time;
				// A 1-RTT packet names the receiver's connection ID after its first byte
				let named = match to_server {
					true => pair
						.client_conn_mut(client_ch)
						.forge_packet(now, SpaceId::Data, &[0x01]),
					false => pair
						.server_conn_mut(server_ch)
						.forge_packet(now, SpaceId::Data, &[0x01]),
				};
				let dcid = &named[1..9];
				let mut packet = match retry {
					true => vec![0xf0, 0, 0, 0, 1],
					false => vec![0x80, 0, 0, 0, 0],
				};
				packet.push(dcid.len() as u8);
				packet.extend_from_slice(dcid);
				packet.push(0);
				packet.extend_from_slice(&[0xaa; 40]);
				let inbound = match to_server {
					true => &mut pair.server.inbound,
					false => &mut pair.client.inbound,
				};
				inbound.push_back((now, Some(ecn), packet.as_slice().into()));
				pair.drive();
				let case = format!("{ecn:?} retry={retry} to_server={to_server}");
				assert_eq!(pair.server_conn_mut(server_ch).error(), None, "{case}");
				assert_eq!(pair.client_conn_mut(client_ch).error(), None, "{case}");
				assert!(!pair.server_conn_mut(server_ch).receiving_ecn(), "{case}");
				assert!(!pair.client_conn_mut(client_ch).receiving_ecn(), "{case}");
			}
		}
	}
}

/// [`unprotected_packet_with_ecn`] on the one-path route
#[test]
fn unprotected_packet_with_ecn_on_one_path() {
	let _guard = subscribe();
	unprotected_packet_with_ecn(None, None);
}

/// [`unprotected_packet_with_ecn`] on the many-path route
#[test]
fn unprotected_packet_with_ecn_on_the_many_path_route() {
	let _guard = subscribe();
	unprotected_packet_with_ecn(ONE, ONE);
}

/// The bytes a server's `outbound` holds for `to`, which it drains
fn sent_to(pair: &mut Pair, to: SocketAddr) -> u64 {
	pair.server
		.outbound
		.drain(..)
		.filter(|(transmit, _)| transmit.remote == to)
		.map(|(_, datagram)| datagram.len() as u64)
		.sum()
}

/// Drive the server alone through its timers for a while, as heard from `from`, returning what it
/// sent `to`
fn sent_through_timers(pair: &mut Pair, from: SocketAddr, to: SocketAddr) -> u64 {
	let mut sent = 0;
	for _ in 0..12 {
		let Some(at) = pair.server.next_wakeup() else {
			break;
		};
		pair.time = pair.time.max(at);
		let now = pair.time;
		pair.server.drive(now, from);
		sent += sent_to(pair, to);
	}
	sent
}

/// While the handshake runs, copies of the client's Initial from another address carry the
/// connection's ID but are dropped there, and raise nothing the server may send the client's
/// address, which stays three times what it heard from there (RFC 9000 section 8.1)
#[test]
fn off_path_datagrams_raise_no_amplification_limit_while_handshaking() {
	let _guard = subscribe();
	let mut pair = Pair::default();
	let client = pair.client.addr;
	let elsewhere = SocketAddr::new(Ipv4Addr::LOCALHOST.into(), pair.next_port());
	pair.begin_connect(client_config());
	pair.drive_client();
	let (_, ecn, initial) = pair.server.inbound.front().cloned().unwrap();
	let heard = initial.len() as u64;
	// The server reads the Initial and sends what it may, none of which reaches the client
	let now = pair.time;
	pair.server.drive(now, client);
	let mut sent = sent_to(&mut pair, client);
	for _ in 0..3 {
		pair.server.inbound.push_back((now, ecn, initial.clone()));
	}
	pair.server.drive(now, elsewhere);
	sent += sent_to(&mut pair, client);
	sent += sent_through_timers(&mut pair, client, client);
	assert!(sent <= 3 * heard, "sent {sent} for {heard} heard");
}

/// A client that moved is heard once at its new address, and its old datagrams replayed from the
/// old address raise nothing the server may send the new one before it validates it
fn off_path_datagrams_after_migration(paths: Option<NonZeroU8>) {
	let (mut pair, config) = pair(paths, paths);
	let (client_ch, server_ch) = pair.connect_with(config);
	pair.drive();
	// A datagram of the client's to replay later
	pair.client_conn_mut(client_ch).ping();
	pair.drive_client();
	let (_, ecn, old) = pair.server.inbound.back().cloned().unwrap();
	pair.drive();
	// Data for the server to send once the client moves
	let s = pair
		.server_streams(server_ch)
		.open(Dir::Uni, Default::default())
		.unwrap();
	pair.server_send(server_ch, s).write(&mut &[7; 64 * 1024][..]).unwrap();

	let old_addr = pair.client.addr;
	let new_addr = SocketAddr::new(Ipv4Addr::LOCALHOST.into(), pair.next_port());
	pair.client.addr = new_addr;
	pair.client_conn_mut(client_ch).ping();
	pair.drive_client();
	let (_, _, moved) = pair.server.inbound.back().cloned().unwrap();
	let heard = moved.len() as u64;
	let now = pair.time;
	pair.server.drive(now, new_addr);
	let mut sent = sent_to(&mut pair, new_addr);
	for _ in 0..4 {
		pair.server.inbound.push_back((now, ecn, old.clone()));
	}
	pair.server.drive(now, old_addr);
	sent += sent_to(&mut pair, new_addr);
	sent += sent_through_timers(&mut pair, new_addr, new_addr);
	assert_eq!(pair.server_conn_mut(server_ch).is_many(), paths.is_some());
	assert!(sent <= 3 * heard, "sent {sent} for {heard} heard");
}

/// [`off_path_datagrams_after_migration`] on the one-path route
#[test]
fn off_path_datagrams_after_migration_on_one_path() {
	let _guard = subscribe();
	off_path_datagrams_after_migration(None);
}

/// [`off_path_datagrams_after_migration`] on the many-path route
#[test]
fn off_path_datagrams_after_migration_on_the_many_path_route() {
	let _guard = subscribe();
	off_path_datagrams_after_migration(ONE);
}

/// Small authenticated packets carrying only a PATH_CHALLENGE, from an address the client never
/// showed it receives at, draw answers there of no more than three times what came from it, however
/// many arrive (RFC 9000 section 8.2.2)
fn off_path_challenges(paths: Option<NonZeroU8>, per_packet: u8) {
	let (mut pair, config) = pair(paths, paths);
	let (client_ch, server_ch) = pair.connect_with(config);
	pair.drive();
	let client = pair.client.addr;
	let elsewhere = SocketAddr::new(Ipv4Addr::LOCALHOST.into(), pair.next_port());
	let (mut heard, mut sent) = (0, 0);
	for token in 0..8 {
		let mut challenge = Vec::new();
		for i in 0..per_packet {
			challenge.push(0x1a);
			challenge.extend_from_slice(&[token; 7]);
			challenge.push(i);
		}
		let now = pair.time;
		let packet = pair
			.client_conn_mut(client_ch)
			.forge_packet(now, SpaceId::Data, &challenge);
		heard += packet.len() as u64;
		pair.server.inbound.push_back((now, None, packet.as_slice().into()));
		pair.server.drive(now, elsewhere);
		sent += sent_to(&mut pair, elsewhere);
		sent += sent_through_timers(&mut pair, client, elsewhere);
		// At every point, not only overall
		assert!(sent <= 3 * heard, "sent {sent} for {heard} heard");
	}
	assert_eq!(pair.server_conn_mut(server_ch).is_many(), paths.is_some());
	assert!(sent > 0, "answered none");
}

/// A second PATH_CHALLENGE in one packet, left unanswered when the reply had room for one, from
/// an address the path then leaves before validating it, goes unanswered rather than off the
/// path with no credit, whether the path returns to the address it left or moves on, and the
/// server never sends an unvalidated address more than three times what came from it
fn off_path_challenge_without_credit(paths: Option<NonZeroU8>, back: bool) {
	let (mut pair, config) = pair(paths, paths);
	let (client_ch, server_ch) = pair.connect_with(config);
	pair.drive();
	let first = pair.client.addr;
	let second = SocketAddr::new(Ipv6Addr::LOCALHOST.into(), pair.next_port());
	let third = SocketAddr::new(Ipv6Addr::LOCALHOST.into(), pair.next_port());
	let mut heard = std::collections::HashMap::<SocketAddr, u64>::new();
	let mut sent = std::collections::HashMap::<SocketAddr, u64>::new();
	let mut send = |pair: &mut Pair, frames: &[u8], from: SocketAddr, arrives: bool| {
		pair.time = pair.time.saturating_add(Duration::from_micros(200));
		let now = pair.time;
		let packet = pair.client_conn_mut(client_ch).forge_packet(now, SpaceId::Data, frames);
		if !arrives {
			return;
		}
		*heard.entry(from).or_default() += packet.len() as u64;
		pair.server.inbound.push_back((now, None, packet.as_slice().into()));
		pair.server.drive(now, from);
		for (transmit, datagram) in pair.server.outbound.drain(..) {
			*sent.entry(transmit.remote).or_default() += datagram.len() as u64;
		}
		// At every point, for each address never validated
		for addr in [second, third] {
			let (sent, heard) = (
				sent.get(&addr).copied().unwrap_or(0),
				heard.get(&addr).copied().unwrap_or(0),
			);
			assert!(sent <= 3 * heard, "sent {sent} to {addr} for {heard} heard");
		}
	};
	// Forty ACK ranges the client never lets the server drop
	for _ in 0..40 {
		send(&mut pair, &[0x01], first, true);
		send(&mut pair, &[0x01], first, false);
	}
	// The client moves, then challenges twice in one packet, and the reply has room for one
	send(&mut pair, &[0x01], second, true);
	send(&mut pair, &[0x01], second, false);
	let challenges = [
		0x1a, 1, 2, 3, 4, 5, 6, 7, 8, 0x1a, 9, 10, 11, 12, 13, 14, 15, 16, 0, 0, 0,
	];
	let before = pair.server_conn_mut(server_ch).stats().frame_tx.path_response;
	send(&mut pair, &challenges, second, true);
	let answered = pair.server_conn_mut(server_ch).stats().frame_tx.path_response - before;
	assert_eq!(answered, 1, "the reply had room for both");
	// Back to the address it left, or on to another: the second challenge goes unanswered
	let to = if back { first } else { third };
	send(&mut pair, &[0x01], to, false);
	send(&mut pair, &[0x01], to, true);
	let server = pair.server_conn_mut(server_ch);
	assert!(!server.is_closed());
	assert_eq!(server.stats().frame_tx.path_response - before, 1);
}

/// [`off_path_challenge_without_credit`] on the one-path route
#[test]
fn off_path_challenge_without_credit_on_one_path() {
	let _guard = subscribe();
	off_path_challenge_without_credit(None, true);
	off_path_challenge_without_credit(None, false);
}

/// [`off_path_challenge_without_credit`] on the many-path route
#[test]
fn off_path_challenge_without_credit_on_the_many_path_route() {
	let _guard = subscribe();
	off_path_challenge_without_credit(ONE, true);
	off_path_challenge_without_credit(ONE, false);
}

/// An ACK too large for a datagram the anti-amplification limit shrank leaves out its oldest
/// ranges rather than going missing, so no datagram goes out as padding alone
fn ack_within_a_small_budget(paths: Option<NonZeroU8>) {
	let (mut pair, config) = pair(paths, paths);
	let (client_ch, server_ch) = pair.connect_with(config);
	pair.drive();
	let first = pair.client.addr;
	let moved = SocketAddr::new(Ipv6Addr::LOCALHOST.into(), pair.next_port());
	let send = |pair: &mut Pair, from: SocketAddr, arrives: bool| {
		pair.time = pair.time.saturating_add(Duration::from_micros(200));
		let now = pair.time;
		let packet = pair
			.client_conn_mut(client_ch)
			.forge_packet(now, SpaceId::Data, &[0x01]);
		if arrives {
			pair.server.inbound.push_back((now, None, packet.as_slice().into()));
			pair.server.drive(now, from);
			pair.server.outbound.clear();
		}
	};
	// Sixty ACK ranges the client never lets the server drop
	for _ in 0..60 {
		send(&mut pair, first, true);
		send(&mut pair, first, false);
	}
	// The client moves; each PING from there earns the server three times its size to answer in
	send(&mut pair, moved, true);
	let before = pair.server_conn_mut(server_ch).stats().frame_tx.acks;
	for _ in 0..4 {
		send(&mut pair, moved, false);
		let stats = pair.server_conn_mut(server_ch).stats();
		let (datagrams, acks) = (stats.udp_tx.datagrams, stats.frame_tx.acks);
		send(&mut pair, moved, true);
		let stats = pair.server_conn_mut(server_ch).stats();
		assert!(
			stats.frame_tx.acks - acks >= stats.udp_tx.datagrams - datagrams,
			"{} datagrams, {} ACKs",
			stats.udp_tx.datagrams - datagrams,
			stats.frame_tx.acks - acks
		);
	}
	// And the budgets let ACKs through, trimmed, rather than holding every one back
	let after = pair.server_conn_mut(server_ch).stats().frame_tx.acks;
	assert!(after > before, "no ACK went within the budget");
}

/// [`ack_within_a_small_budget`] on the one-path route
#[test]
fn ack_within_a_small_budget_on_one_path() {
	let _guard = subscribe();
	ack_within_a_small_budget(None);
}

/// [`ack_within_a_small_budget`] on the many-path route
#[test]
fn ack_within_a_small_budget_on_the_many_path_route() {
	let _guard = subscribe();
	ack_within_a_small_budget(ONE);
}

/// The frames besides acknowledgements `frames` counts
pub(super) fn non_ack_frames(frames: &crate::connection::FrameStats) -> u64 {
	frames.ack_frequency
		+ frames.crypto
		+ frames.connection_close
		+ frames.data_blocked
		+ frames.datagram
		+ u64::from(frames.handshake_done)
		+ frames.immediate_ack
		+ frames.max_data
		+ frames.max_stream_data
		+ frames.max_streams_bidi
		+ frames.max_streams_uni
		+ frames.new_connection_id
		+ frames.new_token
		+ frames.path_abandon
		+ frames.path_status
		+ frames.max_path_id
		+ frames.paths_blocked
		+ frames.path_cids_blocked
		+ frames.path_challenge
		+ frames.path_response
		+ frames.ping
		+ frames.reset_stream
		+ frames.retire_connection_id
		+ frames.stream_data_blocked
		+ frames.streams_blocked_bidi
		+ frames.streams_blocked_uni
		+ frames.stop_sending
		+ frames.stream
}

/// Send what the server has now, a datagram at a time, checking that each packet it tracks as
/// ack-eliciting carries a frame besides acknowledgements (RFC 9002 section 7)
fn eliciting_packets_carry_frames(pair: &mut Pair, server_ch: ConnectionHandle) {
	let now = pair.time;
	let mut buf = Vec::new();
	for _ in 0..16 {
		let server = pair.server_conn_mut(server_ch);
		let before = non_ack_frames(&server.stats().frame_tx);
		buf.clear();
		if server.transmit(now, 1, &mut buf).is_none() {
			return;
		}
		let frames = non_ack_frames(&server.stats().frame_tx) - before;
		if server.newest_ack_eliciting(PathId::ZERO) == Some(true) {
			assert!(frames > 0, "a packet of ACKs alone tracked as ack-eliciting");
		}
	}
}

/// Forge a packet of the client's with `frames` and hand it to the server from `from`, unless
/// it is lost, the server sending at once when `drive`, or else only taking it
fn client_forges(
	pair: &mut Pair,
	client_ch: ConnectionHandle,
	frames: &[u8],
	from: SocketAddr,
	arrives: bool,
	drive: bool,
) {
	pair.time = pair.time.saturating_add(Duration::from_micros(200));
	let now = pair.time;
	let packet = pair.client_conn_mut(client_ch).forge_packet(now, SpaceId::Data, frames);
	if !arrives {
		return;
	}
	pair.server.inbound.push_back((now, None, packet.as_slice().into()));
	match drive {
		true => {
			pair.server.drive(now, from);
			pair.server.outbound.clear();
		}
		false => pair.server.receive_only(now, from),
	}
}

/// A challenge answered once a path moved to an address and validated it with a short challenge,
/// one more still to come, gives nothing to send once the path falls back to the address it left,
/// so no packet of ACKs alone goes as ack-eliciting then
fn only_acks_after_falling_back(paths: Option<NonZeroU8>) {
	let (mut pair, config) = pair(paths, paths);
	let (client_ch, server_ch) = pair.connect_with(config);
	pair.drive();
	let first = pair.client.addr;
	let second = SocketAddr::new(Ipv6Addr::LOCALHOST.into(), pair.next_port());
	for _ in 0..40 {
		client_forges(&mut pair, client_ch, &[0x01], first, true, true);
		client_forges(&mut pair, client_ch, &[0x01], first, false, true);
	}
	client_forges(&mut pair, client_ch, &[0x01], second, true, true);
	client_forges(&mut pair, client_ch, &[0x01], second, false, true);
	let challenges = [
		0x1a, 1, 2, 3, 4, 5, 6, 7, 8, 0x1a, 9, 10, 11, 12, 13, 14, 15, 16, 0, 0, 0,
	];
	let before = pair.server_conn_mut(server_ch).stats().frame_tx.path_response;
	client_forges(&mut pair, client_ch, &challenges, second, true, true);
	let answered = pair.server_conn_mut(server_ch).stats().frame_tx.path_response - before;
	assert_eq!(answered, 1, "the reply had room for both");
	// The client answers the server's short challenge: validated, with a full one to come
	let token = pair
		.server_conn_mut(server_ch)
		.path_challenge_token(PathId::ZERO)
		.expect("second challenged");
	let mut response = vec![0x1b];
	response.extend_from_slice(&token.to_be_bytes());
	client_forges(&mut pair, client_ch, &response, second, true, true);
	let next = pair.server_conn_mut(server_ch).path_challenge_token(PathId::ZERO);
	assert!(next.is_some_and(|next| next != token), "validated in full at once");
	// Back to the address it left, past a gap the server acknowledges at once
	client_forges(&mut pair, client_ch, &[0x01], first, false, false);
	client_forges(&mut pair, client_ch, &[0x01], first, true, false);
	eliciting_packets_carry_frames(&mut pair, server_ch);
}

/// A NEW_TOKEN for an address the path left, which the server drops as it writes, leaves a
/// packet it planned to elicit an acknowledgement with ACKs alone, which then carries a PING
#[test]
fn only_acks_beside_a_stale_token() {
	let _guard = subscribe();
	let (mut pair, config) = pair(None, None);
	let (client_ch, server_ch) = pair.connect_with(config);
	pair.drive();
	let first = pair.client.addr;
	let elsewhere = SocketAddr::new(Ipv6Addr::LOCALHOST.into(), pair.next_port());
	pair.server_conn_mut(server_ch).requeue_lost_new_token(elsewhere);
	// Two PINGs past a gap, which the server acknowledges at once
	client_forges(&mut pair, client_ch, &[0x01], first, true, false);
	client_forges(&mut pair, client_ch, &[0x01], first, false, false);
	client_forges(&mut pair, client_ch, &[0x01], first, true, false);
	eliciting_packets_carry_frames(&mut pair, server_ch);
}

/// An address the path moved to with an anti-amplification budget its due ACK fits but its
/// challenge does not leaves no packet of ACKs alone going as ack-eliciting, at any budget
fn only_acks_in_a_tight_budget(paths: Option<NonZeroU8>) {
	for budget in (40..=120).step_by(2) {
		let (mut pair, config) = pair(paths, paths);
		let (client_ch, server_ch) = pair.connect_with(config);
		pair.drive();
		let first = pair.client.addr;
		let moved = SocketAddr::new(Ipv6Addr::LOCALHOST.into(), pair.next_port());
		for _ in 0..26 {
			client_forges(&mut pair, client_ch, &[0x01], first, true, true);
			client_forges(&mut pair, client_ch, &[0x01], first, false, true);
		}
		// The client moves with a padded PING, past a gap
		client_forges(&mut pair, client_ch, &[0x01], moved, false, false);
		let mut ping = vec![0x01];
		ping.extend_from_slice(&[0; 40]);
		client_forges(&mut pair, client_ch, &ping, moved, true, false);
		pair.server_conn_mut(server_ch).set_anti_amplification_budget(budget);
		eliciting_packets_carry_frames(&mut pair, server_ch);
	}
}

/// [`only_acks_after_falling_back`] and [`only_acks_in_a_tight_budget`] on the one-path route
#[test]
fn only_acks_go_as_acks_on_one_path() {
	let _guard = subscribe();
	only_acks_after_falling_back(None);
	only_acks_in_a_tight_budget(None);
}

/// [`only_acks_after_falling_back`] and [`only_acks_in_a_tight_budget`] on the many-path route
#[test]
fn only_acks_go_as_acks_on_the_many_path_route() {
	let _guard = subscribe();
	only_acks_after_falling_back(ONE);
	only_acks_in_a_tight_budget(ONE);
}

/// A path that falls back to the address it left expects the stateless reset from there again,
/// on either route
fn reset_token_after_falling_back(paths: Option<NonZeroU8>) {
	let (mut pair, config) = pair(paths, paths);
	let (client_ch, server_ch) = pair.connect_with(config);
	pair.drive();
	let real = pair.client.addr;
	let spoofed = SocketAddr::new(Ipv6Addr::LOCALHOST.into(), pair.next_port());
	// One packet from elsewhere moves the path there, to a fresh connection ID of the client's
	client_forges(&mut pair, client_ch, &[0x01], spoofed, true, true);
	assert_eq!(pair.server_conn_mut(server_ch).path_remote(PathId::ZERO), Some(spoofed));
	// Nothing answers its challenge, so it falls back to the address it left
	let deadline = pair.time.saturating_add(Duration::from_secs(5));
	while pair.server_conn_mut(server_ch).path_remote(PathId::ZERO) != Some(real) {
		assert!(pair.time < deadline, "never fell back");
		pair.time = pair.server.next_wakeup().unwrap().max(pair.time);
		let now = pair.time;
		pair.server.drive(now, real);
		pair.server.outbound.clear();
	}
	let token = pair.server_conn_mut(server_ch).reset_token(PathId::ZERO).unwrap();
	let mut reset = vec![0x40; 64];
	reset[64 - crate::RESET_TOKEN_SIZE..].copy_from_slice(&token);
	assert!(pair.server.endpoint.is_stateless_reset(real, &reset));
	assert!(!pair.server.endpoint.is_stateless_reset(spoofed, &reset));
}

/// [`reset_token_after_falling_back`] on the one-path route
#[test]
fn reset_token_after_falling_back_on_one_path() {
	let _guard = subscribe();
	reset_token_after_falling_back(None);
}

/// [`reset_token_after_falling_back`] on the many-path route
#[test]
fn reset_token_after_falling_back_on_the_many_path_route() {
	let _guard = subscribe();
	reset_token_after_falling_back(ONE);
}

/// [`off_path_challenges`] on the one-path route
#[test]
fn off_path_challenges_on_one_path() {
	let _guard = subscribe();
	off_path_challenges(None, 1);
}

/// Several PATH_CHALLENGEs in one packet from an address not yet validated earn no more padding
/// than one: the packet counts once toward three times what came from there
#[test]
fn off_path_challenges_packed_in_one_packet() {
	let _guard = subscribe();
	off_path_challenges(None, 10);
	off_path_challenges(ONE, 10);
}

/// [`off_path_challenges`] on the many-path route
#[test]
fn off_path_challenges_on_the_many_path_route() {
	let _guard = subscribe();
	off_path_challenges(ONE, 1);
}

/// A client's Finished coalesced behind its first Initial completes the server's handshake inside
/// the endpoint's first-packet path, which moves the connection there too. TLS cannot send that
/// datagram, but a peer can, and `Plaintext`'s handshake does: the server's flight needs nothing
/// back but the Finished. What the datagram holds behind it, here bytes no packet parses from,
/// goes to whichever route the connection runs, and the datagram counts the same on each.
#[test]
fn promotion_in_the_first_datagram() {
	let _guard = subscribe();
	let mut udp_rx = Vec::new();
	for (paths, many_route) in ROUTES {
		let transport = |mut t: transport::Config| {
			t.max_paths = paths;
			t.many_route = many_route;
			t
		};
		let mut server = crate::fuzz::Plaintext::server();
		server.transport = transport(server.transport);
		let mut client = crate::fuzz::Plaintext::client();
		client.transport = transport(client.transport);
		let mut pair = Pair::new(Default::default(), server);
		pair.begin_connect(client);
		pair.drive_client();
		let (at, ecn, initial) = pair.server.inbound.pop_front().expect("the client's Initial");

		// The Initial's long header names both connection IDs
		let dcid_len = usize::from(initial[5]);
		let dcid = &initial[6..6 + dcid_len];
		let scid_len = usize::from(initial[6 + dcid_len]);
		let scid = &initial[7 + dcid_len..7 + dcid_len + scid_len];
		// A Handshake packet with a one-byte packet number, CRYPTO holding the Finished (an empty
		// message), and the 16-byte tag plaintext keys leave zeroed
		let frames = [0x06, 0x00, 0x01, 0x00];
		let mut finished = vec![0xe0];
		finished.extend_from_slice(&crate::Version::V1.wire().to_be_bytes());
		finished.push(dcid_len as u8);
		finished.extend_from_slice(dcid);
		finished.push(scid_len as u8);
		finished.extend_from_slice(scid);
		finished.write_var((1 + frames.len() + 16) as u64);
		finished.push(0);
		finished.extend_from_slice(&frames);
		finished.extend_from_slice(&[0; 16]);
		let mut datagram = BytesMut::from(&initial[..]);
		datagram.extend_from_slice(&finished);
		datagram.extend_from_slice(&[0; 30]);
		pair.server.inbound.push_front((at, ecn, datagram));
		pair.drive_server();
		let server_ch = pair.server.assert_accept();
		let server = pair.server_conn_mut(server_ch);
		let case = format!("{paths:?} {many_route}");
		assert_eq!(server.error(), None, "{case}");
		assert!(!server.is_handshaking(), "the Finished completed the handshake: {case}");
		assert_eq!(server.is_many(), paths.is_some(), "and moved the connection: {case}");
		assert_eq!(server.max_paths(), paths, "{case}");
		let stats = server.stats().udp_rx;
		udp_rx.push((stats.datagrams, stats.bytes, stats.ios));
	}
	assert!(udp_rx.iter().all(|x| *x == udp_rx[0]), "{udp_rx:?}");
}
