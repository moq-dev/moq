//! Multipath (RFC 10069): negotiating it, opening, validating, and abandoning paths, and a
//! transfer moving to another path when its own goes silent, over seeded links shaped like a
//! bufferbloated bottleneck

use super::*;
use crate::path::{self, Id as PathId, Local, State, Status};

/// The local end the client opens its second path from
const SECOND: Local = Local(1);

/// A bottleneck queueing up to a second of `bytes_per_second`, as a buffer-bloated access link
fn bloated(bytes_per_second: u64) -> Link {
	let mut link = Link::default();
	link.bottleneck = Some(Bottleneck::new(bytes_per_second, bytes_per_second as u32, false));
	link
}

fn with_paths(mut transport: transport::Config, paths: Option<u8>) -> transport::Config {
	transport.max_paths = paths.map(|paths| paths.try_into().unwrap());
	transport
}

/// A pair whose server keeps up to `server` paths, and the client config to dial it keeping up
/// to `client`, each `None` to refuse multipath
fn pair(server: Option<u8>, client: Option<u8>) -> (Pair, client::Config) {
	let mut server_config = server_config();
	server_config.transport = with_paths(server_config.transport, server);
	let pair = Pair::new(Default::default(), server_config);
	let mut client_config = client_config();
	client_config.transport = with_paths(client_config.transport, client);
	(pair, client_config)
}

/// A connected pair that negotiated `paths` paths, with a second network path added for the
/// client to open one on, both 20 ms each way and shaped like `link`
fn connected(paths: u8, link: Link) -> (Pair, ConnectionHandle, ConnectionHandle) {
	let (mut pair, config) = pair(Some(paths), Some(paths));
	pair.latency = Duration::from_millis(20);
	pair.to_server = link.clone();
	pair.to_client = link.clone();
	let (client_ch, server_ch) = pair.connect_with(config);
	let extra = pair.add_path(SECOND);
	pair.extra[extra].to_server = link.clone();
	pair.extra[extra].to_client = link;
	(pair, client_ch, server_ch)
}

/// Open a path from [`SECOND`] to the server with `status`, and wait for both ends to see it live
fn open_second(pair: &mut Pair, client_ch: ConnectionHandle, server_ch: ConnectionHandle, status: Status) -> PathId {
	let open = path::Open {
		local: SECOND,
		remote: pair.server.addr,
		status,
	};
	let now = pair.time;
	let id = pair.client_conn_mut(client_ch).open_path(now, open).unwrap();
	pair.drive();
	assert_eq!(pair.client_conn_mut(client_ch).path_state(id), Some(State::Live));
	assert_eq!(pair.server_conn_mut(server_ch).path_state(id), Some(State::Live));
	id
}

/// Every path event a connection has to report, in order
fn events(conn: &mut Connection) -> Vec<path::Event> {
	std::iter::from_fn(|| match peek(|waiter| conn.poll_path_event(waiter)) {
		Poll::Ready(Ok(event)) => Some(event),
		_ => None,
	})
	.collect()
}

/// Both ends negotiate multipath only when both set a path limit, and the smaller limit holds no
/// sway over the larger: each end enforces its own
#[test]
fn negotiates_only_when_both_ends_opt_in() {
	let _guard = subscribe();
	for (server, client, negotiated) in [
		(Some(3), Some(2), true),
		(Some(1), Some(1), true),
		(None, Some(2), false),
		(Some(2), None, false),
		(None, None, false),
	] {
		let (mut pair, config) = pair(server, client);
		let (client_ch, server_ch) = pair.connect_with(config);
		let client_paths = pair.client_conn_mut(client_ch).max_paths();
		let server_paths = pair.server_conn_mut(server_ch).max_paths();
		match negotiated {
			true => assert_eq!(
				(client_paths, server_paths),
				(client.map(u32::from), server.map(u32::from)),
				"{server:?} {client:?}"
			),
			false => assert_eq!((client_paths, server_paths), (None, None), "{server:?} {client:?}"),
		}
		// Without it nothing multipath crosses the wire
		if !negotiated {
			let stats = pair.client_conn_mut(client_ch).stats();
			assert_eq!(stats.frame_rx.max_path_id + stats.frame_rx.path_status, 0);
			let open = path::Open {
				local: SECOND,
				remote: pair.server.addr,
				status: Status::Available,
			};
			let now = pair.time;
			assert_eq!(
				pair.client_conn_mut(client_ch).open_path(now, open),
				Err(path::OpenError::NotNegotiated)
			);
		}
	}
}

/// A connection takes the many-path route as its handshake completes, and only then: a server's
/// stays on one path through the client's first flight and moves on the client's Finished
#[test]
fn route_changes_at_handshake_completion() {
	let _guard = subscribe();
	let (mut pair, config) = pair(Some(2), Some(2));
	let client_ch = pair.begin_connect(config);
	pair.drive_client();
	pair.drive_server();
	let server_ch = pair.server.assert_accept();
	assert!(
		!pair.server_conn_mut(server_ch).is_many(),
		"on the client's first Initial"
	);
	pair.drive();
	assert!(pair.client_conn_mut(client_ch).is_many());
	assert!(pair.server_conn_mut(server_ch).is_many());

	// One that did not negotiate never moves
	let (mut plain, config) = self::pair(Some(2), None);
	let (client_ch, server_ch) = plain.connect_with(config);
	assert!(!plain.client_conn_mut(client_ch).is_many());
	assert!(!plain.server_conn_mut(server_ch).is_many());
}

/// The client's 1-RTT packets that overtake its Finished wait for the server's route change:
/// they already carry the multipath frames only the many-path route decodes
#[test]
fn one_rtt_ahead_of_the_finished_waits_for_the_route() {
	let _guard = subscribe();
	let (mut pair, config) = pair(Some(2), Some(2));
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

	// The 1-RTT datagrams reach the server first, which buffers them on the one-path route
	pair.client.finish_delay();
	pair.drive_client();
	let rest = pair.server.inbound.split_off(early);
	pair.drive_server();
	let server = pair.server_conn_mut(server_ch);
	assert!(server.is_handshaking());
	assert!(!server.is_many());

	// The Finished moves it, then the buffered packets run, path 1's connection IDs among them
	pair.server.inbound.extend(rest);
	pair.drive();
	let server = pair.server_conn_mut(server_ch);
	assert!(server.is_many());
	assert!(server.error().is_none());
	assert!(
		server.reset_token(PathId(1)).is_some(),
		"path 1's CID from the buffered packets"
	);
	assert_eq!(pair.client_conn_mut(client_ch).stats().path.lost_packets, 0);
	let mut recv = pair.server_recv(server_ch, s);
	let mut chunks = recv.read().unwrap();
	assert_matches!(chunks.next(usize::MAX), Ok(Some(chunk)) if chunk.bytes == MSG);
	chunks.finalize();
}

/// A close queued while the Finished is outstanding ends the connection whichever end queued it:
/// the client's rides after its Finished, which still moves the server; the server's comes before
/// it, and a closed connection has no route to take
#[test]
fn close_queued_while_the_finished_is_outstanding() {
	let _guard = subscribe();
	const REASON: &str = "bye";

	let (mut pair, config) = pair(Some(2), Some(2));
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

	let (mut second, config) = self::pair(Some(2), Some(2));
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
	let (mut pair, config) = pair(Some(2), Some(2));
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
	let mut chunks = recv.read().unwrap();
	assert_matches!(chunks.next(usize::MAX), Ok(Some(chunk)) if &chunk.bytes[..] == b"after retry");
	chunks.finalize();
}

/// Each path ID either end may open gets one connection ID of this end's, which RFC 10069
/// section 3.2.1 asks, and a path gets the rest the peer allows once it opens
#[test]
fn one_connection_id_per_unopened_path() {
	let _guard = subscribe();
	let (mut plain, config) = pair(None, None);
	plain.connect_with(config);
	let one_path = plain.server.known_cids();

	let (mut pair, client_ch, server_ch) = connected(4, Link::default());
	assert_eq!(pair.server.known_cids(), one_path + 3, "one each for paths 1 to 3");
	open_second(&mut pair, client_ch, server_ch, Status::Available);
	let limit = pair.server_conn_mut(server_ch).peer_params_cids_limit();
	assert_eq!(pair.server.known_cids(), one_path + 3 + (limit - 1) as usize);
}

