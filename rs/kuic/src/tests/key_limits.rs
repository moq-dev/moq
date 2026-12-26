//! When a key may be updated, and how many packets one may seal (RFC 9001 section 6)

use super::*;

/// AES-GCM's confidentiality limit (RFC 9001 section 6.6), which every handshake here negotiates
const LIMIT: u64 = 1 << 23;

fn error_code(conn: &mut Connection) -> Option<TransportErrorCode> {
	match conn.error()? {
		ConnectionError::TransportError(err) => Some(err.code),
		ConnectionError::ConnectionClosed(close) => Some(close.error_code),
		err => panic!("closed with {err:?}"),
	}
}

/// A client that has yet to hear HANDSHAKE_DONE starts no key update, however much of its first
/// key phase it has used, and may once it hears it
#[test]
fn client_updates_keys_only_once_confirmed() {
	let _guard = subscribe();
	let mut pair = Pair::default();
	pair.latency = Duration::from_millis(50);
	let client = pair.begin_connect(client_config());
	while !is_connected(pair.client_conn_mut(client)) {
		assert!(pair.step());
	}
	let conn = pair.client_conn_mut(client);
	assert!(!is_confirmed(conn));
	assert!(!conn.force_key_update());

	// Past the longest first key phase, which every packet then tries to update
	*conn.sent_with_keys(SpaceId::Data) = 1000;
	let phase = conn.key_phase();
	let stream = pair.client_streams(client).open(Dir::Uni, Default::default()).unwrap();
	pair.client_send(client, stream).write(&mut &[7; 5000][..]).unwrap();
	pair.drive_client();
	let conn = pair.client_conn_mut(client);
	assert!(!is_confirmed(conn));
	assert!(*conn.sent_with_keys(SpaceId::Data) > 1000, "still sends 1-RTT packets");
	assert_eq!(conn.key_phase(), phase);

	while !is_confirmed(pair.client_conn_mut(client)) {
		assert!(pair.step());
	}
	pair.client_conn_mut(client).ping();
	pair.drive();
	let server = pair.server.assert_accept();
	assert_ne!(
		pair.client_conn_mut(client).key_phase(),
		phase,
		"updated once confirmed"
	);
	assert_eq!(pair.client_conn_mut(client).error(), None);
	assert_eq!(pair.server_conn_mut(server).error(), None);
}

/// A server that updated its keys and has yet to hear the client follow, so it cannot update again,
/// with `sent` packets sealed since
fn stuck_update(sent: u64) -> (Pair, ConnectionHandle, ConnectionHandle) {
	let mut config = server_config();
	config.transport.deterministic_packet_numbers = true;
	let mut pair = Pair::new(Default::default(), config);
	let (client, server) = pair.connect();
	let conn = pair.server_conn_mut(server);
	assert!(conn.force_key_update());
	*conn.sent_with_keys(SpaceId::Data) = sent;
	assert!(!conn.force_key_update());
	(pair, client, server)
}

/// 1-RTT keys that cannot update seal exactly as many packets as the limit allows, amid a train of
/// data, and the last one tells the peer why the connection closed
#[test]
fn stuck_1rtt_keys_close_at_the_limit() {
	let _guard = subscribe();
	for left in 1..=6 {
		let (mut pair, client, server) = stuck_update(LIMIT - left);
		let (first, _) = pair.server_conn_mut(server).packet_numbers(SpaceId::Data);
		let stream = pair.server_streams(server).open(Dir::Uni, Default::default()).unwrap();
		pair.server_send(server, stream).write(&mut &[7; 50_000][..]).unwrap();
		pair.drive_server();
		let conn = pair.server_conn_mut(server);
		assert_eq!(error_code(conn), Some(TransportErrorCode::AEAD_LIMIT_REACHED));
		assert_eq!(*conn.sent_with_keys(SpaceId::Data), LIMIT);
		assert_eq!(conn.packet_numbers(SpaceId::Data).0, first + left);
		assert!(!conn.owes_close());

		// Another packet asks for another close, which the keys may not seal
		pair.client_conn_mut(client).ping();
		pair.client.drive_outgoing(pair.time);
		let at = pair.time;
		let packets: Vec<_> = pair.client.outbound.drain(..).collect();
		assert!(!packets.is_empty());
		for (_, packet) in packets {
			pair.server.inbound.push_back((at, None, packet.as_ref().into()));
		}
		let heard = pair.client.inbound.len();
		pair.drive_server();
		assert_eq!(pair.client.inbound.len(), heard, "sent past the limit");
		assert!(pair.server_conn_mut(server).is_drained());

		pair.drive();
		assert_eq!(
			error_code(pair.client_conn_mut(client)),
			Some(TransportErrorCode::AEAD_LIMIT_REACHED)
		);
	}
}

/// Keys at or past the limit, as a skipped packet number can leave 1-RTT ones, seal nothing
#[test]
fn spent_1rtt_keys_seal_nothing() {
	let _guard = subscribe();
	for sent in [LIMIT, LIMIT + 1] {
		let (mut pair, _, server) = stuck_update(sent);
		pair.server_conn_mut(server).ping();
		pair.drive_server();
		assert!(pair.client.inbound.is_empty());
		let conn = pair.server_conn_mut(server);
		assert_eq!(error_code(conn), Some(TransportErrorCode::AEAD_LIMIT_REACHED));
		assert_eq!(*conn.sent_with_keys(SpaceId::Data), sent);
		assert!(conn.is_drained());
	}
}

/// Initial and Handshake keys, which never update, seal no more packets than the limit allows
/// either: the last carries the close, and none follows
#[test]
fn handshake_keys_stop_at_the_limit() {
	let _guard = subscribe();
	for space in [SpaceId::Initial, SpaceId::Handshake] {
		for left in [1, 0] {
			let mut pair = Pair::default();
			// The client's first flight is lost while its Initial keys are under test
			pair.to_server.loss = if space == SpaceId::Initial { 1.0 } else { 0.0 };
			let client = pair.begin_connect(client_config());
			*pair.client_conn_mut(client).sent_with_keys(space) = LIMIT - left;
			let mut most = 0;
			for _ in 0..100 {
				most = most.max(*pair.client_conn_mut(client).sent_with_keys(space));
				if !pair.step() {
					break;
				}
			}
			assert_eq!(most, LIMIT, "{space:?} with {left} left");
			assert_eq!(
				error_code(pair.client_conn_mut(client)),
				Some(TransportErrorCode::AEAD_LIMIT_REACHED),
				"{space:?} with {left} left"
			);
		}
	}
}
