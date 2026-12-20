//! A peer that keeps eliciting ACKs but acknowledges none of ours: the packet-number distance it
//! leaves unacknowledged closes the connection before it outgrows the 4-byte encoding

use super::*;

/// A server that closes once `limit` packets go unacknowledged
fn pair(limit: u64) -> (Pair, ConnectionHandle, ConnectionHandle) {
	let mut config = server_config();
	config.transport.deterministic_packet_numbers = true;
	config.transport.max_unacked_distance = limit;
	let (mut pair, client, server) = settled_pair(Pair::new(Default::default(), config));
	pair.latency = Duration::ZERO;
	// Congestion Experienced makes each PING elicit an immediate ACK
	pair.congestion_experienced = true;
	(pair, client, server)
}

#[test]
fn unacknowledged_distance_closes() {
	let _guard = subscribe();
	let limit = 8;
	let (mut pair, client, server) = pair(limit);
	let (next, largest) = pair.server_conn_mut(server).packet_numbers(SpaceId::Data);
	let largest = largest.expect("the handshake acknowledged a 1-RTT packet");
	let stop = largest + limit;
	assert!(next < stop);

	for number in next..stop {
		pair.client_conn_mut(client).ping();
		pair.drive_client();
		pair.drive_server();
		let conn = pair.server_conn_mut(server);
		assert_eq!(conn.packet_numbers(SpaceId::Data), (number + 1, Some(largest)));
		assert!(conn.error().is_none(), "packet {number} is within the bound");
		// Drop the ACK so the client never acknowledges it in turn
		assert_eq!(pair.client.inbound.len(), 1);
		pair.client.inbound.clear();
	}

	// The packet that reaches the bound still carries the ACK but closes the server, so the
	// next transmit carries the CONNECTION_CLOSE
	pair.client_conn_mut(client).ping();
	pair.drive_client();
	pair.drive_server();
	assert_matches!(
		pair.server_conn_mut(server).error(),
		Some(ConnectionError::TransportError(err)) if err.code == TransportErrorCode::PROTOCOL_VIOLATION
	);
	pair.drive();
	assert_matches!(
		pair.client_conn_mut(client).error(),
		Some(ConnectionError::ConnectionClosed(close)) if close.error_code == TransportErrorCode::PROTOCOL_VIOLATION
	);
}
