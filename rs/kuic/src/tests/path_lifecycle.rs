//! The path lifecycle (RFC 10069): opening, validating, and abandoning the paths beyond path 0,
//! what a peer can make an end hold while it does, and the frames naming a path an end does not
//! hold, over seeded links shaped like a bufferbloated bottleneck
//!
//! A cut, where a test needs one, drops everything both ways for a while: a link that went down,
//! not random loss.

use std::num::NonZeroU8;

use super::*;
use crate::{
	frame::{AckFrequency, NewConnectionId, PathAbandon, PathAck, RetireConnectionId},
	path::{self, Id as PathId, Local, Reason, State},
};

/// The local end the client opens its second path from
const SECOND: Local = Local(1);

/// A bottleneck queueing up to a second of `bytes_per_second`, as a buffer-bloated access link
fn bloated(bytes_per_second: u64) -> Link {
	let mut link = Link::default();
	link.bottleneck = Some(Bottleneck::new(bytes_per_second, bytes_per_second as u32, false));
	link
}

/// A pair whose server keeps up to `server` paths, and the client config to dial it keeping up
/// to `client`, each `None` to refuse multipath
fn pair(server: Option<u8>, client: Option<u8>) -> (Pair, client::Config) {
	let mut server_config = server_config();
	server_config.transport.max_paths = server.and_then(NonZeroU8::new);
	let pair = Pair::new(Default::default(), server_config);
	let mut client_config = client_config();
	client_config.transport.max_paths = client.and_then(NonZeroU8::new);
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
	assert!(pair.client_conn_mut(client_ch).is_many());
	let extra = pair.add_path(SECOND);
	pair.extra[extra].to_server = link.clone();
	pair.extra[extra].to_client = link;
	(pair, client_ch, server_ch)
}

/// A path from `local` to the server
fn to_server(pair: &Pair, local: Local) -> path::Open {
	path::Open::new(local, pair.server.addr)
}