/// Every datagram a negotiated connection's handshake and first transfer send, on plaintext
/// crypto from a fixed seed, with each connection built on the many-path route or moving there
fn route_trace(many_route: bool) -> Vec<Bytes> {
	crate::entropy::reseed(5);
	let transport = |base: transport::Config| transport::Config {
		max_paths: Some(4.try_into().unwrap()),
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

/// A second path opens, validates at both ends, and both report it; only the client opens paths
#[test]
fn second_path_opens_and_validates() {
	let _guard = subscribe();
	let (mut pair, client_ch, server_ch) = connected(2, Link::default());
	assert_eq!(events(pair.client_conn_mut(client_ch)), []);

	let open = path::Open {
		local: SECOND,
		remote: pair.client.addr,
		status: Status::Available,
	};
	let now = pair.time;
	assert_eq!(
		pair.server_conn_mut(server_ch).open_path(now, open),
		Err(path::OpenError::NotClient)
	);

	let id = open_second(&mut pair, client_ch, server_ch, Status::Available);
	assert_eq!(id, PathId(1));
	for conn in [&mut pair.client, &mut pair.server].map(|end| end.connections.values_mut().next().unwrap()) {
		let events = events(conn);
		assert_eq!(
			events.last(),
			Some(&path::Event { id, state: State::Live }),
			"{events:?}"
		);
		assert_eq!(conn.paths().collect::<Vec<_>>(), [PathId::ZERO, id]);
		assert!(conn.path_stats(id).unwrap().sent_packets > 0);
	}
	// The limit of two is reached
	let open = path::Open {
		local: Local(2),
		remote: pair.server.addr,
		status: Status::Available,
	};
	let now = pair.time;
	assert_eq!(
		pair.client_conn_mut(client_ch).open_path(now, open),
		Err(path::OpenError::Limit)
	);
}

/// Steps the pair until the server has read `len` bytes of the client's stream `s`, cutting path
/// 0 both ways once `cut` passes, and returns when the last byte arrived and the longest time
/// between arrivals after the cut
fn transfer(
	pair: &mut Pair,
	client_ch: ConnectionHandle,
	server_ch: ConnectionHandle,
	len: usize,
	cut: Option<Instant>,
) -> (Instant, Duration) {
	let s = pair
		.client_streams(client_ch)
		.open(Dir::Uni, Default::default())
		.unwrap();
	let data = vec![0xab; len];
	let mut written = 0;
	let mut read = 0;
	let mut last = pair.time;
	let mut gap = Duration::ZERO;
	let deadline = pair.time.saturating_add(Duration::from_secs(120));
	while read < len {
		assert!(pair.time < deadline, "transfer stalled at {read} of {len} bytes");
		if cut.is_some_and(|cut| pair.time >= cut) && pair.to_server.loss != 1.0 {
			info!("cutting path 0");
			pair.to_server.loss = 1.0;
			pair.to_client.loss = 1.0;
		}
		if written < len {
			if let Poll::Ready(Ok(n)) = pair.client_send(client_ch, s).try_write(&mut &data[written..]) {
				written += n;
			}
			if written == len {
				pair.client_send(client_ch, s).finish().unwrap();
			}
		}
		if !pair.step() {
			// Idle, as when the window is full and nothing is in flight: let time pass
			pair.time = pair.time.saturating_add(Duration::from_millis(1));
		}
		let _ = pair.server_streams(server_ch).accept(Dir::Uni);
		let mut recv = pair.server_recv(server_ch, s);
		let Ok(mut chunks) = recv.read() else { continue };
		let mut got = 0;
		while let Poll::Ready(Ok(Some(chunk))) = chunks.try_next(usize::MAX) {
			assert!(chunk.bytes.iter().all(|&b| b == 0xab));
			got += chunk.bytes.len();
		}
		chunks.finalize();
		if got > 0 {
			read += got;
			if cut.is_some_and(|cut| last >= cut) || cut.is_some_and(|cut| pair.time >= cut) {
				gap = gap.max(pair.time - last.max(cut.unwrap()));
			}
			last = pair.time;
		}
	}
	(last, gap)
}

/// A transfer survives a silent cut of the path carrying it, moving to the second path within a
/// few probe timeouts, with no new handshake
#[test]
fn silent_cut_moves_the_transfer() {
	let _guard = subscribe();
	let (mut pair, client_ch, server_ch) = connected(2, bloated(250_000));
	let id = open_second(&mut pair, client_ch, server_ch, Status::Available);
	let cut = pair.time.saturating_add(Duration::from_millis(500));
	let (_, gap) = transfer(&mut pair, client_ch, server_ch, 1_000_000, Some(cut));
	let client = pair.client_conn_mut(client_ch);
	assert!(!client.is_closed());
	// Path 0 answers no probe, so it is no longer the one carrying data
	let pto = client.path_stats(id).unwrap().rtt * 3;
	assert!(gap < 8 * pto, "{gap:?} without data, {pto:?} PTO");
	assert!(client.path_stats(id).unwrap().sent_packets > 100);
	// One handshake, on path 0
	assert_eq!(client.stats().frame_rx.handshake_done, 1);
}

/// A backup path carries next to nothing while an available path answers, and takes the
/// transfer over once that path goes silent
#[test]
fn backup_path_stays_idle_while_available_lives() {
	let _guard = subscribe();
	let (mut pair, client_ch, server_ch) = connected(2, bloated(250_000));
	let id = open_second(&mut pair, client_ch, server_ch, Status::Backup);
	// The server learned the status, so neither end sends data on it
	let before = pair.server_conn_mut(server_ch).path_stats(id).unwrap().sent_packets;
	let client_before = pair.client_conn_mut(client_ch).path_stats(id).unwrap().sent_packets;
	transfer(&mut pair, client_ch, server_ch, 500_000, None);
	let client_after = pair.client_conn_mut(client_ch).path_stats(id).unwrap().sent_packets;
	let after = pair.server_conn_mut(server_ch).path_stats(id).unwrap().sent_packets;
	assert!(client_after - client_before < 10, "{client_before} -> {client_after}");
	assert!(after - before < 10, "{before} -> {after}");

	// Once path 0 goes silent, the backup carries the transfer
	let cut = pair.time;
	transfer(&mut pair, client_ch, server_ch, 200_000, Some(cut));
	assert!(pair.client_conn_mut(client_ch).path_stats(id).unwrap().sent_packets > client_after + 100);
}

/// A backup path that sat idle for several idle timeouts, as one would past a NAT binding's
/// lifetime, stays open on its own keep-alive PINGs, and takes the transfer over once path 0 goes
/// silent
#[test]
fn idle_backup_kept_alive_takes_over() {
	let _guard = subscribe();
	let (mut pair, config) = pair(Some(2), Some(2));
	pair.latency = Duration::from_millis(20);
	let mut config = config;
	let idle = Duration::from_secs(5);
	config.transport.idle_timeout = Some(idle);
	let (client_ch, server_ch) = pair.connect_with(config);
	pair.add_path(SECOND);
	let id = open_second(&mut pair, client_ch, server_ch, Status::Backup);
	let pings = pair.client_conn_mut(client_ch).path_stats(id).unwrap().sent_packets;
	let start = pair.time;
	while pair.time < start.saturating_add(3 * idle) {
		pair.drive_bounded();
		pair.time = pair.time.saturating_add(Duration::from_millis(100));
	}
	assert_eq!(pair.client_conn_mut(client_ch).path_state(id), Some(State::Live));
	assert_eq!(pair.server_conn_mut(server_ch).path_state(id), Some(State::Live));
	// Under a third of the idle timeout apart, so a lost PING is repeated before the path idles
	let sent = pair.client_conn_mut(client_ch).path_stats(id).unwrap().sent_packets - pings;
	assert!(sent >= 9, "{sent} PINGs in {:?}", 3 * idle);

	let cut = pair.time;
	let (_, gap) = transfer(&mut pair, client_ch, server_ch, 200_000, Some(cut));
	let client = pair.client_conn_mut(client_ch);
	assert!(!client.is_closed());
	let pto = client.path_stats(id).unwrap().rtt * 3;
	assert!(gap < 8 * pto, "{gap:?} without data, {pto:?} PTO");
}

/// An abandoned path is freed a few probe timeouts later, with its connection IDs, and frees a
/// path ID for the next path
#[test]
fn abandoned_path_is_freed() {
	let _guard = subscribe();
	let (mut pair, client_ch, server_ch) = connected(2, Link::default());
	let id = open_second(&mut pair, client_ch, server_ch, Status::Available);
	let cids = pair.server.known_cids();
	events(pair.client_conn_mut(client_ch));
	events(pair.server_conn_mut(server_ch));

	let now = pair.time;
	assert_eq!(
		pair.client_conn_mut(client_ch).abandon_path(now, PathId::ZERO),
		Ok(()),
		"either path may go"
	);
	assert_eq!(
		pair.client_conn_mut(client_ch).abandon_path(now, id),
		Err(path::AbandonError::Last)
	);
	pair.drive();
	for conn in [&mut pair.client, &mut pair.server].map(|end| end.connections.values_mut().next().unwrap()) {
		assert_eq!(conn.path_state(PathId::ZERO), None, "freed");
		assert_eq!(conn.paths().collect::<Vec<_>>(), [id]);
		let events = events(conn);
		assert!(
			events.contains(&path::Event {
				id: PathId::ZERO,
				state: State::Abandoned(path::Reason::Local),
			}) || events.contains(&path::Event {
				id: PathId::ZERO,
				state: State::Abandoned(path::Reason::Remote(VarInt::from(
					TransportErrorCode::APPLICATION_ABANDON_PATH
				))),
			}),
			"{events:?}"
		);
	}
	// The server routes no CID of path 0 any longer, but has issued some for path 2
	assert!(
		pair.server.known_cids() <= cids,
		"{} > {cids}",
		pair.server.known_cids()
	);

	// Path 0's ID is spent, so the next path takes ID 2, which the freed path made room for
	let open = path::Open {
		local: Local(2),
		remote: pair.server.addr,
		status: Status::Available,
	};
	pair.add_path(Local(2));
	let now = pair.time;
	assert_eq!(pair.client_conn_mut(client_ch).open_path(now, open), Ok(PathId(2)));
	pair.drive();
	assert_eq!(pair.server_conn_mut(server_ch).path_state(PathId(2)), Some(State::Live));
	assert!(!pair.client_conn_mut(client_ch).is_closed());
}

/// A datagram the endpoint routed to path 0 before it heard that the connection freed the path,
/// as a driver delivers one already in hand, is dropped
#[test]
fn late_datagram_on_freed_path_zero_is_dropped() {
	use crate::{
		packet::{FixedLengthConnectionIdParser, PartialDecode},
		shared::{ConnectionEventInner, DatagramConnectionEvent},
	};
	let _guard = subscribe();
	let (mut pair, client_ch, server_ch) = connected(2, Link::default());
	let id = open_second(&mut pair, client_ch, server_ch, Status::Available);
	let now = pair.time;
	// A PING
	let late = pair
		.client_conn_mut(client_ch)
		.forge_packet(now, SpaceId::Data, &[0x01]);
	pair.client_conn_mut(client_ch).abandon_path(now, PathId::ZERO).unwrap();
	pair.drive();
	assert_eq!(pair.server_conn_mut(server_ch).paths().collect::<Vec<_>>(), [id]);

	let (first_decode, remaining) = PartialDecode::new(
		late.as_slice().into(),
		&FixedLengthConnectionIdParser::new(RandomConnectionIdGenerator::default().cid_len()),
		true,
	)
	.unwrap();
	let event = ConnectionEvent(ConnectionEventInner::Datagram(DatagramConnectionEvent {
		now: pair.time,
		arrival: None,
		remote: pair.client.addr,
		ecn: None,
		first_decode,
		remaining,
	}));
	let server = pair.server_conn_mut(server_ch);
	server.handle_event(event);
	assert!(!server.is_closed());
	assert_eq!(server.paths().collect::<Vec<_>>(), [id]);
}

/// A path ID whose connection IDs from the peer arrive before the peer lets this end use it, as
/// when its PATH_NEW_CONNECTION_ID overtakes its MAX_PATH_ID, still gets this end's once it may
#[test]
fn peer_cids_first_still_get_ours() {
	let _guard = subscribe();
	// The server allows path IDs up to 2 and the client up to 1, so the server issues none for 2
	let (mut pair, config) = pair(Some(3), Some(2));
	let (client_ch, server_ch) = pair.connect_with(config);
	let before = pair.server.known_cids();
	let mut frames = Vec::new();
	frame::NewConnectionId {
		path: Some(VarInt(2)),
		sequence: 0,
		retire_prior_to: 0,
		id: ConnectionId::new(&[0xab; 8]),
		reset_token: [0xcd; RESET_TOKEN_SIZE].into(),
	}
	.encode(&mut frames);
	frame::encode_path_limit(frame::FrameType::MAX_PATH_ID, VarInt(2), &mut frames);
	let now = pair.time;
	let packet = pair
		.client_conn_mut(client_ch)
		.forge_packet(now, SpaceId::Data, &frames);
	pair.server.inbound.push_back((now, None, packet.as_slice().into()));
	// The server alone: the client never really raised its limit
	pair.drive_server();
	assert!(!pair.server_conn_mut(server_ch).is_closed());
	assert!(pair.server.known_cids() > before, "no CIDs issued for path 2");
}

/// A peer that gives up path IDs before using them gets each back only once it hears this end's
/// reply, so it cannot spend them, and this end's work for each, faster than its round trips
#[test]
fn unused_path_ids_return_once_the_reply_is_heard() {
	let _guard = subscribe();
	let abandon = |path| {
		let mut frame = Vec::new();
		frame::PathAbandon {
			path: VarInt(path),
			error_code: VarInt(0),
		}
		.encode(&mut frame);
		frame
	};
	let deliver = |pair: &mut Pair, client_ch, frames: &[u8]| {
		let now = pair.time;
		let packet = pair.client_conn_mut(client_ch).forge_packet(now, SpaceId::Data, frames);
		pair.server.inbound.push_back((now, None, packet.as_slice().into()));
	};

	// Path 1, unused, given up and answered, returns its credit as path 2
	let (mut pair, client_ch, server_ch) = connected(2, Link::default());
	deliver(&mut pair, client_ch, &abandon(1));
	pair.drive();
	deliver(&mut pair, client_ch, &abandon(2));
	pair.drive();
	assert!(!pair.server_conn_mut(server_ch).is_closed());

	// Giving up path 2 before the reply about path 1 is heard spends past the limit
	let (mut pair, client_ch, server_ch) = connected(2, Link::default());
	deliver(&mut pair, client_ch, &[abandon(1), abandon(2)].concat());
	pair.drive_server();
	assert_matches!(
		pair.server_conn_mut(server_ch).error(),
		Some(ConnectionError::TransportError(TransportError {
			code: TransportErrorCode::PROTOCOL_VIOLATION,
			..
		}))
	);
}

/// Without multipath, a path's status has no peer to hear it
#[test]
fn path_status_needs_multipath() {
	let _guard = subscribe();
	let (mut pair, config) = pair(None, None);
	let (client_ch, _) = pair.connect_with(config);
	assert_eq!(
		pair.client_conn_mut(client_ch)
			.set_path_status(PathId::ZERO, Status::Backup),
		Err(path::StatusError::NotNegotiated)
	);
}

/// Data lost on a path the data left while it still answered goes out again once that path
/// stops answering, rather than waiting for it to idle out
#[test]
fn data_left_on_a_path_that_then_dies_is_resent() {
	let _guard = subscribe();
	let (mut pair, client_ch, server_ch) = connected(2, bloated(250_000));
	// The second path waits as a backup, so path 0 carries the data
	let id = open_second(&mut pair, client_ch, server_ch, Status::Backup);
	let len = 300_000;
	let data = vec![0xab; len];
	let s = pair
		.client_streams(client_ch)
		.open(Dir::Uni, Default::default())
		.unwrap();
	let (mut written, mut read) = (0, 0);
	let (mut cut, mut swapped) = (None, None);
	let deadline = pair.time.saturating_add(Duration::from_secs(20));
	while read < len {
		assert!(pair.time < deadline, "transfer stalled at {read} of {len} bytes");
		if cut.is_none() && read > 50_000 {
			// Path 0 dies, and what it sends from now on is lost
			info!("cutting path 0");
			pair.to_server.loss = 1.0;
			pair.to_client.loss = 1.0;
			cut = Some(pair.time);
		}
		if swapped.is_none()
			&& cut.is_some_and(|cut: Instant| pair.time >= cut.saturating_add(Duration::from_millis(20)))
		{
			// Before its first probe timeout the paths swap roles, so the data moves off path 0
			// while it still answers, leaving what it lost unacknowledged
			info!("swapping the paths");
			let client = pair.client_conn_mut(client_ch);
			assert!(client.path_stats(PathId::ZERO).unwrap().sent_packets > 50);
			client.set_path_status(id, Status::Available).unwrap();
			client.set_path_status(PathId::ZERO, Status::Backup).unwrap();
			swapped = Some(pair.time);
		}
		if written < len {
			if let Poll::Ready(Ok(n)) = pair.client_send(client_ch, s).try_write(&mut &data[written..]) {
				written += n;
			}
			if written == len {
				pair.client_send(client_ch, s).finish().unwrap();
			}
		}
		if !pair.step() {
			pair.time = pair.time.saturating_add(Duration::from_millis(1));
		}
		let _ = pair.server_streams(server_ch).accept(Dir::Uni);
		let mut recv = pair.server_recv(server_ch, s);
		let Ok(mut chunks) = recv.read() else { continue };
		while let Poll::Ready(Ok(Some(chunk))) = chunks.try_next(usize::MAX) {
			read += chunk.bytes.len();
		}
		chunks.finalize();
	}
	// Well inside the 30-second idle timeout that would otherwise abandon path 0 and resend
	let took = pair.time - swapped.unwrap();
	assert!(took < Duration::from_secs(5), "finished {took:?} after the swap");
}

/// A peer naming a path past the limit this end set is refused
#[test]
fn refuses_a_path_past_the_limit() {
	let _guard = subscribe();
	let (mut pair, client_ch, server_ch) = connected(2, Link::default());
	let mut frame = Vec::new();
	frame::PathAbandon {
		path: VarInt(2),
		error_code: VarInt(0),
	}
	.encode(&mut frame);
	let now = pair.time;
	let packet = pair.client_conn_mut(client_ch).forge_packet(now, SpaceId::Data, &frame);
	pair.server.inbound.push_back((now, None, packet.as_slice().into()));
	pair.drive();
	assert_matches!(
		pair.server_conn_mut(server_ch).error(),
		Some(ConnectionError::TransportError(TransportError {
			code: TransportErrorCode::PROTOCOL_VIOLATION,
			..
		}))
	);
}

/// The client issues its second path's CIDs, with their reset tokens, before that path opens:
/// once it does, the server expects a stateless reset on it from the client's second address,
/// not the first path's
#[test]
fn reset_token_follows_its_path() {
	let _guard = subscribe();
	let (mut pair, client_ch, server_ch) = connected(2, Link::default());
	let id = open_second(&mut pair, client_ch, server_ch, Status::Available);
	let token = pair.server_conn_mut(server_ch).reset_token(id).unwrap();
	let mut reset = vec![0x40; 64];
	reset[64 - RESET_TOKEN_SIZE..].copy_from_slice(&token);
	let second = pair.extra[0].addr;
	assert!(pair.server.endpoint.is_stateless_reset(second, &reset));
	assert!(!pair.server.endpoint.is_stateless_reset(pair.client.addr, &reset));
}

/// A multipath frame is an unknown frame type to a connection that did not negotiate multipath
#[test]
fn refuses_multipath_frames_without_multipath() {
	let _guard = subscribe();
	let (mut pair, config) = pair(None, Some(2));
	let (client_ch, server_ch) = pair.connect_with(config);
	let mut frame = Vec::new();
	frame::encode_path_limit(frame::FrameType::MAX_PATH_ID, VarInt(4), &mut frame);
	let now = pair.time;
	let packet = pair.client_conn_mut(client_ch).forge_packet(now, SpaceId::Data, &frame);
	pair.server.inbound.push_back((now, None, packet.as_slice().into()));
	pair.drive();
	assert_matches!(
		pair.server_conn_mut(server_ch).error(),
		Some(ConnectionError::TransportError(TransportError {
			code: TransportErrorCode::FRAME_ENCODING_ERROR,
			..
		}))
	);
}

/// The server, sending, moves its data to the second path once path 0 goes silent too
#[test]
fn server_moves_its_data_on_a_silent_cut() {
	let _guard = subscribe();
	let (mut pair, client_ch, server_ch) = connected(2, bloated(250_000));
	let id = open_second(&mut pair, client_ch, server_ch, Status::Available);
	let s = pair
		.server_streams(server_ch)
		.open(Dir::Uni, Default::default())
		.unwrap();
	let data = vec![0xcd; 600_000];
	let mut written = 0;
	let mut read = 0;
	let cut = pair.time.saturating_add(Duration::from_millis(400));
	let deadline = pair.time.saturating_add(Duration::from_secs(60));
	while read < data.len() {
		assert!(pair.time < deadline, "stalled at {read} bytes");
		if pair.time >= cut {
			pair.to_server.loss = 1.0;
			pair.to_client.loss = 1.0;
		}
		if written < data.len()
			&& let Poll::Ready(Ok(n)) = pair.server_send(server_ch, s).try_write(&mut &data[written..])
		{
			written += n;
		}
		if !pair.step() {
			pair.time = pair.time.saturating_add(Duration::from_millis(1));
		}
		let _ = pair.client_streams(client_ch).accept(Dir::Uni);
		let mut recv = pair.client_recv(client_ch, s);
		let Ok(mut chunks) = recv.read() else { continue };
		while let Poll::Ready(Ok(Some(chunk))) = chunks.try_next(usize::MAX) {
			read += chunk.bytes.len();
		}
		chunks.finalize();
	}
	assert!(pair.server_conn_mut(server_ch).path_stats(id).unwrap().sent_packets > 100);
}

/// A path that goes silent while another carries the connection is abandoned after its own idle
/// timeout, at both ends, and the connection carries on
#[test]
fn silent_path_idles_out() {
	let _guard = subscribe();
	let (mut pair, config) = pair(Some(2), Some(2));
	pair.latency = Duration::from_millis(20);
	let mut config = config;
	config.transport.idle_timeout = Some(Duration::from_secs(5));
	let (client_ch, server_ch) = pair.connect_with(config);
	pair.add_path(SECOND);
	let id = open_second(&mut pair, client_ch, server_ch, Status::Backup);
	pair.extra[0].to_server.loss = 1.0;
	pair.extra[0].to_client.loss = 1.0;
	let start = pair.time;
	// Keep path 0 busy enough that the connection itself never idles
	while pair.time < start.saturating_add(Duration::from_secs(15)) {
		pair.client_conn_mut(client_ch).ping();
		pair.drive_bounded();
		pair.time = pair.time.saturating_add(Duration::from_millis(500));
	}
	assert_eq!(pair.client_conn_mut(client_ch).path_state(id), None);
	assert_eq!(pair.server_conn_mut(server_ch).path_state(id), None);
	assert!(!pair.client_conn_mut(client_ch).is_closed());
	assert!(!pair.server_conn_mut(server_ch).is_closed());
}

/// A pair whose ends both keep up to `paths` paths and retire each connection ID they issue after
/// `lifetime`, and the client config to dial it
fn rotating(paths: u8, lifetime: Duration) -> (Pair, client::Config) {
	let generator: crate::endpoint::CidGenerator =
		Arc::new(move || Box::new(*RandomConnectionIdGenerator::new(8).set_lifetime(lifetime)));
	let endpoint = endpoint::Config {
		cid_generator: Some(generator),
		..endpoint::Config::default()
	};
	let mut server_config = server_config();
	server_config.transport = with_paths(server_config.transport, Some(paths));
	let pair = Pair::new(endpoint, server_config);
	let mut client_config = client_config();
	client_config.transport = with_paths(client_config.transport, Some(paths));
	(pair, client_config)
}

/// Keep the client pinging on whatever path carries its data every 100 ms for `span`, stepping
/// both ends through their timers but never past its end
fn keep_busy(pair: &mut Pair, client_ch: ConnectionHandle, span: Duration) {
	let end = pair.time.saturating_add(span);
	let mut ping = pair.time;
	loop {
		if pair.time >= ping {
			pair.client_conn_mut(client_ch).ping();
			ping = pair.time.saturating_add(Duration::from_millis(100));
		}
		pair.drive_client();
		pair.drive_server();
		if pair.time >= end {
			return;
		}
		let next = min_opt(pair.client.next_wakeup(), pair.server.next_wakeup()).map_or(ping, |next| next.min(ping));
		pair.time = next.max(pair.time.saturating_add(Duration::from_micros(1))).min(end);
	}
}

/// An unopened path's connection ID that its lifetime retires is replaced one for one, so the path
/// still holds one when it opens and gets no more than the peer's limit then
#[test]
fn rotated_cids_then_open_path() {
	let _guard = subscribe();
	const LIFETIME: Duration = Duration::from_secs(2);
	let (mut pair, config) = rotating(2, LIFETIME);
	pair.latency = Duration::from_millis(20);
	let (client_ch, server_ch) = pair.connect_with(config);
	pair.add_path(SECOND);
	keep_busy(&mut pair, client_ch, 3 * LIFETIME);
	for conn in [&mut pair.client, &mut pair.server].map(|end| end.connections.values_mut().next().unwrap()) {
		assert_eq!(conn.local_cids(PathId(1)), Some(1), "one per unopened path");
	}
	let id = open_second(&mut pair, client_ch, server_ch, Status::Available);
	keep_busy(&mut pair, client_ch, LIFETIME);
	for conn in [&mut pair.client, &mut pair.server].map(|end| end.connections.values_mut().next().unwrap()) {
		assert!(!conn.is_closed(), "{:?}", conn.error());
		let limit = conn.peer_params_cids_limit();
		assert!(conn.local_cids(id).unwrap() <= limit);
	}
}

/// Rotating the connection IDs of every path ID at once queues a retirement for each, which a high
/// path limit allows
#[test]
fn retirement_burst_across_many_path_ids() {
	let _guard = subscribe();
	const LIFETIME: Duration = Duration::from_secs(2);
	let (mut pair, config) = rotating(64, LIFETIME);
	pair.latency = Duration::from_millis(20);
	let (client_ch, server_ch) = pair.connect_with(config);
	keep_busy(&mut pair, client_ch, 3 * LIFETIME);
	assert!(
		!pair.server_conn_mut(server_ch).is_closed(),
		"{:?}",
		pair.server_conn_mut(server_ch).error()
	);
	assert!(!pair.client_conn_mut(client_ch).is_closed());
}

/// A server that keeps several paths sends a client using zero-length connection IDs no path limit,
/// which RFC 10069 section 2.1 has that client refuse
#[test]
fn zero_length_cid_client_hears_no_path_limit() {
	let _guard = subscribe();
	let mut server_config = server_config();
	server_config.transport = with_paths(server_config.transport, Some(2));
	let server = Endpoint::new(
		endpoint::Config {
			server: Some(server_config),
			..endpoint::Config::default()
		},
		true,
	)
	.unwrap();
	let generator: crate::endpoint::CidGenerator = Arc::new(|| Box::new(RandomConnectionIdGenerator::new(0)));
	let client = Endpoint::new(
		endpoint::Config {
			cid_generator: Some(generator),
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

/// A path whose idle timeout runs out while the only other path still validates is abandoned once
/// that one validates, rather than kept open for good
#[test]
fn idle_path_waits_for_a_validating_one() {
	let _guard = subscribe();
	let (mut pair, config) = pair(Some(2), Some(2));
	pair.latency = Duration::from_millis(20);
	let mut config = config;
	config.transport.idle_timeout = Some(Duration::from_secs(5));
	let (client_ch, server_ch) = pair.connect_with(config);
	let extra = pair.add_path(SECOND);
	let start = pair.time;
	// Path 0 stops reaching the server, and the server's packets on the new path are lost until it
	// validates there
	pair.to_server.loss = 1.0;
	pair.extra[extra].to_client.loss = 1.0;
	keep_busy(&mut pair, client_ch, Duration::from_millis(4500));
	let open = path::Open {
		local: SECOND,
		remote: pair.server.addr,
		status: Status::Available,
	};
	let now = pair.time;
	let id = pair.client_conn_mut(client_ch).open_path(now, open).unwrap();
	// The server's path 0 runs out its idle timeout, 5 s after it last heard, while path 1 validates
	let span = start.saturating_add(Duration::from_millis(5200)) - pair.time;
	keep_busy(&mut pair, client_ch, span);
	let server = pair.server_conn_mut(server_ch);
	assert_eq!(server.path_state(id), Some(State::Validating));
	assert_eq!(server.path_state(PathId::ZERO), Some(State::Live));
	pair.extra[extra].to_client.loss = 0.0;
	keep_busy(&mut pair, client_ch, Duration::from_secs(3));
	let server = pair.server_conn_mut(server_ch);
	assert!(!server.is_closed(), "{:?}", server.error());
	assert_eq!(server.path_state(id), Some(State::Live));
	assert_ne!(
		server.path_state(PathId::ZERO),
		Some(State::Live),
		"the silent path is abandoned"
	);
}

/// A path the client opens as soon as the server raises its path limit, before the server's
/// connection ID for it arrives, asks for one only if the ID still has not arrived when it next
/// sends: one that arrives first leaves it nothing to send for it
#[test]
fn open_path_before_its_connection_id() {
	let _guard = subscribe();
	let (mut pair, client_ch, server_ch) = connected(2, Link::default());
	open_second(&mut pair, client_ch, server_ch, Status::Available);
	pair.add_path(Local(2));
	let now = pair.time;
	pair.client_conn_mut(client_ch).abandon_path(now, PathId::ZERO).unwrap();
	// Freeing path 0 lets either end use path ID 2; the server's MAX_PATH_ID can reach the client
	// before the server, which issues its IDs for path 2 once it hears the client's, sends them
	loop {
		let conn = pair.client_conn_mut(client_ch);
		if conn.remote_max_path_id() >= Some(PathId(2)) && conn.path_state(PathId::ZERO).is_none() {
			break;
		}
		assert!(pair.step(), "path ID 2 never opened up");
	}
	let open = path::Open {
		local: Local(2),
		remote: pair.server.addr,
		status: Status::Available,
	};
	let now = pair.time;
	let conn = pair.client_conn_mut(client_ch);
	assert!(!conn.has_remote_cid(PathId(2)), "the IDs arrived with the limit");
	assert_eq!(conn.open_path(now, open), Ok(PathId(2)));
	// The IDs arrive before the client sends again, as when its driver reads before it writes
	let server_addr = pair.server.addr;
	for _ in 0..100 {
		if pair.client_conn_mut(client_ch).has_remote_cid(PathId(2)) {
			break;
		}
		match pair.client.inbound.front() {
			Some(&(at, ..)) => pair.time = pair.time.max(at),
			None => {
				pair.time = pair.server.next_wakeup().expect("the server sends its IDs");
				pair.drive_server();
				continue;
			}
		}
		let now = pair.time;
		pair.client.receive_only(now, server_addr);
	}
	assert!(pair.client_conn_mut(client_ch).has_remote_cid(PathId(2)));
	assert!(
		!pair.client_conn_mut(client_ch).path_frames_pending(),
		"nothing left to ask for"
	);
	pair.drive();
	assert_eq!(pair.client_conn_mut(client_ch).path_state(PathId(2)), Some(State::Live));
	assert_eq!(pair.server_conn_mut(server_ch).path_state(PathId(2)), Some(State::Live));
}

/// A lost PATH_STATUS of a path abandoned since is dropped, not sent: the connection builds no
/// packet for it
#[test]
fn lost_frames_of_an_abandoned_path_send_nothing() {
	let _guard = subscribe();
	let (mut pair, client_ch, server_ch) = connected(2, Link::default());
	let id = open_second(&mut pair, client_ch, server_ch, Status::Available);
	let now = pair.time;
	pair.client_conn_mut(client_ch).abandon_path(now, id).unwrap();
	pair.drive();
	let now = pair.time;
	let conn = pair.client_conn_mut(client_ch);
	conn.requeue_lost_status(id);
	assert!(!conn.path_frames_pending());
	let mut buf = Vec::new();
	assert!(
		conn.transmit(now, 1, &mut buf).is_none(),
		"a packet with nothing to send"
	);
}

/// Once the connection is closed, its paths change no more
#[test]
fn path_changes_after_close_are_refused() {
	let _guard = subscribe();
	let (mut pair, client_ch, server_ch) = connected(2, Link::default());
	let id = open_second(&mut pair, client_ch, server_ch, Status::Available);
	let now = pair.time;
	let conn = pair.client_conn_mut(client_ch);
	conn.close(now, VarInt(0), String::new());
	assert_eq!(conn.abandon_path(now, id), Err(path::AbandonError::Closed));
	assert_eq!(conn.set_path_status(id, Status::Backup), Err(path::StatusError::Closed));
	pair.drive();
	let now = pair.time;
	let conn = pair.client_conn_mut(client_ch);
	assert_eq!(conn.poll_timeout(), None, "drained");
	assert_eq!(conn.abandon_path(now, id), Err(path::AbandonError::Closed));
	assert_eq!(conn.poll_timeout(), None, "no path timer starts again");
}

/// Each end's path 0 drops the handshake's packet number spaces once the handshake is confirmed,
/// including a server's, which discarded them before it changed routes
#[test]
fn route_change_keeps_no_discarded_handshake_spaces() {
	let _guard = subscribe();
	let (mut pair, client_ch, server_ch) = connected(2, Link::default());
	assert!(!pair.server_conn_mut(server_ch).holds_handshake_spaces());
	assert!(!pair.client_conn_mut(client_ch).holds_handshake_spaces());
}

/// The datagram that completes the handshake counts its bytes once when packets follow the one
/// that changes routes, as a peer that coalesces an Initial, its Finished, and 1-RTT data sends
#[test]
fn route_change_counts_its_datagram_once() {
	let _guard = subscribe();
	let (mut pair, config) = pair(Some(2), Some(2));
	let server_addr = pair.server.addr;
	let client_ch = pair.begin_connect(config);
	pair.drive_client();
	pair.drive_server();
	// The client takes the server's flight without answering yet, so it still holds its Initial
	// keys, then sends its Finished
	let now = pair.time;
	pair.client.receive_only(now, server_addr);
	let initial = pair
		.client_conn_mut(client_ch)
		.forge_packet(now, SpaceId::Initial, &[0x01]);
	pair.drive_client();
	let (at, ecn, finished) = pair.server.inbound.pop_front().unwrap();
	let one_rtt = pair
		.client_conn_mut(client_ch)
		.forge_packet(now, SpaceId::Data, &[0; 1200]);
	let mut datagram = initial;
	datagram.extend_from_slice(&finished);
	datagram.extend_from_slice(&one_rtt);
	let server_ch = *pair.server.connections.keys().next().unwrap();
	let before = pair.server_conn_mut(server_ch).stats().udp_rx.bytes;
	pair.server.inbound.push_front((at, ecn, datagram.as_slice().into()));
	pair.drive_server();
	let server = pair.server_conn_mut(server_ch);
	assert!(server.is_many(), "the Finished changed routes");
	assert_eq!(server.stats().udp_rx.bytes - before, datagram.len() as u64);
}

/// A PATH_CIDS_BLOCKED for a path ID this end issued no connection IDs for may only ask for the first
#[test]
fn path_cids_blocked_past_what_was_issued_is_refused() {
	let _guard = subscribe();
	let (mut pair, config) = pair(Some(4), Some(2));
	let (client_ch, server_ch) = pair.connect_with(config);
	let mut frame = Vec::new();
	// The server allows path ID 3 but issued none for it, since the client allows only 1
	frame::encode_path_cids_blocked(VarInt(3), VarInt(1), &mut frame);
	let now = pair.time;
	let packet = pair.client_conn_mut(client_ch).forge_packet(now, SpaceId::Data, &frame);
	pair.server.inbound.push_back((now, None, packet.as_slice().into()));
	pair.drive();
	assert_matches!(
		pair.server_conn_mut(server_ch).error(),
		Some(ConnectionError::TransportError(TransportError {
			code: TransportErrorCode::PROTOCOL_VIOLATION,
			..
		}))
	);
}

/// A key update the client starts on its second path while the server still keeps the keys from
/// before the last one, which ended on path 0, reads with the new keys: that path already carried
/// the current key phase, so its later packets in the other phase can only be the next
#[test]
fn key_update_on_another_path_while_old_keys_kept() {
	let _guard = subscribe();
	let (mut pair, client_ch, server_ch) = connected(2, Link::default());
	let id = open_second(&mut pair, client_ch, server_ch, Status::Available);
	let send = |pair: &mut Pair| {
		let s = pair
			.client_streams(client_ch)
			.open(Dir::Uni, Default::default())
			.unwrap();
		pair.client_send(client_ch, s).write(&mut &[0xab; 4000][..]).unwrap();
		pair.client_send(client_ch, s).finish().unwrap();
		pair.drive();
	};
	// The first update ends on path 0, which carries the data
	pair.client_conn_mut(client_ch).force_key_update();
	send(&mut pair);
	let phase = pair.server_conn_mut(server_ch).key_phase();
	// Then the data moves to path 1, which carries the current phase
	let now = pair.time;
	pair.client_conn_mut(client_ch)
		.set_path_status(PathId::ZERO, Status::Backup)
		.unwrap();
	pair.client_conn_mut(client_ch).ping();
	pair.drive();
	let _ = now;
	assert!(pair.client_conn_mut(client_ch).path_stats(id).unwrap().sent_packets > 1);
	// The client starts the next update there at once, sooner than RFC 10069 section 2.5 asks
	pair.client_conn_mut(client_ch).force_key_update_early();
	let lost = pair.client_conn_mut(client_ch).path_stats(id).unwrap().lost_packets;
	send(&mut pair);
	assert_ne!(pair.server_conn_mut(server_ch).key_phase(), phase);
	assert_eq!(
		pair.client_conn_mut(client_ch).path_stats(id).unwrap().lost_packets,
		lost,
		"the server read every packet of the next phase"
	);
}

/// A path that fails to validate is abandoned, and the connection carries on over the others
#[test]
fn failed_validation_abandons_only_that_path() {
	let _guard = subscribe();
	let (mut pair, client_ch, _) = connected(2, Link::default());
	pair.extra[0].to_server.loss = 1.0;
	pair.extra[0].to_client.loss = 1.0;
	let open = path::Open {
		local: SECOND,
		remote: pair.server.addr,
		status: Status::Available,
	};
	let now = pair.time;
	let id = pair.client_conn_mut(client_ch).open_path(now, open).unwrap();
	keep_busy(&mut pair, client_ch, Duration::from_secs(5));
	let conn = pair.client_conn_mut(client_ch);
	assert!(!conn.is_closed());
	assert!(events(conn).contains(&path::Event {
		id,
		state: State::Abandoned(path::Reason::ValidationFailed),
	}));
}

/// A peer that abandons the last open path closes the connection with NO_VIABLE_PATH
#[test]
fn peer_abandoning_the_last_path_closes() {
	let _guard = subscribe();
	let (mut pair, client_ch, server_ch) = connected(2, Link::default());
	let mut frame = Vec::new();
	frame::PathAbandon {
		path: VarInt(0),
		error_code: VarInt(0),
	}
	.encode(&mut frame);
	let now = pair.time;
	let packet = pair.client_conn_mut(client_ch).forge_packet(now, SpaceId::Data, &frame);
	pair.server.inbound.push_back((now, None, packet.as_slice().into()));
	pair.drive();
	assert_matches!(
		pair.server_conn_mut(server_ch).error(),
		Some(ConnectionError::TransportError(TransportError {
			code: TransportErrorCode::NO_VIABLE_PATH,
			..
		}))
	);
}

/// A server that disables active migration takes no new path to the address the handshake reached
#[test]
fn no_path_to_the_handshake_address_without_migration() {
	let _guard = subscribe();
	let mut server_config = server_config();
	server_config.transport = with_paths(server_config.transport, Some(2));
	server_config.migration = false;
	let mut pair = Pair::new(Default::default(), server_config);
	let mut config = client_config();
	config.transport = with_paths(config.transport, Some(2));
	let (client_ch, _) = pair.connect_with(config);
	pair.add_path(SECOND);
	let open = path::Open {
		local: SECOND,
		remote: pair.server.addr,
		status: Status::Available,
	};
	let now = pair.time;
	assert_eq!(
		pair.client_conn_mut(client_ch).open_path(now, open),
		Err(path::OpenError::Forbidden)
	);
}

/// Reordering on the path carrying the data raises that path's packet threshold alone
#[test]
fn reordering_raises_only_its_own_paths_threshold() {
	let _guard = subscribe();
	let (mut pair, client_ch, server_ch) = connected(2, Link::default());
	let id = open_second(&mut pair, client_ch, server_ch, Status::Available);
	pair.client_conn_mut(client_ch)
		.set_path_status(PathId::ZERO, Status::Backup)
		.unwrap();
	pair.drive();
	pair.extra[0].to_server.reorder = 0.05;
	pair.extra[0].to_server.reorder_delay = Duration::from_millis(5);
	transfer(&mut pair, client_ch, server_ch, 500_000, None);
	let client = pair.client_conn_mut(client_ch);
	assert!(client.reordering(id).unwrap() > 3, "{:?}", client.reordering(id));
	assert_eq!(client.reordering(PathId::ZERO), Some(3));
}

/// The server's multipath frames sent to an address a forwarded copy of a packet moved it to, which
/// it then left, go again once it returns to the client's own
#[test]
fn frames_sent_to_a_spurious_address_go_again() {
	let _guard = subscribe();
	let (mut pair, client_ch, server_ch) = connected(2, Link::default());
	// A copy of the client's next packet, a full one so the server may answer the address it came
	// from with more than a challenge, reaches the server first from another address
	let s = pair
		.client_streams(client_ch)
		.open(Dir::Uni, Default::default())
		.unwrap();
	pair.client_send(client_ch, s).write(&mut &[0xab; 1100][..]).unwrap();
	pair.drive_client();
	let (at, ecn, datagram) = pair.server.inbound.pop_back().unwrap();
	assert!(datagram.len() > 1100);
	let spurious = SocketAddr::new(Ipv6Addr::LOCALHOST.into(), pair.next_port());
	pair.server.receive_from(at, ecn, &datagram, spurious);
	pair.time = at;
	pair.drive_server();
	assert_eq!(
		pair.server_conn_mut(server_ch).path_remote(PathId::ZERO),
		Some(spurious)
	);
	// The server, on its one path, tells the client how it wants that path used, sending to the
	// spurious address
	pair.server_conn_mut(server_ch)
		.set_path_status(PathId::ZERO, Status::Backup)
		.unwrap();
	pair.drive_server();
	assert!(pair.server_conn_mut(server_ch).path_frames_in_flight(PathId::ZERO) > 0);
	assert_eq!(
		pair.server_conn_mut(server_ch).path_remote(PathId::ZERO),
		Some(spurious)
	);
	// The client's own next packet returns the server to its address
	pair.client.inbound.clear();
	pair.client_conn_mut(client_ch).ping();
	pair.drive();
	let client_addr = pair.client.addr;
	assert_eq!(
		pair.server_conn_mut(server_ch).path_remote(PathId::ZERO),
		Some(client_addr)
	);
	assert_eq!(pair.client_conn_mut(client_ch).stats().frame_rx.path_status, 1);
	assert_eq!(pair.server_conn_mut(server_ch).path_frames_in_flight(PathId::ZERO), 0);
}

/// A packet that does not decrypt, to a connection ID of a path ID the client has not used, opens
/// no path at the server and has it issue nothing, and the client still opens the path
#[test]
fn unauthenticated_packet_opens_no_path() {
	let _guard = subscribe();
	let (mut pair, client_ch, server_ch) = connected(2, Link::default());
	let cid = pair.client_conn_mut(client_ch).remote_cid(PathId(1)).unwrap();
	let mut forged = vec![0x40];
	forged.extend_from_slice(&cid);
	forged.extend_from_slice(&[0x5a; 64]);
	let from = SocketAddr::new(Ipv6Addr::LOCALHOST.into(), pair.next_port());
	let now = pair.time;
	pair.server.receive_from(now, None, &forged, from);
	pair.drive();
	let server = pair.server_conn_mut(server_ch);
	assert_eq!(server.path_state(PathId(1)), None, "no path opened");
	assert_eq!(server.local_cids(PathId(1)), Some(1), "no connection IDs issued for it");
	open_second(&mut pair, client_ch, server_ch, Status::Available);
}

/// A path the peer abandons returns its path ID's credit only once the peer acknowledges this
/// end's PATH_ABANDON in reply, so a peer that never does cannot open and abandon paths without end
#[test]
fn abandon_credit_waits_for_the_reply_to_be_heard() {
	let _guard = subscribe();
	let (mut pair, client_ch, server_ch) = connected(2, Link::default());
	let id = open_second(&mut pair, client_ch, server_ch, Status::Available);
	let max = pair.server_conn_mut(server_ch).local_max_path_id().unwrap();
	// Nothing the server sends reaches the client, so it never acknowledges the server's reply
	pair.to_client.loss = 1.0;
	pair.extra[0].to_client.loss = 1.0;
	let now = pair.time;
	pair.client_conn_mut(client_ch).abandon_path(now, id).unwrap();
	keep_busy(&mut pair, client_ch, Duration::from_secs(3));
	let server = pair.server_conn_mut(server_ch);
	assert_eq!(server.path_state(id), None, "freed");
	assert_eq!(
		server.local_max_path_id(),
		Some(max),
		"no credit until the reply is heard"
	);
	pair.to_client.loss = 0.0;
	pair.extra[0].to_client.loss = 0.0;
	keep_busy(&mut pair, client_ch, Duration::from_secs(3));
	let server = pair.server_conn_mut(server_ch);
	assert!(server.local_max_path_id() > Some(max));
	assert!(!server.path_frames_pending());
	assert_eq!(server.path_frames_in_flight(PathId::ZERO), 0);
}

/// A server that sends HANDSHAKE_DONE before the client sent its Handshake flight leaves the client
/// no Initial keys, so an Initial packet on another path's connection ID is dropped
#[test]
fn early_handshake_done_leaves_no_initial_keys() {
	let _guard = subscribe();
	let (mut pair, config) = pair(Some(2), Some(2));
	pair.add_path(SECOND);
	let server_addr = pair.server.addr;
	let client_ch = pair.begin_connect(config);
	pair.drive_client();
	pair.drive_server();
	let server_ch = *pair.server.connections.keys().next().unwrap();
	let now = pair.time;
	let done = pair
		.server_conn_mut(server_ch)
		.forge_packet(now, SpaceId::Data, &[0x1e]);
	pair.client.inbound.push_back((now, None, done.as_slice().into()));
	pair.client.receive_only(now, server_addr);
	assert!(peek(|waiter| pair.client_conn_mut(client_ch).poll_handshake_confirmed(waiter)).is_ready());
	let open = path::Open {
		local: SECOND,
		remote: server_addr,
		status: Status::Available,
	};
	assert_eq!(pair.client_conn_mut(client_ch).open_path(now, open), Ok(PathId(1)));
	pair.client.endpoint_events_only();
	let cid = pair.client.path_cid(client_ch, PathId(1)).unwrap();
	// An Initial to path 0, as anyone who saw the client's first packet can build, readdressed to
	// path 1's connection ID
	let mut initial = pair
		.server_conn_mut(server_ch)
		.forge_packet(now, SpaceId::Initial, &[0x01]);
	let at = 6;
	assert_eq!(usize::from(initial[5]), cid.len());
	initial[at..at + cid.len()].copy_from_slice(&cid);
	pair.client.inbound.push_back((now, None, initial.as_slice().into()));
	pair.client.receive_only(now, server_addr);
	assert!(!pair.client_conn_mut(client_ch).is_closed());
}

/// A lost PATH_NEW_CONNECTION_ID of a path freed since, or a NEW_TOKEN for an address no open path
/// has, is dropped, not built into a packet with nothing to send
#[test]
fn lost_cids_and_tokens_of_a_gone_path_send_nothing() {
	let _guard = subscribe();
	let (mut pair, client_ch, server_ch) = connected(2, Link::default());
	let id = open_second(&mut pair, client_ch, server_ch, Status::Available);
	let gone = pair.extra[0].addr;
	let now = pair.time;
	pair.client_conn_mut(client_ch).abandon_path(now, id).unwrap();
	pair.drive();
	assert_eq!(pair.client_conn_mut(client_ch).path_state(id), None, "freed");
	let now = pair.time;
	let mut buf = Vec::new();
	let client = pair.client_conn_mut(client_ch);
	client.requeue_lost_new_cid(id);
	assert!(
		client.transmit(now, 1, &mut buf).is_none(),
		"a packet with nothing to send"
	);
	let server = pair.server_conn_mut(server_ch);
	server.requeue_lost_new_token(gone);
	assert!(
		server.transmit(now, 1, &mut buf).is_none(),
		"a packet with nothing to send"
	);
}

/// An abandoned path's connection IDs rotate no more while it waits on the peer's PATH_ABANDON
#[test]
fn abandoned_path_rotates_no_cids() {
	let _guard = subscribe();
	const LIFETIME: Duration = Duration::from_secs(1);
	let (mut pair, config) = rotating(2, LIFETIME);
	pair.latency = Duration::from_millis(20);
	let (client_ch, server_ch) = pair.connect_with(config);
	pair.add_path(SECOND);
	let id = open_second(&mut pair, client_ch, server_ch, Status::Available);
	// The server's reply never reaches the client, which keeps the path abandoned
	pair.to_client.loss = 1.0;
	pair.extra[0].to_client.loss = 1.0;
	let now = pair.time;
	pair.client_conn_mut(client_ch).abandon_path(now, PathId::ZERO).unwrap();
	let cids = pair.client_conn_mut(client_ch).local_cids(PathId::ZERO).unwrap();
	keep_busy(&mut pair, client_ch, 4 * LIFETIME);
	let client = pair.client_conn_mut(client_ch);
	assert!(matches!(client.path_state(PathId::ZERO), Some(State::Abandoned(_))));
	assert!(
		client.local_cids(PathId::ZERO).unwrap() <= cids,
		"minted for an abandoned path"
	);
	let _ = id;
}

/// A client may open a path as soon as the handshake completes, before the server's HANDSHAKE_DONE
/// confirms it: the path waits, sending nothing, until it is confirmed
#[test]
fn open_path_once_connected() {
	let _guard = subscribe();
	let (mut pair, config) = pair(Some(2), Some(2));
	pair.add_path(SECOND);
	let server_addr = pair.server.addr;
	let client_ch = pair.begin_connect(config);
	pair.drive_client();
	pair.drive_server();
	let now = pair.time;
	pair.client.receive_only(now, server_addr);
	let client = pair.client_conn_mut(client_ch);
	assert!(peek(|waiter| client.poll_connected(waiter)).is_ready());
	assert!(peek(|waiter| client.poll_handshake_confirmed(waiter)).is_pending());
	let open = path::Open {
		local: SECOND,
		remote: server_addr,
		status: Status::Available,
	};
	assert_eq!(client.open_path(now, open), Ok(PathId(1)));
	pair.drive();
	let server_ch = *pair.server.connections.keys().next().unwrap();
	assert_eq!(pair.client_conn_mut(client_ch).path_state(PathId(1)), Some(State::Live));
	assert_eq!(pair.server_conn_mut(server_ch).path_state(PathId(1)), Some(State::Live));
}

/// An abandoned path keeps its state three probe timeouts after the peer's PATH_ABANDON arrives,
/// however long after this end's it came, for the peer's packets still in flight
#[test]
fn abandoned_path_waits_from_the_peers_abandon() {
	let _guard = subscribe();
	let (mut pair, client_ch, server_ch) = connected(2, Link::default());
	let id = open_second(&mut pair, client_ch, server_ch, Status::Available);
	// The server's reply is lost for a second, more than three probe timeouts
	pair.to_client.loss = 1.0;
	pair.extra[0].to_client.loss = 1.0;
	let now = pair.time;
	pair.client_conn_mut(client_ch).abandon_path(now, id).unwrap();
	keep_busy(&mut pair, client_ch, Duration::from_secs(1));
	assert_eq!(pair.client_conn_mut(client_ch).stats().frame_rx.path_abandon, 0);
	pair.to_client.loss = 0.0;
	pair.extra[0].to_client.loss = 0.0;
	while pair.client_conn_mut(client_ch).stats().frame_rx.path_abandon == 0 {
		assert!(pair.step(), "the reply never arrived");
	}
	pair.drive_client();
	assert_eq!(
		pair.client_conn_mut(client_ch).path_state(id),
		Some(State::Abandoned(path::Reason::Local)),
		"kept for the server's late packets"
	);
	keep_busy(&mut pair, client_ch, Duration::from_secs(2));
	assert_eq!(pair.client_conn_mut(client_ch).path_state(id), None, "freed in the end");
}

/// PATH_RETIRE_CONNECTION_ID for a path ID this end issued no connection IDs for is a protocol
/// violation (RFC 9000 section 19.16)
#[test]
fn path_retire_cid_never_issued_is_refused() {
	let _guard = subscribe();
	let (mut pair, config) = pair(Some(4), Some(2));
	let (client_ch, server_ch) = pair.connect_with(config);
	let mut frame = Vec::new();
	frame::encode_retire_connection_id(Some(VarInt(3)), 0, &mut frame);
	let now = pair.time;
	let packet = pair.client_conn_mut(client_ch).forge_packet(now, SpaceId::Data, &frame);
	pair.server.inbound.push_back((now, None, packet.as_slice().into()));
	pair.drive();
	assert_matches!(
		pair.server_conn_mut(server_ch).error(),
		Some(ConnectionError::TransportError(TransportError {
			code: TransportErrorCode::PROTOCOL_VIOLATION,
			..
		}))
	);
}

/// A PATH_STATUS for a path ID the peer may use but this end issued no connection IDs for yet is
/// kept, as RFC 10069 section 4.3 allows status before a path is used
#[test]
fn path_status_before_the_paths_cids_is_kept() {
	let _guard = subscribe();
	let (mut pair, config) = pair(Some(4), Some(2));
	let (client_ch, server_ch) = pair.connect_with(config);
	let mut frame = Vec::new();
	frame::PathStatus {
		path: VarInt(3),
		sequence: VarInt(1),
		status: Status::Backup,
	}
	.encode(&mut frame);
	let now = pair.time;
	let packet = pair.client_conn_mut(client_ch).forge_packet(now, SpaceId::Data, &frame);
	pair.server.inbound.push_back((now, None, packet.as_slice().into()));
	pair.drive();
	let server = pair.server_conn_mut(server_ch);
	assert!(!server.is_closed());
	assert_eq!(server.remote_status(PathId(3)), Some(Status::Backup));
}

/// Both ends abandoning the same path at once each free it once the other's PATH_ABANDON arrives
#[test]
fn both_ends_abandon_at_once() {
	let _guard = subscribe();
	let (mut pair, client_ch, server_ch) = connected(2, Link::default());
	let id = open_second(&mut pair, client_ch, server_ch, Status::Available);
	let now = pair.time;
	pair.client_conn_mut(client_ch).abandon_path(now, id).unwrap();
	pair.server_conn_mut(server_ch).abandon_path(now, id).unwrap();
	keep_busy(&mut pair, client_ch, Duration::from_secs(2));
	for conn in [&mut pair.client, &mut pair.server].map(|end| end.connections.values_mut().next().unwrap()) {
		assert_eq!(conn.path_state(id), None);
		assert!(!conn.is_closed());
		assert_eq!(conn.paths().collect::<Vec<_>>(), [PathId::ZERO]);
	}
}

/// A NAT rebinding on a path other than path 0 moves that path alone, and the server validates
/// the new address
#[test]
fn rebinding_on_a_second_path() {
	let _guard = subscribe();
	let (mut pair, client_ch, server_ch) = connected(2, Link::default());
	let id = open_second(&mut pair, client_ch, server_ch, Status::Available);
	let moved = SocketAddr::new(Ipv6Addr::LOCALHOST.into(), pair.next_port());
	pair.extra[0].addr = moved;
	pair.client_conn_mut(client_ch)
		.set_path_status(PathId::ZERO, Status::Backup)
		.unwrap();
	transfer(&mut pair, client_ch, server_ch, 100_000, None);
	let client_addr = pair.client.addr;
	let server = pair.server_conn_mut(server_ch);
	assert_eq!(server.path_remote(id), Some(moved));
	assert_eq!(server.path_remote(PathId::ZERO), Some(client_addr));
	assert_eq!(server.path_state(id), Some(State::Live));
}

mod schedules {
	//! Random schedules of opens, abandons, cuts, and reordering, asserting what must hold on any:
	//! every stream arrives whole and in order, the connection never deadlocks, and neither end
	//! holds more paths or connection IDs than its limit allows

	use proptest::prelude::*;
	use proptest::test_runner::{Config, RngSeed, TestCaseError, TestCaseResult, TestRunner};

	use super::*;

	/// The paths either end keeps at once
	const PATHS: u8 = 3;
	/// The network paths besides the pair's own
	const LINKS: usize = 3;

	#[derive(Debug, Clone)]
	enum Op {
		/// The client opens a path on extra link `link`
		Open { link: usize, backup: bool },
		/// The client abandons its path with this ID, if it may
		Abandon { path: u32 },
		/// The link drops everything both ways, the pair's own being link 0
		Cut { link: usize },
		/// The link carries traffic again
		Heal { link: usize },
		/// The client changes how it wants its path with this ID used
		Status { path: u32, backup: bool },
	}

	#[derive(Debug, Clone)]
	struct Schedule {
		seed: u64,
		/// Each link's one-way latency, the pair's own first, in milliseconds
		latency: [u64; LINKS + 1],
		reorder: f64,
		/// Each op and the millisecond it happens at, in order
		ops: Vec<(u64, Op)>,
		/// Each stream's sender and length
		streams: Vec<(bool, usize)>,
	}

	fn op() -> impl Strategy<Value = Op> {
		prop_oneof![
			3 => (0..LINKS, any::<bool>()).prop_map(|(link, backup)| Op::Open { link, backup }),
			2 => (0..5u32).prop_map(|path| Op::Abandon { path }),
			2 => (0..=LINKS).prop_map(|link| Op::Cut { link }),
			2 => (0..=LINKS).prop_map(|link| Op::Heal { link }),
			1 => (0..5u32, any::<bool>()).prop_map(|(path, backup)| Op::Status { path, backup }),
		]
	}

	fn schedule() -> impl Strategy<Value = Schedule> {
		(
			any::<u64>(),
			[5u64..60, 5u64..60, 5u64..60, 5u64..60],
			prop_oneof![Just(0.0), 0.0..0.05],
			prop::collection::vec((0u64..2_000, op()), 0..24),
			prop::collection::vec((any::<bool>(), 1usize..400_000), 1..5),
		)
			.prop_map(|(seed, latency, reorder, mut ops, streams)| {
				ops.sort_by_key(|&(at, _)| at);
				Schedule {
					seed,
					latency,
					reorder,
					ops,
					streams,
				}
			})
	}

	/// The byte at `offset` of stream `index`, so a misplaced or duplicated byte shows
	fn byte(index: usize, offset: usize) -> u8 {
		((index * 31 + offset) % 251) as u8
	}

	fn link(latency: u64, reorder: f64) -> (Link, Duration) {
		// Slow enough that the ops land while the streams are still sending
		let mut link = bloated(250_000);
		link.reorder = reorder;
		link.reorder_delay = Duration::from_millis(10);
		(link, Duration::from_millis(latency))
	}

	fn run(schedule: &Schedule) -> TestCaseResult {
		entropy::reseed(schedule.seed);
		let (mut pair, config) = pair(Some(PATHS), Some(PATHS));
		let (main, latency) = link(schedule.latency[0], schedule.reorder);
		pair.latency = latency;
		let (client_ch, server_ch) = pair.connect_with(config);
		pair.to_server = main.clone();
		pair.to_client = main;
		for i in 0..LINKS {
			let index = pair.add_path(Local(i as u32 + 1));
			let (link, latency) = link(schedule.latency[i + 1], schedule.reorder);
			let path = &mut pair.extra[index];
			path.to_server = link.clone();
			path.to_client = link;
			path.latency = latency;
		}

		let start = pair.time;
		let mut streams = Vec::new();
		for (index, &(from_client, len)) in schedule.streams.iter().enumerate() {
			let conn = match from_client {
				true => pair.client_conn_mut(client_ch),
				false => pair.server_conn_mut(server_ch),
			};
			let id = conn.streams().open(Dir::Uni, Default::default()).unwrap();
			streams.push((index, from_client, len, id, 0usize, 0usize));
		}

		let mut ops = schedule.ops.iter().peekable();
		let heal = start.saturating_add(Duration::from_millis(2_000));
		let deadline = heal.saturating_add(Duration::from_secs(90));
		let mut healed = false;
		// Steps taken without time moving, which a livelock spins on forever
		let (mut steps, mut stepped_at) = (0, pair.time);
		while streams.iter().any(|&(_, _, len, _, _, read)| read < len) {
			if pair.time >= deadline {
				return Err(TestCaseError::fail(format!("deadlock: {streams:?}")));
			}
			if pair.time != stepped_at {
				(steps, stepped_at) = (0, pair.time);
			}
			steps += 1;
			if steps > 10_000 {
				return Err(TestCaseError::fail(format!("livelock at {:?}", pair.time - start)));
			}
			while let Some(&&(at, ref op)) = ops.peek()
				&& start.saturating_add(Duration::from_millis(at)) <= pair.time
			{
				ops.next();
				apply(&mut pair, client_ch, op);
			}
			if !healed && pair.time >= heal {
				healed = true;
				for link in 0..=LINKS {
					apply(&mut pair, client_ch, &Op::Heal { link });
				}
			}

			for (index, from_client, len, id, written, read) in streams.iter_mut() {
				if *written < *len {
					let data: Vec<u8> = (*written..*len).map(|offset| byte(*index, offset)).collect();
					let mut send = match *from_client {
						true => pair.client_send(client_ch, *id),
						false => pair.server_send(server_ch, *id),
					};
					if let Poll::Ready(Ok(n)) = send.try_write(&mut &data[..]) {
						*written += n;
					}
					if *written == *len {
						send.finish().unwrap();
					}
				}
				let conn = match *from_client {
					true => pair.server_conn_mut(server_ch),
					false => pair.client_conn_mut(client_ch),
				};
				let _ = conn.streams().accept(Dir::Uni);
				let mut recv = conn.recv_stream(*id);
				let Ok(mut chunks) = recv.read() else { continue };
				while let Poll::Ready(Ok(Some(chunk))) = chunks.try_next(usize::MAX) {
					for (i, &b) in chunk.bytes.iter().enumerate() {
						// Reads come in order, so a byte out of place shows as the wrong byte
						prop_assert_eq!(b, byte(*index, *read + i), "stream {} out of order or corrupt", index);
					}
					*read += chunk.bytes.len();
				}
				chunks.finalize();
			}

			if !pair.step() {
				pair.time = pair.time.saturating_add(Duration::from_millis(1));
			}

			// What a peer can make either end hold stays within the path limit
			for conn in [
				&pair.client.connections[&client_ch],
				&pair.server.connections[&server_ch],
			] {
				prop_assert!(!conn.is_closed(), "closed: {:?}", conn.error());
				prop_assert!(conn.paths().count() <= usize::from(PATHS));
			}
			// Each path's IDs stay within the peer's limit of five, plus the handshake's
			prop_assert!(pair.server.known_cids() <= usize::from(PATHS) * 5 + 2);
			prop_assert!(pair.client.known_cids() <= usize::from(PATHS) * 5 + 2);
		}
		Ok(())
	}

	fn apply(pair: &mut Pair, client_ch: ConnectionHandle, op: &Op) {
		let now = pair.time;
		let server = pair.server.addr;
		match *op {
			Op::Open { link, backup } => {
				let open = path::Open {
					local: Local(link as u32 + 1),
					remote: server,
					status: if backup { Status::Backup } else { Status::Available },
				};
				let _ = pair.client_conn_mut(client_ch).open_path(now, open);
			}
			Op::Abandon { path } => {
				let _ = pair.client_conn_mut(client_ch).abandon_path(now, PathId(path));
			}
			Op::Status { path, backup } => {
				let status = if backup { Status::Backup } else { Status::Available };
				let _ = pair.client_conn_mut(client_ch).set_path_status(PathId(path), status);
			}
			Op::Cut { link } | Op::Heal { link } => {
				let loss = if matches!(op, Op::Cut { .. }) { 1.0 } else { 0.0 };
				let (to_server, to_client) = match link {
					0 => (&mut pair.to_server, &mut pair.to_client),
					_ => {
						let path = &mut pair.extra[link - 1];
						(&mut path.to_server, &mut path.to_client)
					}
				};
				to_server.loss = loss;
				to_client.loss = loss;
			}
		}
	}

	/// `MOQ_QUIC_SEED` and `MOQ_QUIC_CASES` pick the schedules, as in `tests::sim`
	#[test]
	fn random_schedules() {
		let setting =
			|name: &str, fallback: u64| std::env::var(name).map_or(fallback, |value| value.parse().expect(name));
		let seed = setting("MOQ_QUIC_SEED", 0x6d70);
		let count = setting("MOQ_QUIC_CASES", 48) as u32;
		eprintln!("MOQ_QUIC_SEED={seed} MOQ_QUIC_CASES={count}");
		let mut runner = TestRunner::new(Config {
			cases: count,
			rng_seed: RngSeed::Fixed(seed),
			failure_persistence: None,
			..Default::default()
		});
		runner.run(&schedule(), |schedule| run(&schedule)).unwrap();
	}
}
