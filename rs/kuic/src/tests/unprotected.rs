//! What a Retry or a Version Negotiation packet may change, as neither carries packet protection

use super::*;

/// A Retry packet of QUIC version 1
fn retry(dst_cid: &[u8], src_cid: &[u8], rest: &[u8]) -> BytesMut {
	long_header(0xf0, 1, dst_cid, src_cid, rest)
}

/// A Version Negotiation packet, whose `rest` lists the versions
fn version_negotiation(dst_cid: &[u8], src_cid: &[u8], rest: &[u8]) -> BytesMut {
	long_header(0xc0, 0, dst_cid, src_cid, rest)
}

fn long_header(first: u8, version: u32, dst_cid: &[u8], src_cid: &[u8], rest: &[u8]) -> BytesMut {
	let mut packet = BytesMut::new();
	packet.extend_from_slice(&[first]);
	packet.extend_from_slice(&version.to_be_bytes());
	for cid in [dst_cid, src_cid] {
		packet.extend_from_slice(&[cid.len() as u8]);
		packet.extend_from_slice(cid);
	}
	packet.extend_from_slice(rest);
	packet
}

/// Drive a new pair until the server sent its first flight, returning the connection ID it chose
fn first_flight() -> (Pair, ConnectionHandle, ConnectionHandle, Vec<u8>) {
	let mut pair = Pair::default();
	let client_ch = pair.begin_connect(client_config());
	pair.drive_client();
	pair.drive_server();
	let server_ch = pair.server.assert_accept();
	let (_, server_cid) = cids(&pair.client.inbound[0].2);
	(pair, client_ch, server_ch, server_cid)
}

/// Only servers send a Retry, so one of its handshake is discarded there
#[test]
fn server_discards_retry() {
	let _guard = subscribe();
	let (mut pair, client_ch, server_ch, server_cid) = first_flight();
	let now = pair.time;
	let packet = retry(&server_cid, &[], &[0; 32]);
	pair.server.inbound.push_back((now, None, packet));
	pair.drive_server();
	assert_eq!(pair.server_conn_mut(server_ch).error(), None);

	pair.drive();
	pair.finish_connect(client_ch, server_ch);
}

/// A closed connection reads no frames from an unprotected packet and sends nothing for it, and
/// still answers the peer's own packets with its close
#[test]
fn closed_connection_discards_unprotected_packets() {
	let _guard = subscribe();
	// A payload that would read as a CONNECTION_CLOSE frame
	let close = [0x1c, 0, 0, 0];
	for packet in [retry, version_negotiation] {
		let (mut pair, client_ch, server_ch, server_cid) = first_flight();
		pair.drive();
		pair.finish_connect(client_ch, server_ch);
		pair.settle_pacing();
		let now = pair.time;
		pair.server_conn_mut(server_ch).close(now, VarInt(42), String::new());
		pair.drive_server();
		// The close is lost
		pair.client.inbound.clear();

		pair.server
			.inbound
			.push_back((now, None, packet(&server_cid, &[], &close)));
		pair.drive_server();
		assert!(pair.client.inbound.is_empty(), "answered an unprotected packet");
		assert_eq!(pair.server.lifecycle, [], "drained on an unprotected packet");

		pair.client_conn_mut(client_ch).ping();
		pair.drive_client();
		pair.drive_server();
		pair.drive_client();
		assert_matches!(
			pair.client_conn_mut(client_ch).error(),
			Some(ConnectionError::ApplicationClosed(close)) if close.error_code == VarInt(42)
		);
	}
}