/// Open a path from [`SECOND`] to the server, and wait for both ends to see it live
fn open_second(pair: &mut Pair, client_ch: ConnectionHandle, server_ch: ConnectionHandle) -> PathId {
	let open = to_server(pair, SECOND);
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

/// The client's connection, then the server's
fn both(pair: &mut Pair) -> [&mut Connection; 2] {
	[&mut pair.client, &mut pair.server].map(|end| end.connections.values_mut().next().unwrap())
}

/// Deliver `frames` to the server in a 1-RTT packet of the client's on its data path, now, and
/// drive the server alone, so the client hears nothing it did not send
fn client_sends(pair: &mut Pair, client_ch: ConnectionHandle, frames: &[u8]) {
	let now = pair.time;
	let packet = pair.client_conn_mut(client_ch).forge_packet(now, SpaceId::Data, frames);
	// Ahead of what is still in flight to arrive later
	let at = pair.server.inbound.partition_point(|&(arrival, ..)| arrival <= now);
	pair.server.inbound.insert(at, (now, None, packet.as_slice().into()));
	pair.drive_server();
}

/// The transport error code `conn` closed with, if it did
fn transport_error(conn: &mut Connection) -> Option<TransportErrorCode> {
	match conn.error()? {
		ConnectionError::TransportError(err) => Some(err.code),
		err => panic!("closed with {err:?}"),
	}
}

/// A PATH_ABANDON of path `id` with `code`
fn abandon(id: u32, code: VarInt) -> Vec<u8> {
	let mut frame = Vec::new();
	PathAbandon {
		path: VarInt::from_u32(id),
		error_code: code,
	}
	.encode(&mut frame);
	frame
}

/// A PATH_NEW_CONNECTION_ID of path `id` with `sequence`
fn new_cid(id: u32, sequence: u64) -> Vec<u8> {
	let mut frame = Vec::new();
	NewConnectionId {
		path: Some(VarInt::from_u32(id)),
		sequence,
		retire_prior_to: 0,
		id: ConnectionId::new(&[0xab, sequence as u8, id as u8, 1, 2, 3, 4, 5]),
		reset_token: [0xcd; crate::RESET_TOKEN_SIZE].into(),
	}
	.encode(&mut frame);
	frame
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
	server_config.transport.max_paths = NonZeroU8::new(paths);
	let pair = Pair::new(endpoint, server_config);
	let mut client_config = client_config();
	client_config.transport.max_paths = NonZeroU8::new(paths);
	(pair, client_config)
}

/// Write `len` bytes on a new stream of the client's and step the pair until the server read
/// them all, calling `during` each step
fn transfer(
	pair: &mut Pair,
	client_ch: ConnectionHandle,
	server_ch: ConnectionHandle,
	len: usize,
	mut during: impl FnMut(&mut Pair),
) {
	let s = pair
		.client_streams(client_ch)
		.open(Dir::Uni, Default::default())
		.unwrap();
	let data = vec![0xab; len];
	let mut written = 0;
	let mut read = 0;
	let deadline = pair.time.saturating_add(Duration::from_secs(120));
	while read < len {
		assert!(pair.time < deadline, "transfer stalled at {read} of {len} bytes");
		during(pair);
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
		let mut chunks = recv.test_reader();
		while let Poll::Ready(Ok(Some(bytes))) = chunks.try_next(usize::MAX) {
			assert!(bytes.iter().all(|&b| b == 0xab));
			read += bytes.len();
		}
	}
	assert!(!pair.client_conn_mut(client_ch).is_closed());
}

// Opening and validating

/// A second path opens and validates at both ends while path 0 carries the data, and both report
/// it; only the client opens paths, and no more than the limit
#[test]
fn second_path_opens_and_validates() {
	let _guard = subscribe();
	let (mut pair, client_ch, server_ch) = connected(2, bloated(500_000));
	assert_eq!(events(pair.client_conn_mut(client_ch)), []);

	let open = path::Open::new(SECOND, pair.client.addr);
	let now = pair.time;
	assert_eq!(
		pair.server_conn_mut(server_ch).open_path(now, open),
		Err(path::Error::NotClient)
	);

	let open = to_server(&pair, SECOND);
	let now = pair.time;
	let id = pair.client_conn_mut(client_ch).open_path(now, open).unwrap();
	assert_eq!(id, PathId(1));
	assert_eq!(pair.client_conn_mut(client_ch).path_state(id), Some(State::Validating));
	transfer(&mut pair, client_ch, server_ch, 200_000, |_| {});
	pair.drive();
	for (sends, conn) in both(&mut pair).into_iter().enumerate().map(|(i, conn)| (i == 0, conn)) {
		assert_eq!(conn.path_state(id), Some(State::Live));
		let events = events(conn);
		assert_eq!(
			events.last(),
			Some(&path::Event { id, state: State::Live }),
			"{events:?}"
		);
		assert_eq!(conn.paths(), [PathId::ZERO, id]);
		assert_eq!(conn.data_path_id(), PathId::ZERO);
		// Path 1 sent its own challenges, responses, acknowledgements, and MTU probes alone,
		// while path 0 carried the client's data
		let own = conn.path_stats(id).unwrap().sent_packets;
		let data = conn.path_stats(PathId::ZERO).unwrap().sent_packets;
		assert!(own > 0 && (!sends || own * 10 < data), "{own} against {data}");
		// The connection's counters sum both paths'
		assert_eq!(
			conn.stats().path.sent_packets,
			conn.path_stats(PathId::ZERO).unwrap().sent_packets + own
		);
	}

	pair.add_path(Local(2));
	let open = to_server(&pair, Local(2));
	let now = pair.time;
	assert_eq!(
		pair.client_conn_mut(client_ch).open_path(now, open),
		Err(path::Error::Limit),
		"the limit of two is reached"
	);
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
	for id in 1..4 {
		assert_eq!(pair.server_conn_mut(server_ch).local_cids(PathId(id)), Some(1));
	}
	open_second(&mut pair, client_ch, server_ch);
	let limit = pair.server_conn_mut(server_ch).peer_params_cids_limit();
	assert_eq!(pair.server.known_cids(), one_path + 3 + (limit - 1) as usize);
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
	assert_eq!(server.path_remote(PathId(1)), None);
	open_second(&mut pair, client_ch, server_ch);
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
	let open = path::Open::new(SECOND, server_addr);
	assert_eq!(client.open_path(now, open), Ok(PathId(1)));
	// Nothing goes out on it while the handshake is unconfirmed, as the client's outbound shows
	// before the pair routes it
	let now = pair.time;
	pair.client.drive_outgoing(now);
	assert!(pair.client.outbound_on.is_empty());
	pair.drive();
	let server_ch = *pair.server.connections.keys().next().unwrap();
	assert_eq!(pair.client_conn_mut(client_ch).path_state(PathId(1)), Some(State::Live));
	assert_eq!(pair.server_conn_mut(server_ch).path_state(PathId(1)), Some(State::Live));
}

/// A path the client opens as soon as the server raises its path limit, before the server's
/// connection ID for it arrives, asks for one only if the ID still has not arrived when it next
/// sends: one that arrives first leaves it nothing to send for it
#[test]
fn open_path_before_its_connection_id() {
	let _guard = subscribe();
	let (mut pair, client_ch, server_ch) = connected(2, Link::default());
	open_second(&mut pair, client_ch, server_ch);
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
	let open = to_server(&pair, Local(2));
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

/// A server that disables active migration takes no new path to the address the handshake reached
/// (RFC 10069 section 2.2)
#[test]
fn no_path_to_the_handshake_address_without_migration() {
	let _guard = subscribe();
	let mut server_config = server_config();
	server_config.transport.max_paths = NonZeroU8::new(2);
	server_config.migration = false;
	let mut pair = Pair::new(Default::default(), server_config);
	let mut config = client_config();
	config.transport.max_paths = NonZeroU8::new(2);
	let (client_ch, _) = pair.connect_with(config);
	pair.add_path(SECOND);
	let open = to_server(&pair, SECOND);
	let now = pair.time;
	assert_eq!(
		pair.client_conn_mut(client_ch).open_path(now, open),
		Err(path::Error::Forbidden)
	);
}

/// A path that fails to validate is abandoned, and the connection carries on over the others
#[test]
fn failed_validation_abandons_only_that_path() {
	let _guard = subscribe();
	let (mut pair, client_ch, server_ch) = connected(2, Link::default());
	pair.extra[0].to_server.loss = 1.0;
	pair.extra[0].to_client.loss = 1.0;
	let open = to_server(&pair, SECOND);
	let now = pair.time;
	let id = pair.client_conn_mut(client_ch).open_path(now, open).unwrap();
	keep_busy(&mut pair, client_ch, Duration::from_secs(5));
	let conn = pair.client_conn_mut(client_ch);
	assert!(!conn.is_closed());
	assert!(events(conn).contains(&path::Event {
		id,
		state: State::Abandoned(Reason::ValidationFailed),
	}));
	assert_eq!(conn.path_state(PathId::ZERO), Some(State::Live));
	assert!(!pair.server_conn_mut(server_ch).is_closed());
}

/// A path that fails to validate while it is the only one open closes the connection, as no path
/// is left to it (RFC 10069 section 3.1): here the server abandons path 0 while the client's new
/// path validates on a link that never answers
#[test]
fn last_path_failing_validation_closes() {
	let _guard = subscribe();
	let (mut pair, client_ch, server_ch) = connected(2, Link::default());
	pair.extra[0].to_server.loss = 1.0;
	pair.extra[0].to_client.loss = 1.0;
	let open = to_server(&pair, SECOND);
	let now = pair.time;
	let id = pair.client_conn_mut(client_ch).open_path(now, open).unwrap();
	let packet = pair
		.server_conn_mut(server_ch)
		.forge_packet(now, SpaceId::Data, &abandon(0, VarInt(0)));
	pair.client.inbound.push_back((now, None, packet.as_slice().into()));
	pair.drive_client();
	let client = pair.client_conn_mut(client_ch);
	assert_eq!(transport_error(client), None);
	assert_eq!(client.path_state(id), Some(State::Validating));
	assert_eq!(client.data_path_id(), id, "the one path left");
	keep_busy(&mut pair, client_ch, Duration::from_secs(5));
	assert_eq!(
		transport_error(pair.client_conn_mut(client_ch)),
		Some(TransportErrorCode::NO_VIABLE_PATH)
	);
}

// Abandoning

/// An abandoned path's state is freed at both ends, each reports it abandoned, the server routes
/// none of its connection IDs any longer, and its spent path ID makes room for the next
#[test]
fn abandoned_path_is_freed() {
	let _guard = subscribe();
	let (mut pair, client_ch, server_ch) = connected(2, Link::default());
	let id = open_second(&mut pair, client_ch, server_ch);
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
		pair.client_conn_mut(client_ch).abandon_path(now, PathId::ZERO),
		Err(path::Error::Unknown),
		"once"
	);
	assert_eq!(
		pair.client_conn_mut(client_ch).abandon_path(now, id),
		Err(path::Error::Last)
	);
	pair.drive();
	let [client, server] = both(&mut pair);
	assert_eq!(
		events(client),
		[path::Event {
			id: PathId::ZERO,
			state: State::Abandoned(Reason::Local),
		}]
	);
	assert_eq!(
		events(server),
		[path::Event {
			id: PathId::ZERO,
			state: State::Abandoned(Reason::Remote(TransportErrorCode::APPLICATION_ABANDON_PATH)),
		}]
	);
	for conn in both(&mut pair) {
		assert_eq!(conn.path_state(PathId::ZERO), None, "freed");
		assert_eq!(conn.paths(), [id]);
		assert_eq!(conn.data_path_id(), id);
		assert!(conn.path_stats(PathId::ZERO).is_none());
		// The freed path's counters still count
		assert!(conn.stats().path.sent_packets > conn.path_stats(id).unwrap().sent_packets);
	}
	assert!(
		pair.server.known_cids() <= cids,
		"{} > {cids}",
		pair.server.known_cids()
	);

	// Path 0's ID is spent, so the next path takes ID 2, which the freed path made room for
	pair.add_path(Local(2));
	let open = to_server(&pair, Local(2));
	let now = pair.time;
	assert_eq!(pair.client_conn_mut(client_ch).open_path(now, open), Ok(PathId(2)));
	pair.drive();
	assert_eq!(pair.server_conn_mut(server_ch).path_state(PathId(2)), Some(State::Live));
	assert!(!pair.client_conn_mut(client_ch).is_closed());
}

/// What a path had in flight when it was abandoned goes again on another, rather than wait on loss
/// detection the abandoned path no longer runs, and the transfer completes there
#[test]
fn in_flight_of_an_abandoned_path_arrives_over_another() {
	let _guard = subscribe();
	let (mut pair, client_ch, server_ch) = connected(2, bloated(250_000));
	let id = open_second(&mut pair, client_ch, server_ch);
	pair.client_conn_mut(client_ch).set_data_path(id);
	let start = pair.time;
	let cut = start.saturating_add(Duration::from_millis(300));
	let mut abandoned = false;
	transfer(&mut pair, client_ch, server_ch, 300_000, |pair| {
		// Midway, path 1 goes down, so what the client sends on it from then on is lost, and a
		// little later, before its own loss detection could resend it, the client abandons it
		if pair.time >= cut && pair.extra[0].to_server.loss == 0.0 {
			pair.extra[0].to_server.loss = 1.0;
			pair.extra[0].to_client.loss = 1.0;
		}
		if !abandoned && pair.time >= cut.saturating_add(Duration::from_millis(30)) {
			abandoned = true;
			let now = pair.time;
			let client = pair.client_conn_mut(client_ch);
			assert!(client.path_stats(id).unwrap().sent_packets > 50, "data rode path 1");
			assert_eq!(
				client.path_stats(id).unwrap().lost_packets,
				0,
				"abandoned before any loss"
			);
			client.abandon_path(now, id).unwrap();
			assert_eq!(client.data_path_id(), PathId::ZERO);
		}
	});
	assert!(abandoned);
	keep_busy(&mut pair, client_ch, Duration::from_secs(2));
	for conn in both(&mut pair) {
		assert_eq!(conn.path_state(id), None, "freed");
		assert!(!conn.is_closed());
	}
}

/// A datagram the endpoint routed to path 0 before it heard that the connection freed the path,
/// as a driver delivers one already in hand, is dropped, and an ACK or PATH_ACK of path 0's
/// packets arriving on another path after it is freed is ignored (RFC 10069 section 4)
#[test]
fn late_packets_of_freed_path_zero_are_dropped() {
	use crate::{
		packet::{FixedLengthConnectionIdParser, PartialDecode},
		shared::{ConnectionEventInner, DatagramConnectionEvent},
	};
	let _guard = subscribe();
	let (mut pair, client_ch, server_ch) = connected(2, Link::default());
	let id = open_second(&mut pair, client_ch, server_ch);
	let now = pair.time;
	// A PING
	let late = pair
		.client_conn_mut(client_ch)
		.forge_packet(now, SpaceId::Data, &[0x01]);
	pair.client_conn_mut(client_ch).abandon_path(now, PathId::ZERO).unwrap();
	pair.drive();
	assert_eq!(pair.server_conn_mut(server_ch).paths(), [id]);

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
	assert_eq!(server.paths(), [id]);

	// Path 0's ACK and a PATH_ACK of path 0, on path 1, of a packet the server sent on path 0
	let mut ranges = ArrayRangeSet::new();
	ranges.insert(0..1);
	let mut frames = Vec::new();
	frame::Ack::encode(0, &ranges, None, false, &mut frames);
	PathAck::encode(PathId::ZERO, 0, &ranges, None, &mut frames);
	let now = pair.time;
	let packet = pair.client_conn_mut(client_ch).forge_packet_on(now, id, &frames);
	let second = pair.extra[0].addr;
	pair.server.receive_from(now, None, &packet, second);
	pair.drive();
	let server = pair.server_conn_mut(server_ch);
	assert_eq!(transport_error(server), None);
	assert_eq!(server.paths(), [id]);
}

/// A peer that gives up path IDs before using them gets each back only once it hears this end's
/// reply, so it cannot spend them, and this end's work for each, faster than its round trips
#[test]
fn unused_path_ids_return_once_the_reply_is_heard() {
	let _guard = subscribe();
	// Path 1, unused, given up and answered, returns its credit as path 2
	let (mut pair, client_ch, server_ch) = connected(2, Link::default());
	client_sends(&mut pair, client_ch, &abandon(1, VarInt(0)));
	pair.drive();
	assert_eq!(pair.server_conn_mut(server_ch).local_max_path_id(), Some(PathId(2)));
	client_sends(&mut pair, client_ch, &abandon(2, VarInt(0)));
	pair.drive();
	assert!(!pair.server_conn_mut(server_ch).is_closed());

	// Giving up path 2 before the reply about path 1 is heard spends past the limit
	let (mut pair, client_ch, server_ch) = connected(2, Link::default());
	client_sends(
		&mut pair,
		client_ch,
		&[abandon(1, VarInt(0)), abandon(2, VarInt(0))].concat(),
	);
	assert_eq!(
		transport_error(pair.server_conn_mut(server_ch)),
		Some(TransportErrorCode::PROTOCOL_VIOLATION)
	);
}

/// A path the peer abandons returns its path ID's credit only once the peer acknowledges this
/// end's PATH_ABANDON in reply, so a peer that never does cannot open and abandon paths without end
#[test]
fn abandon_credit_waits_for_the_reply_to_be_heard() {
	let _guard = subscribe();
	let (mut pair, client_ch, server_ch) = connected(2, Link::default());
	let id = open_second(&mut pair, client_ch, server_ch);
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
	assert_eq!(server.unanswered_abandons(), 1);
	pair.to_client.loss = 0.0;
	pair.extra[0].to_client.loss = 0.0;
	keep_busy(&mut pair, client_ch, Duration::from_secs(3));
	let server = pair.server_conn_mut(server_ch);
	assert!(server.local_max_path_id() > Some(max));
	assert_eq!(server.unanswered_abandons(), 0);
	assert!(!server.path_frames_pending());
	assert_eq!(server.path_frames_in_flight(PathId::ZERO), 0);
}

/// An abandoned path keeps its state three probe timeouts after the peer's PATH_ABANDON arrives,
/// however long after this end's it came, for the peer's packets still in flight
#[test]
fn abandoned_path_waits_from_the_peers_abandon() {
	let _guard = subscribe();
	let (mut pair, client_ch, server_ch) = connected(2, Link::default());
	let id = open_second(&mut pair, client_ch, server_ch);
	// The server's reply is lost for a second, more than three probe timeouts
	pair.to_client.loss = 1.0;
	pair.extra[0].to_client.loss = 1.0;
	let now = pair.time;
	pair.client_conn_mut(client_ch).abandon_path(now, id).unwrap();
	keep_busy(&mut pair, client_ch, Duration::from_secs(1));
	assert_eq!(
		pair.client_conn_mut(client_ch).path_state(id),
		Some(State::Abandoned(Reason::Local)),
		"waiting on the reply"
	);
	pair.to_client.loss = 0.0;
	pair.extra[0].to_client.loss = 0.0;
	keep_busy(&mut pair, client_ch, Duration::from_millis(100));
	assert_eq!(
		pair.client_conn_mut(client_ch).path_state(id),
		Some(State::Abandoned(Reason::Local)),
		"kept for the server's late packets"
	);
	keep_busy(&mut pair, client_ch, Duration::from_secs(2));
	assert_eq!(pair.client_conn_mut(client_ch).path_state(id), None, "freed in the end");
}

/// Both ends abandoning the same path at once each free it once the other's PATH_ABANDON arrives
#[test]
fn both_ends_abandon_at_once() {
	let _guard = subscribe();
	let (mut pair, client_ch, server_ch) = connected(2, Link::default());
	let id = open_second(&mut pair, client_ch, server_ch);
	let now = pair.time;
	pair.client_conn_mut(client_ch).abandon_path(now, id).unwrap();
	pair.server_conn_mut(server_ch).abandon_path(now, id).unwrap();
	keep_busy(&mut pair, client_ch, Duration::from_secs(2));
	for conn in both(&mut pair) {
		assert_eq!(conn.path_state(id), None);
		assert!(!conn.is_closed());
		assert_eq!(conn.paths(), [PathId::ZERO]);
		assert_eq!(conn.unanswered_abandons(), 0);
	}
}

/// A peer that abandons the last open path closes the connection with NO_VIABLE_PATH, whether
/// it is path 0 or another, and once it abandoned every other one
#[test]
fn peer_abandoning_the_last_path_closes() {
	let _guard = subscribe();
	let (mut pair, client_ch, server_ch) = connected(2, Link::default());
	client_sends(&mut pair, client_ch, &abandon(0, VarInt(0)));
	assert_eq!(
		transport_error(pair.server_conn_mut(server_ch)),
		Some(TransportErrorCode::NO_VIABLE_PATH)
	);

	let (mut pair, client_ch, server_ch) = connected(2, Link::default());
	open_second(&mut pair, client_ch, server_ch);
	client_sends(
		&mut pair,
		client_ch,
		&[abandon(1, VarInt(0)), abandon(0, VarInt(0))].concat(),
	);
	assert_eq!(
		transport_error(pair.server_conn_mut(server_ch)),
		Some(TransportErrorCode::NO_VIABLE_PATH)
	);
}

/// Once the connection is closed, its paths change no more
#[test]
fn path_changes_after_close_are_refused() {
	let _guard = subscribe();
	let (mut pair, client_ch, server_ch) = connected(3, Link::default());
	let id = open_second(&mut pair, client_ch, server_ch);
	pair.add_path(Local(2));
	let open = to_server(&pair, Local(2));
	let now = pair.time;
	let conn = pair.client_conn_mut(client_ch);
	events(conn);
	conn.close(now, VarInt(0), String::new());
	assert_eq!(conn.abandon_path(now, id), Err(path::Error::ConnectionLost));
	assert_eq!(conn.open_path(now, open), Err(path::Error::ConnectionLost));
	assert_matches!(
		peek(|waiter| conn.poll_path_event(waiter)),
		Poll::Ready(Err(ConnectionError::LocallyClosed { .. }))
	);
	pair.drive();
	let now = pair.time;
	let conn = pair.client_conn_mut(client_ch);
	assert_eq!(conn.poll_timeout(), None, "drained");
	assert_eq!(conn.abandon_path(now, id), Err(path::Error::ConnectionLost));
	assert_eq!(conn.poll_timeout(), None, "no path timer starts again");
}

/// A silent path that heard nothing for its own idle timeout is abandoned at both ends while
/// another carries the connection, which carries on
#[test]
fn silent_path_idles_out() {
	let _guard = subscribe();
	let (mut pair, config) = pair(Some(2), Some(2));
	pair.latency = Duration::from_millis(20);
	let mut config = config;
	config.transport.idle_timeout = Some(Duration::from_secs(5));
	let (client_ch, server_ch) = pair.connect_with(config);
	pair.add_path(SECOND);
	let id = open_second(&mut pair, client_ch, server_ch);
	pair.extra[0].to_server.loss = 1.0;
	pair.extra[0].to_client.loss = 1.0;
	let start = pair.time;
	// Keep path 0 busy enough that the connection itself never idles
	while pair.time < start.saturating_add(Duration::from_secs(15)) {
		pair.client_conn_mut(client_ch).ping();
		pair.drive_bounded();
		pair.time = pair.time.saturating_add(Duration::from_millis(500));
	}
	for conn in both(&mut pair) {
		assert_eq!(conn.path_state(id), None);
		assert!(!conn.is_closed());
		assert!(events(conn).contains(&path::Event {
			id,
			state: State::Abandoned(Reason::TimedOut),
		}));
	}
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
	let open = to_server(&pair, SECOND);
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

/// A quiet path's keep-alive timer runs from when that path was last heard, so packets on another
/// path never move it back into the past, which would fire it again for each of them
#[test]
fn quiet_path_keep_alive_fires_on_its_own_schedule() {
	let _guard = subscribe();
	let (mut pair, config) = pair(Some(2), Some(2));
	pair.latency = Duration::from_millis(20);
	let mut config = config;
	config.transport.idle_timeout = Some(Duration::from_secs(10));
	let (client_ch, server_ch) = pair.connect_with(config);
	pair.add_path(SECOND);
	let id = open_second(&mut pair, client_ch, server_ch);
	// The client hears nothing more on path 1, while path 0 keeps it busy
	pair.extra[0].to_client.loss = 1.0;
	let end = pair.time.saturating_add(Duration::from_secs(8));
	let mut checked = 0;
	while pair.time < end {
		pair.client_conn_mut(client_ch).ping();
		pair.drive_server();
		pair.drive_client();
		let now = pair.time;
		let at = pair.client_conn_mut(client_ch).keep_alive_at(id);
		assert!(at.is_none_or(|at| at > now), "{at:?} at {now:?}");
		checked += 1;
		pair.time = pair.time.saturating_add(Duration::from_millis(50));
	}
	assert!(checked > 100);
	assert!(!pair.client_conn_mut(client_ch).is_closed());
}

// Connection IDs and reset tokens

/// The client issues its second path's CIDs, with their reset tokens, before that path opens:
/// once it does, the server expects a stateless reset on it from the client's second address,
/// not the first path's
#[test]
fn reset_token_follows_its_path() {
	let _guard = subscribe();
	let (mut pair, client_ch, server_ch) = connected(2, Link::default());
	let id = open_second(&mut pair, client_ch, server_ch);
	let token = pair.server_conn_mut(server_ch).reset_token(id).unwrap();
	assert_ne!(Some(token), pair.server_conn_mut(server_ch).reset_token(PathId::ZERO));
	let mut reset = vec![0x40; 64];
	reset[64 - crate::RESET_TOKEN_SIZE..].copy_from_slice(&token);
	let second = pair.extra[0].addr;
	assert!(pair.server.endpoint.is_stateless_reset(second, &reset));
	assert!(!pair.server.endpoint.is_stateless_reset(pair.client.addr, &reset));

	// Abandoned, it expects none, so a reset the client sends for it closes nothing (RFC 10069
	// section 3.4.2)
	let now = pair.time;
	pair.server_conn_mut(server_ch).abandon_path(now, id).unwrap();
	assert_eq!(pair.server_conn_mut(server_ch).reset_token(id), None);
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
	for conn in both(&mut pair) {
		assert_eq!(conn.local_cids(PathId(1)), Some(1), "one per unopened path");
	}
	let id = open_second(&mut pair, client_ch, server_ch);
	keep_busy(&mut pair, client_ch, LIFETIME);
	for conn in both(&mut pair) {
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
	for conn in both(&mut pair) {
		assert!(!conn.is_closed(), "{:?}", conn.error());
		assert_eq!(conn.path_ids_with_cids(), 64);
	}
	assert!(!pair.server_conn_mut(server_ch).is_closed());
}

/// The connection ID frames naming a path ID this end allows but never issued, or issued one,
/// connection ID for: PATH_RETIRE_CONNECTION_ID or PATH_CIDS_BLOCKED past what was issued is
/// refused (RFC 9000 section 19.16, RFC 10069 section 4.7), and up to it taken
#[test]
fn path_cid_frames_past_what_was_issued_are_refused() {
	let _guard = subscribe();
	let retire = |id: u32, sequence: u64| {
		let mut frame = Vec::new();
		RetireConnectionId {
			path: Some(VarInt::from_u32(id)),
			sequence,
		}
		.encode(&mut frame);
		frame
	};
	let blocked = |id: u32, next: u32| {
		let mut frame = Vec::new();
		frame::encode_path_cids_blocked(PathId(id), VarInt::from_u32(next), &mut frame);
		frame
	};
	// The server allows path IDs up to 3 and the client up to 1, so the server issued one CID for
	// path 1 and none for 2 or 3
	let cases = [
		(retire(3, 0), Some(TransportErrorCode::PROTOCOL_VIOLATION)),
		(retire(1, 1), Some(TransportErrorCode::PROTOCOL_VIOLATION)),
		(retire(1, 0), None),
		(blocked(3, 0), None),
		(blocked(3, 1), Some(TransportErrorCode::PROTOCOL_VIOLATION)),
		(blocked(1, 1), None),
		(blocked(1, 2), Some(TransportErrorCode::PROTOCOL_VIOLATION)),
	];
	for (i, (frame, expected)) in cases.iter().enumerate() {
		let (mut pair, config) = pair(Some(4), Some(2));
		let (client_ch, server_ch) = pair.connect_with(config);
		assert_eq!(pair.server_conn_mut(server_ch).local_cids(PathId(1)), Some(1));
		assert_eq!(pair.server_conn_mut(server_ch).local_cids(PathId(3)), None);
		client_sends(&mut pair, client_ch, frame);
		pair.drive();
		assert_eq!(transport_error(pair.server_conn_mut(server_ch)), *expected, "case {i}");
		if expected.is_none() {
			// A retired one is replaced, one for one, while its path is unopened
			assert_eq!(
				pair.server_conn_mut(server_ch).local_cids(PathId(1)),
				Some(1),
				"case {i}"
			);
		}
	}
}

/// A lost PATH_NEW_CONNECTION_ID of a path freed since, or a NEW_TOKEN for an address no open path
/// has, is dropped, not built into a packet with nothing to send
#[test]
fn lost_cids_and_tokens_of_a_gone_path_send_nothing() {
	let _guard = subscribe();
	let (mut pair, client_ch, server_ch) = connected(2, Link::default());
	let id = open_second(&mut pair, client_ch, server_ch);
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
	open_second(&mut pair, client_ch, server_ch);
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
}

// Recovery, keys, and acknowledgement frequency across paths

/// Reordering on the path carrying the data raises that path's packet threshold alone
#[test]
fn reordering_raises_only_its_own_paths_threshold() {
	let _guard = subscribe();
	let (mut pair, client_ch, server_ch) = connected(2, Link::default());
	let id = open_second(&mut pair, client_ch, server_ch);
	pair.client_conn_mut(client_ch).set_data_path(id);
	pair.extra[0].to_server.reorder = 0.05;
	pair.extra[0].to_server.reorder_delay = Duration::from_millis(5);
	transfer(&mut pair, client_ch, server_ch, 500_000, |_| {});
	let client = pair.client_conn_mut(client_ch);
	assert!(client.reordering(id).unwrap() > 3, "{:?}", client.reordering(id));
	assert_eq!(client.reordering(PathId::ZERO), Some(3));
}

/// A key update the client starts on its second path while the server still keeps the keys from
/// before the last one, which ended on path 0, reads with the new keys: that path already carried
/// the current key phase, so its later packets in the other phase can only be the next
#[test]
fn key_update_on_another_path_while_old_keys_kept() {
	let _guard = subscribe();
	let (mut pair, client_ch, server_ch) = connected(2, Link::default());
	let id = open_second(&mut pair, client_ch, server_ch);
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
	pair.client_conn_mut(client_ch).set_data_path(id);
	pair.client_conn_mut(client_ch).ping();
	pair.drive();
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
	assert!(!pair.server_conn_mut(server_ch).is_closed());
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
	let open = path::Open::new(SECOND, server_addr);
	assert_eq!(pair.client_conn_mut(client_ch).open_path(now, open), Ok(PathId(1)));
	pair.client.endpoint_events_only();
	let cid = *pair
		.client
		.path_cids(client_ch, PathId(1))
		.values()
		.next()
		.expect("a connection ID of path 1");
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

/// A NAT rebinding on a path other than path 0 moves that path alone, and the server validates
/// the new address
#[test]
fn rebinding_on_a_second_path() {
	let _guard = subscribe();
	let (mut pair, client_ch, server_ch) = connected(2, Link::default());
	let id = open_second(&mut pair, client_ch, server_ch);
	let moved = SocketAddr::new(Ipv6Addr::LOCALHOST.into(), pair.next_port());
	pair.extra[0].addr = moved;
	pair.client_conn_mut(client_ch).set_data_path(id);
	transfer(&mut pair, client_ch, server_ch, 100_000, |_| {});
	pair.drive();
	let client_addr = pair.client.addr;
	let server = pair.server_conn_mut(server_ch);
	assert_eq!(server.path_remote(id), Some(moved));
	assert_eq!(server.path_remote(PathId::ZERO), Some(client_addr));
	assert_eq!(server.path_state(id), Some(State::Live));
}

/// The server's multipath frames sent to an address a forwarded copy of a packet moved path 0 to,
/// which it then left, go again once it returns to the client's own: here the PATH_ABANDON of
/// another path
#[test]
fn frames_sent_to_a_spurious_address_go_again() {
	let _guard = subscribe();
	let (mut pair, client_ch, server_ch) = connected(2, Link::default());
	let id = open_second(&mut pair, client_ch, server_ch);
	events(pair.client_conn_mut(client_ch));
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
	// The server abandons path 1 before it reads the copy, so its PATH_ABANDON rides path 0 to the
	// spurious address
	let now = pair.time;
	pair.server_conn_mut(server_ch).abandon_path(now, id).unwrap();
	pair.drive_server();
	let server = pair.server_conn_mut(server_ch);
	assert_eq!(server.path_remote(PathId::ZERO), Some(spurious));
	assert!(server.path_frames_in_flight(PathId::ZERO) > 0);
	// The client's own next packet returns the server to its address
	pair.client.inbound.clear();
	pair.client_conn_mut(client_ch).ping();
	pair.drive();
	let client_addr = pair.client.addr;
	assert_eq!(
		pair.server_conn_mut(server_ch).path_remote(PathId::ZERO),
		Some(client_addr)
	);
	assert!(
		events(pair.client_conn_mut(client_ch)).contains(&path::Event {
			id,
			state: State::Abandoned(Reason::Remote(TransportErrorCode::APPLICATION_ABANDON_PATH)),
		}),
		"the client heard the PATH_ABANDON"
	);
	keep_busy(&mut pair, client_ch, Duration::from_secs(1));
	let server = pair.server_conn_mut(server_ch);
	assert_eq!(server.path_frames_in_flight(PathId::ZERO), 0);
	assert_eq!(server.unanswered_abandons(), 0);
}

/// An ACK_FREQUENCY governs every path's acknowledgements: one the peer sends sets the thresholds
/// of each open path, and of one opened later
#[test]
fn ack_frequency_governs_every_path() {
	let _guard = subscribe();
	let (mut pair, client_ch, server_ch) = connected(3, Link::default());
	let id = open_second(&mut pair, client_ch, server_ch);
	let mut frame = Vec::new();
	AckFrequency {
		sequence: VarInt(0),
		ack_eliciting_threshold: VarInt(9),
		request_max_ack_delay: VarInt(25_000),
		reordering_threshold: VarInt(5),
	}
	.encode(&mut frame);
	client_sends(&mut pair, client_ch, &frame);
	pair.drive();
	let server = pair.server_conn_mut(server_ch);
	assert_eq!(transport_error(server), None);
	assert_eq!(server.ack_thresholds(PathId::ZERO), Some((9, 5)));
	assert_eq!(server.ack_thresholds(id), Some((9, 5)));

	pair.add_path(Local(2));
	let open = to_server(&pair, Local(2));
	let now = pair.time;
	let third = pair.client_conn_mut(client_ch).open_path(now, open).unwrap();
	pair.drive();
	assert_eq!(pair.server_conn_mut(server_ch).ack_thresholds(third), Some((9, 5)));
}

// Frames naming a path an end does not hold

/// RFC 10069's frames naming a path ID past a limit of four are refused (section 4), and those
/// naming one within it but unopened are not
#[test]
fn refuses_a_path_past_a_limit_of_four() {
	let _guard = subscribe();
	let mut ranges = ArrayRangeSet::new();
	ranges.insert(0..1);
	let past = |id: u32| -> [Vec<u8>; 5] {
		let mut ack = Vec::new();
		PathAck::encode(PathId(id), 0, &ranges, None, &mut ack);
		let mut retire = Vec::new();
		RetireConnectionId {
			path: Some(VarInt::from_u32(id)),
			sequence: 0,
		}
		.encode(&mut retire);
		let mut blocked = Vec::new();
		frame::encode_path_cids_blocked(PathId(id), VarInt(0), &mut blocked);
		[ack, abandon(id, VarInt(0)), new_cid(id, 0), retire, blocked]
	};
	for (i, frame) in past(4).iter().enumerate() {
		let (mut pair, client_ch, server_ch) = connected(4, Link::default());
		client_sends(&mut pair, client_ch, frame);
		assert_eq!(
			transport_error(pair.server_conn_mut(server_ch)),
			Some(TransportErrorCode::PROTOCOL_VIOLATION),
			"frame {i}"
		);
	}
	// Path 3 is within the limit: an unopened path's PATH_ACK acknowledges nothing this end sent,
	// and so is refused, while the rest are taken
	for (i, frame) in past(3).iter().enumerate() {
		let (mut pair, client_ch, server_ch) = connected(4, Link::default());
		client_sends(&mut pair, client_ch, frame);
		let expected = (i == 0).then_some(TransportErrorCode::PROTOCOL_VIOLATION);
		assert_eq!(transport_error(pair.server_conn_mut(server_ch)), expected, "frame {i}");
	}
}

/// A PATH_ABANDON of every kind of path ID: an open one is answered and freed; a second of the same
/// path, now abandoned, changes nothing; an unused one is spent, after which its frames are
/// ignored; and one of a freed path is ignored (RFC 10069 sections 3.4 and 4)
#[test]
fn abandons_of_every_kind_of_path_id() {
	let _guard = subscribe();
	let (mut pair, client_ch, server_ch) = connected(4, Link::default());
	let id = open_second(&mut pair, client_ch, server_ch);

	// Open, then again while abandoned
	client_sends(&mut pair, client_ch, &abandon(1, VarInt(7)));
	assert_eq!(
		pair.server_conn_mut(server_ch).path_state(id),
		Some(State::Abandoned(Reason::Remote(TransportErrorCode::from_varint(
			VarInt(7)
		))))
	);
	client_sends(&mut pair, client_ch, &abandon(1, VarInt(7)));
	assert_eq!(transport_error(pair.server_conn_mut(server_ch)), None);
	pair.drive();
	keep_busy(&mut pair, client_ch, Duration::from_secs(1));
	for conn in both(&mut pair) {
		assert_eq!(conn.path_state(id), None, "freed");
	}

	// Unused: spent, and its later frames ignored, a PATH_ACK of it among them
	client_sends(&mut pair, client_ch, &abandon(3, VarInt(0)));
	let mut ranges = ArrayRangeSet::new();
	ranges.insert(0..1);
	let mut later = new_cid(3, 0);
	PathAck::encode(PathId(3), 0, &ranges, None, &mut later);
	later.extend(abandon(3, VarInt(0)));
	client_sends(&mut pair, client_ch, &later);
	let server = pair.server_conn_mut(server_ch);
	assert_eq!(transport_error(server), None);
	assert!(!server.has_remote_cid(PathId(3)));
	assert_eq!(server.local_cids(PathId(3)), None);

	// Freed
	client_sends(&mut pair, client_ch, &abandon(1, VarInt(0)));
	pair.drive();
	for conn in both(&mut pair) {
		assert!(!conn.is_closed(), "{:?}", conn.error());
	}
}

/// The connection ID frames naming a path ID this end allows that no path holds yet: the peer's
/// connection IDs are kept for opening it, a retirement of one this end never issued is refused,
/// and a PATH_CIDS_BLOCKED at the first sequence is taken
#[test]
fn cid_frames_for_an_unopened_path_id() {
	let _guard = subscribe();
	let (mut pair, client_ch, server_ch) = connected(4, Link::default());
	client_sends(&mut pair, client_ch, &[new_cid(3, 0), new_cid(3, 1)].concat());
	let mut blocked = Vec::new();
	frame::encode_path_cids_blocked(PathId(3), VarInt(0), &mut blocked);
	client_sends(&mut pair, client_ch, &blocked);
	let server = pair.server_conn_mut(server_ch);
	assert_eq!(transport_error(server), None);
	assert!(server.has_remote_cid(PathId(3)));
	assert_eq!(server.path_state(PathId(3)), None);
	assert_eq!(
		server.path_remote(PathId(3)),
		None,
		"no address, so no reset token registered"
	);

	let mut retire = Vec::new();
	RetireConnectionId {
		path: Some(VarInt(3)),
		sequence: 5,
	}
	.encode(&mut retire);
	client_sends(&mut pair, client_ch, &retire);
	assert_eq!(
		transport_error(pair.server_conn_mut(server_ch)),
		Some(TransportErrorCode::PROTOCOL_VIOLATION)
	);
}

/// RFC 9000 section 9.1 counts NEW_CONNECTION_ID as a probing frame, but not RFC 10069's
/// PATH_NEW_CONNECTION_ID: a packet carrying only one from a new address on an open path moves
/// that path there, while one carrying only a NEW_CONNECTION_ID leaves path 0 where it is
#[test]
fn path_new_connection_id_is_not_probing() {
	let _guard = subscribe();
	let (mut pair, client_ch, server_ch) = connected(2, Link::default());
	let id = open_second(&mut pair, client_ch, server_ch);
	let elsewhere = SocketAddr::new(Ipv6Addr::LOCALHOST.into(), pair.next_port());

	// Within the limit, which one past it would break
	let mut plain = Vec::new();
	NewConnectionId {
		path: None,
		sequence: 3,
		retire_prior_to: 0,
		id: ConnectionId::new(&[0xee; 8]),
		reset_token: [0xcd; crate::RESET_TOKEN_SIZE].into(),
	}
	.encode(&mut plain);
	let now = pair.time;
	let packet = pair
		.client_conn_mut(client_ch)
		.forge_packet_on(now, PathId::ZERO, &plain);
	pair.server.receive_from(now, None, &packet, elsewhere);
	pair.drive_server();
	let client_addr = pair.client.addr;
	let server = pair.server_conn_mut(server_ch);
	assert_eq!(transport_error(server), None);
	assert_eq!(server.path_remote(PathId::ZERO), Some(client_addr), "probing");

	let now = pair.time;
	let packet = pair.client_conn_mut(client_ch).forge_packet_on(now, id, &new_cid(1, 3));
	pair.server.receive_from(now, None, &packet, elsewhere);
	pair.drive_server();
	let server = pair.server_conn_mut(server_ch);
	assert_eq!(transport_error(server), None);
	assert_eq!(server.path_remote(id), Some(elsewhere), "non-probing");
	assert_eq!(server.path_remote(PathId::ZERO), Some(client_addr));
}

/// A PATH_ACK_RECEIVE_TIMESTAMPS of another path is held to the receive timestamps this end asked
/// for, as path 0's is: refused at an end that asked for none, taken at one that did
#[test]
fn path_ack_receive_timestamps_of_another_path() {
	let _guard = subscribe();
	for limit in [0, 4] {
		let mut server_config = server_config();
		server_config.transport.max_paths = NonZeroU8::new(2);
		server_config.transport.receive_timestamps = NonZeroU32::new(limit);
		let mut pair = Pair::new(Default::default(), server_config);
		pair.latency = Duration::from_millis(20);
		let mut config = client_config();
		config.transport.max_paths = NonZeroU8::new(2);
		let (client_ch, server_ch) = pair.connect_with(config);
		pair.add_path(SECOND);
		let id = open_second(&mut pair, client_ch, server_ch);

		let mut ranges = ArrayRangeSet::new();
		ranges.insert(0..1);
		let mut frame = Vec::new();
		PathAck::encode_receive_timestamps(id, 0, &ranges, None, [(0, 1000)].into_iter(), &mut frame);
		client_sends(&mut pair, client_ch, &frame);
		let expected = (limit == 0).then_some(TransportErrorCode::PROTOCOL_VIOLATION);
		assert_eq!(
			transport_error(pair.server_conn_mut(server_ch)),
			expected,
			"limit {limit}"
		);
	}
}

/// A server that abandons path 0 before the client's handshake is confirmed, which only path 0
/// can finish, is refused, while the client holds another path open
#[test]
fn path_zero_abandoned_before_confirmation_is_refused() {
	let _guard = subscribe();
	let (mut pair, config) = pair(Some(2), Some(2));
	pair.add_path(SECOND);
	let server_addr = pair.server.addr;
	let client_ch = pair.begin_connect(config);
	pair.drive_client();
	pair.drive_server();
	let now = pair.time;
	// The client completes the handshake from the server's flight, but drops what confirms it
	pair.client.receive_only(now, server_addr);
	pair.client.inbound.clear();
	let open = path::Open::new(SECOND, server_addr);
	assert_eq!(pair.client_conn_mut(client_ch).open_path(now, open), Ok(PathId(1)));
	let server_ch = *pair.server.connections.keys().next().unwrap();
	let packet = pair
		.server_conn_mut(server_ch)
		.forge_packet(now, SpaceId::Data, &abandon(0, VarInt(0)));
	assert!(peek(|waiter| pair.client_conn_mut(client_ch).poll_handshake_confirmed(waiter)).is_pending());
	pair.client.inbound.push_back((now, None, packet.as_slice().into()));
	pair.client.receive_only(now, server_addr);
	let client = pair.client_conn_mut(client_ch);
	assert_eq!(transport_error(client), Some(TransportErrorCode::PROTOCOL_VIOLATION));
	pair.drive();
}

/// A path the client opens before the handshake is confirmed sends nothing until it is, even once
/// it holds a connection ID of the server's: only path 0 has the handshake's packet number spaces
/// to send in, and only it carries the handshake's packets (RFC 9000 section 9)
#[test]
fn nothing_goes_out_on_another_path_before_confirmation() {
	let _guard = subscribe();
	let (mut pair, config) = pair(Some(2), Some(2));
	pair.add_path(SECOND);
	let server_addr = pair.server.addr;
	let client_ch = pair.begin_connect(config);
	pair.drive_client();
	pair.drive_server();
	let now = pair.time;
	pair.client.receive_only(now, server_addr);
	let server_ch = *pair.server.connections.keys().next().unwrap();
	// A connection ID for path 1 reaches the client ahead of the HANDSHAKE_DONE
	let packet = pair
		.server_conn_mut(server_ch)
		.forge_packet(now, SpaceId::Data, &new_cid(1, 0));
	pair.client.inbound.push_back((now, None, packet.as_slice().into()));
	pair.client.receive_only(now, server_addr);
	let client = pair.client_conn_mut(client_ch);
	assert!(peek(|waiter| client.poll_handshake_confirmed(waiter)).is_pending());
	assert!(client.has_remote_cid(PathId(1)));
	let open = path::Open::new(SECOND, server_addr);
	assert_eq!(client.open_path(now, open), Ok(PathId(1)));
	// What the client sent on path 1, before the pair routes it
	let now = pair.time;
	pair.client.drive_outgoing(now);
	assert!(pair.client.outbound_on.is_empty(), "sent on path 1 before confirmation");
	let now = pair.time;
	pair.client_conn_mut(client_ch).close(now, VarInt(42), String::new());
	// What the client sent on path 1, before the pair routes it
	let now = pair.time;
	pair.client.drive_outgoing(now);
	assert!(pair.client.outbound_on.is_empty(), "sent on path 1 before confirmation");
	// The close goes on path 0, with the Finished ahead of it
	pair.drive();
	let server_ch = *pair.server.connections.keys().next().unwrap();
	assert_matches!(
		pair.server_conn_mut(server_ch).error(),
		Some(ConnectionError::ApplicationClosed(close)) if close.error_code == VarInt(42)
	);
}

/// A client that closes with a path open but not yet sending, before the handshake is confirmed,
/// sends its close on path 0 with the Finished ahead of it, and nothing on the other path
#[test]
fn close_before_confirmation_with_another_path_open() {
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
	assert!(peek(|waiter| client.poll_handshake_confirmed(waiter)).is_pending());
	let open = path::Open::new(SECOND, server_addr);
	assert_eq!(client.open_path(now, open), Ok(PathId(1)));
	client.close(now, VarInt(42), String::new());
	// What the client sent on path 1, before the pair routes it
	let now = pair.time;
	pair.client.drive_outgoing(now);
	assert!(pair.client.outbound_on.is_empty(), "nothing on the other path");
	pair.drive();
	let server_ch = *pair.server.connections.keys().next().unwrap();
	assert_matches!(
		pair.server_conn_mut(server_ch).error(),
		Some(ConnectionError::ApplicationClosed(close)) if close.error_code == VarInt(42)
	);
}

// What a peer can make an end hold

/// A peer that opens and abandons paths for many rounds, retires connection IDs, and gives up path
/// IDs it never used leaves neither end holding more paths, path IDs with connection IDs, retired
/// ID ranges, unanswered PATH_ABANDONs, or queued retirements than the path limit allows
#[test]
fn churn_stays_within_the_path_limit() {
	let _guard = subscribe();
	const PATHS: usize = 4;
	let (mut pair, client_ch, server_ch) = connected(PATHS as u8, Link::default());
	let check = |pair: &mut Pair, round: usize| {
		for conn in both(pair) {
			assert!(!conn.is_closed(), "round {round}: {:?}", conn.error());
			assert!(conn.paths().len() <= PATHS, "round {round}: {:?}", conn.paths());
			assert!(conn.path_ids_with_cids() <= PATHS, "round {round}");
			let (_, unspent) = conn.retired_path_ids();
			assert!(unspent <= PATHS, "round {round}: {unspent} unspent path IDs");
			assert!(conn.unanswered_abandons() <= PATHS as u64, "round {round}");
			assert!(conn.queued_retirements() <= 50 * PATHS, "round {round}");
		}
		for end in [&pair.client, &pair.server] {
			assert!(end.endpoint.known_other_paths() <= PATHS, "round {round}");
		}
	};
	for round in 0..24 {
		let local = Local(round as u32 + 2);
		pair.add_path(local);
		let open = to_server(&pair, local);
		let now = pair.time;
		if let Ok(id) = pair.client_conn_mut(client_ch).open_path(now, open) {
			keep_busy(&mut pair, client_ch, Duration::from_millis(300));
			check(&mut pair, round);
			let now = pair.time;
			// Either end abandons it, or the client abandons path 0's successor when it can
			let _ = match round % 3 {
				0 => pair.client_conn_mut(client_ch).abandon_path(now, id),
				1 => pair.server_conn_mut(server_ch).abandon_path(now, id),
				_ => {
					let data = pair.client_conn_mut(client_ch).data_path_id();
					pair.client_conn_mut(client_ch).abandon_path(now, data)
				}
			};
		}
		// The client gives up the highest path ID the server allows that no path holds, which it
		// then never opens
		if round % 4 == 3
			&& let Some(max) = pair.server_conn_mut(server_ch).local_max_path_id()
			&& !pair.server_conn_mut(server_ch).paths().contains(&max)
			&& pair.client_conn_mut(client_ch).path_state(max).is_none()
		{
			client_sends(&mut pair, client_ch, &abandon(max.0, VarInt(0)));
		}
		keep_busy(&mut pair, client_ch, Duration::from_secs(1));
		check(&mut pair, round);
	}
	assert!(
		pair.server_conn_mut(server_ch).retired_path_ids().0 >= 10,
		"path IDs churned"
	);
}
