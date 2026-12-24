//! What a peer can make an end queue of the connection ID frames it owes: retirements of the
//! peer's connection IDs, and NEW_CONNECTION_IDs replacing those the peer retired, on one path and
//! on the many-path route, while this end cannot send

use std::num::NonZeroU8;

use super::*;
use crate::{
	TransportErrorCode,
	coding::BufMutExt,
	frame::{self, NewConnectionId, RetireConnectionId},
	path::Id as PathId,
	range_set::ArrayRangeSet,
};

/// The path limits each test runs at: one path, and the many-path route at four
const ROUTES: [Option<u8>; 2] = [None, Some(4)];

/// Retirements queued per path the connection may keep before it closes
const CAP: usize = 50;

/// A connected pair whose ends keep up to `paths` paths, `None` to refuse multipath
fn connected(paths: Option<u8>) -> (Pair, ConnectionHandle, ConnectionHandle) {
	let mut server_config = server_config();
	server_config.transport.max_paths = paths.and_then(NonZeroU8::new);
	// The tests forge ACKs over ranges of sent numbers, so none may be a skipped one.
	server_config.transport.deterministic_packet_numbers = true;
	let mut pair = Pair::new(Default::default(), server_config);
	let mut client_config = client_config();
	client_config.transport.max_paths = paths.and_then(NonZeroU8::new);
	let (client_ch, server_ch) = pair.connect_with(client_config);
	pair.drive();
	(pair, client_ch, server_ch)
}

/// A NEW_CONNECTION_ID of the client's for path 0
fn new_cid(sequence: u64, retire_prior_to: u64) -> Vec<u8> {
	let mut frame = Vec::new();
	NewConnectionId {
		path: None,
		sequence,
		retire_prior_to,
		id: ConnectionId::new(&sequence.to_be_bytes()),
		reset_token: [0xcd; crate::RESET_TOKEN_SIZE].into(),
	}
	.encode(&mut frame);
	frame
}

/// A RETIRE_CONNECTION_ID of the server's path 0 connection ID numbered `sequence`
fn retire(sequence: u64) -> Vec<u8> {
	let mut frame = Vec::new();
	RetireConnectionId { path: None, sequence }.encode(&mut frame);
	frame
}

/// Deliver `frames` to the server in a 1-RTT packet of the client's from `from`, letting the server
/// take it and get the connection IDs it asks for, but not send
fn client_sends_from(pair: &mut Pair, client_ch: ConnectionHandle, frames: &[u8], from: SocketAddr) {
	let now = pair.time;
	let packet = pair.client_conn_mut(client_ch).forge_packet(now, SpaceId::Data, frames);
	pair.server.receive_from(now, None, &packet, from);
	let client = pair.client.addr;
	pair.server.receive_without_sending(now, client);
}

/// Whether `conn` is open, or closed only for queueing too many retirements
fn open_or_over_the_cap(conn: &mut Connection) -> bool {
	match conn.error() {
		None => true,
		Some(ConnectionError::TransportError(err)) => {
			assert_eq!(err.code, TransportErrorCode::CONNECTION_ID_LIMIT_ERROR, "{err:?}");
			false
		}
		Some(err) => panic!("closed with {err:?}"),
	}
}

/// A peer that migrates again and again while this end cannot send, issuing a connection ID each
/// time for this end to switch to, leaves the retirements queued within the cap, or closes the
/// connection for passing it
#[test]
fn migrations_while_blocked_stay_within_the_cap() {
	let _guard = subscribe();
	for paths in ROUTES {
		let (mut pair, client_ch, server_ch) = connected(paths);
		let cap = CAP * usize::from(paths.unwrap_or(1));
		assert_eq!(pair.server_conn_mut(server_ch).queued_retirements(), 0);
		// The server switched to the client's sequence 1, and holds up to 4
		let mut closed = false;
		for round in 0..cap as u64 * 2 {
			pair.time = pair.time.saturating_add(Duration::from_millis(1));
			let mut frames = new_cid(5 + round, 0);
			frames.write(FrameType::PING);
			let from = SocketAddr::new(Ipv6Addr::LOCALHOST.into(), pair.next_port());
			client_sends_from(&mut pair, client_ch, &frames, from);
			let server = pair.server_conn_mut(server_ch);
			assert!(server.queued_retirements() <= cap, "{paths:?} round {round}");
			if !open_or_over_the_cap(server) {
				closed = true;
				break;
			}
		}
		assert!(closed, "{paths:?}: passing the cap closes");
	}
}