/// An unprotected packet that a connection discards leaves its handshake's timeout where it was
/// (RFC 9000 section 10.1): a Version Negotiation packet listing its version, or a Retry whose tag
/// does not verify
#[test]
fn discarded_packet_leaves_the_handshake_timeout() {
	let _guard = subscribe();
	for to_server in [false, true] {
		for discarded in [
			|dst: &[u8]| version_negotiation(dst, &[], &1u32.to_be_bytes()),
			|dst: &[u8]| retry(dst, &[], &[0; 32]),
		] {
			let (mut pair, client_ch, server_ch, server_cid) = first_flight();
			let (client_cid, _) = cids(&pair.client.inbound[0].2);
			// Neither hears the other again
			pair.client.inbound.clear();
			let start = pair.time;
			let timeout = transport::Config::default().handshake_timeout;
			pair.time = start.saturating_add(timeout / 2);
			let now = pair.time;
			let (end, dst_cid) = match to_server {
				true => (&mut pair.server, server_cid),
				false => (&mut pair.client, client_cid),
			};
			end.inbound.push_back((now, None, discarded(&dst_cid)));
			end.receive_only(
				now,
				SocketAddr::new(Ipv6Addr::LOCALHOST.into(), if to_server { 44433 } else { 4433 }),
			);
			let conn = match to_server {
				true => pair.server_conn_mut(server_ch),
				false => pair.client_conn_mut(client_ch),
			};
			assert_eq!(conn.error(), None);
			conn.handle_timeout(start.saturating_add(timeout));
			assert_eq!(
				conn.error(),
				Some(&ConnectionError::HandshakeTimeout),
				"to_server={to_server}"
			);
		}
	}
}

/// A Retry the client accepts is the server's answer, which restarts the handshake's timeout
#[test]
fn accepted_retry_restarts_the_handshake_timeout() {
	let _guard = subscribe();
	let mut pair = Pair::default();
	pair.server.handle_incoming = Box::new(validate_incoming);
	let client_ch = pair.begin_connect(client_config());
	let start = pair.time;
	let timeout = transport::Config::default().handshake_timeout;
	pair.drive_client();
	pair.drive_server();
	pair.time = start.saturating_add(timeout / 2);
	let (now, server) = (pair.time, pair.server.addr);
	pair.client.inbound[0].0 = now;
	pair.client.receive_only(now, server);
	let conn = pair.client_conn_mut(client_ch);
	conn.handle_timeout(start.saturating_add(timeout));
	assert_eq!(conn.error(), None);
	conn.handle_timeout(now.saturating_add(timeout));
	assert_eq!(conn.error(), Some(&ConnectionError::HandshakeTimeout));
}

/// A Version Negotiation packet ends a dial only if it echoes both connection IDs of the client's
/// first Initial, as the server that received it does (RFC 9000 section 17.2.1)
#[test]
fn version_negotiation_echoes_both_connection_ids() {
	let _guard = subscribe();
	for echoed in [false, true] {
		let mut pair = Pair::default();
		let client_ch = pair.begin_connect(client_config());
		pair.drive_client();
		let (dst_cid, src_cid) = cids(&pair.server.inbound[0].2);
		let source = match echoed {
			true => dst_cid,
			false => vec![0; dst_cid.len()],
		};
		let now = pair.time;
		let packet = version_negotiation(&src_cid, &source, &0x0a1a_2a3a_u32.to_be_bytes());
		pair.client.inbound.push_back((now, None, packet));
		pair.drive_client();
		let error = pair.client_conn_mut(client_ch).error().cloned();
		match echoed {
			true => assert_eq!(error, Some(ConnectionError::VersionMismatch)),
			false => {
				assert_eq!(error, None);
				pair.drive();
				let server_ch = pair.server.assert_accept();
				pair.finish_connect(client_ch, server_ch);
			}
		}
	}
}

/// A client ignores a Version Negotiation packet that lists no version or a truncated one, and
/// reads any whole list (RFC 8999 section 6)
#[test]
fn malformed_version_list_is_ignored() {
	let _guard = subscribe();
	for (versions, ends) in [
		(&[][..], false),
		(&hex!("0a1a"), false),
		(&hex!("0a1a2a3a 0000"), false),
		(&hex!("0a1a2a3a"), true),
		(&hex!("00000001"), false),
	] {
		let mut pair = Pair::default();
		let client_ch = pair.begin_connect(client_config());
		pair.drive_client();
		let (dst_cid, src_cid) = cids(&pair.server.inbound[0].2);
		let now = pair.time;
		let packet = version_negotiation(&src_cid, &dst_cid, versions);
		pair.client.inbound.push_back((now, None, packet));
		pair.drive_client();
		let error = pair.client_conn_mut(client_ch).error().cloned();
		assert_eq!(error, ends.then_some(ConnectionError::VersionMismatch), "{versions:x?}");
		if !ends {
			pair.drive();
			let server_ch = pair.server.assert_accept();
			pair.finish_connect(client_ch, server_ch);
		}
	}
}