/// A peer resending NEW_CONNECTION_IDs this end already retired leaves one queued retirement each
#[test]
fn stale_new_cids_queue_each_retirement_once() {
	let _guard = subscribe();
	for paths in ROUTES {
		let (mut pair, client_ch, server_ch) = connected(paths);
		let client = pair.client.addr;
		// Retire all but the newest, then resend each retired one, three times over
		client_sends_from(&mut pair, client_ch, &new_cid(5, 5), client);
		for _ in 0..3 {
			let stale = (0..5).flat_map(|sequence| new_cid(sequence, 0)).collect::<Vec<_>>();
			client_sends_from(&mut pair, client_ch, &stale, client);
		}
		let server = pair.server_conn_mut(server_ch);
		assert!(!server.is_closed(), "{paths:?}: {:?}", server.error());
		assert_eq!(server.queued_retirements(), 5, "{paths:?}: sequences 0 to 4");
	}
}

/// A peer that retires this end's connection IDs before they are sent, never acknowledging, leaves
/// the NEW_CONNECTION_IDs queued within its limit
#[test]
fn retirements_before_sending_keep_new_cids_within_the_limit() {
	let _guard = subscribe();
	for paths in ROUTES {
		let (mut pair, client_ch, server_ch) = connected(paths);
		let client = pair.client.addr;
		let server = pair.server_conn_mut(server_ch);
		let limit = server.local_cids(PathId::ZERO).unwrap();
		assert_eq!(server.queued_new_cids(), 0);
		// The client sends to sequence 0, and retires all the rest each round
		let mut issued = limit;
		for round in 0..100 {
			let frames = (issued - (limit - 1)..issued).flat_map(retire).collect::<Vec<_>>();
			client_sends_from(&mut pair, client_ch, &frames, client);
			let server = pair.server_conn_mut(server_ch);
			assert!(!server.is_closed(), "{paths:?} round {round}: {:?}", server.error());
			assert_eq!(server.local_cids(PathId::ZERO), Some(limit), "{paths:?} round {round}");
			assert!(
				server.queued_new_cids() as u64 <= limit,
				"{paths:?} round {round}: {} queued",
				server.queued_new_cids()
			);
			issued += limit - 1;
		}
	}
}

/// A peer that retires this end's connection IDs just after they are sent, while the packets
/// carrying them are lost, leaves the NEW_CONNECTION_IDs queued within its limit when the loss is
/// declared, the server never getting to send
#[test]
fn retirements_of_lost_new_cids_keep_them_within_the_limit() {
	let _guard = subscribe();
	for paths in ROUTES {
		let (mut pair, client_ch, server_ch) = connected(paths);
		let client = pair.client.addr;
		let server = pair.server_conn_mut(server_ch);
		let limit = server.local_cids(PathId::ZERO).unwrap();
		let mut issued = limit;
		let mut lost = 0;
		for round in 0..100 {
			// The client retires all but sequence 0, which it sends to, and the server sends their
			// replacements into a loss, then three PINGs the client hears
			let frames = (issued - (limit - 1)..issued).flat_map(retire).collect::<Vec<_>>();
			client_sends_from(&mut pair, client_ch, &frames, client);
			issued += limit - 1;
			let now = pair.time;
			pair.server.drive_outgoing(now);
			pair.server.outbound.clear();
			for _ in 0..3 {
				pair.server_conn_mut(server_ch).ping();
				pair.server.drive_outgoing(now);
			}
			let server = pair.server.addr;
			for (_, packet) in pair.server.outbound.drain(..) {
				pair.client.inbound.push_back((now, None, packet.as_ref().into()));
			}
			pair.client.drive(now, server);
			// It retires the replacements, then its ACK of the PINGs declares them lost
			let frames = (issued - (limit - 1)..issued).flat_map(retire).collect::<Vec<_>>();
			let packet = pair
				.client_conn_mut(client_ch)
				.forge_packet(now, SpaceId::Data, &frames);
			pair.server.receive_from(now, None, &packet, client);
			for (_, ack) in pair.client.outbound.drain(..) {
				pair.server.receive_from(now, None, &ack, client);
			}
			pair.server.receive_without_sending(now, client);
			issued += limit - 1;
			let server = pair.server_conn_mut(server_ch);
			assert!(!server.is_closed(), "{paths:?} round {round}: {:?}", server.error());
			assert!(
				server.queued_new_cids() as u64 <= limit,
				"{paths:?} round {round}: {} queued",
				server.queued_new_cids()
			);
			assert!(
				server.stats().path.lost_packets > lost,
				"{paths:?} round {round}: a loss"
			);
			lost = server.stats().path.lost_packets;
		}
	}
}

/// A retirement in flight when a stale NEW_CONNECTION_ID queues it again, whose packet is then lost,
/// is queued once
#[test]
fn a_lost_retirement_queued_again_is_queued_once() {
	let _guard = subscribe();
	for paths in ROUTES {
		let (mut pair, client_ch, server_ch) = connected(paths);
		let client = pair.client.addr;
		// The server retires sequences 0 to 4, and sends the retirements into a loss
		client_sends_from(&mut pair, client_ch, &new_cid(5, 5), client);
		let now = pair.time;
		pair.server.drive_outgoing(now);
		pair.server.outbound.clear();
		assert_eq!(pair.server_conn_mut(server_ch).queued_retirements(), 0, "{paths:?}");
		// Then three PINGs, which the client hears
		let (first, _) = pair.server_conn_mut(server_ch).packet_numbers(SpaceId::Data);
		for _ in 0..3 {
			pair.server_conn_mut(server_ch).ping();
			let now = pair.time;
			pair.server.drive_outgoing(now);
			pair.server.outbound.clear();
		}
		let (next, _) = pair.server_conn_mut(server_ch).packet_numbers(SpaceId::Data);
		// Stale copies queue the retirements again, and an ACK of the PINGs declares the packet
		// carrying them lost, which queues them once more
		let mut frames = (0..5).flat_map(|sequence| new_cid(sequence, 0)).collect::<Vec<_>>();
		let mut ranges = ArrayRangeSet::new();
		ranges.insert(first..next);
		frame::Ack::encode(0, &ranges, None, false, &mut frames);
		client_sends_from(&mut pair, client_ch, &frames, client);
		let server = pair.server_conn_mut(server_ch);
		assert!(!server.is_closed(), "{paths:?}: {:?}", server.error());
		assert!(server.stats().path.lost_packets > 0, "{paths:?}: the loss was declared");
		assert_eq!(server.queued_retirements(), 5, "{paths:?}: each once");
	}
}

/// A connection ID retires once: the endpoint hears of the retirement, not of its repeats
#[test]
fn a_repeated_retirement_queues_no_endpoint_event() {
	let _guard = subscribe();
	for paths in ROUTES {
		let (mut pair, client_ch, server_ch) = connected(paths);
		let now = pair.time;
		let client = pair.client.addr;
		let frames = retire(1).repeat(10);
		// In one packet, then in another
		for expected in [1, 0] {
			let packet = pair
				.client_conn_mut(client_ch)
				.forge_packet(now, SpaceId::Data, &frames);
			pair.server.receive_from(now, None, &packet, client);
			pair.server.receive_only(now, client);
			let server = pair.server_conn_mut(server_ch);
			let events = std::iter::from_fn(|| server.poll_endpoint_events()).count();
			assert_eq!(events, expected, "{paths:?}");
			assert!(!server.is_closed(), "{paths:?}: {:?}", server.error());
		}
	}
}
