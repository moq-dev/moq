//! draft-ietf-quic-address-discovery-01, including the case where a peer ignores the offer.

use super::*;
use crate::coding::BufMutExt;

#[test]
fn address_discovery_wire() {
	// Literal vectors independent of the codec, including a two-byte sequence and port.
	for (addr, bytes) in [
		("192.0.2.1:443", &hex!("809f81a6 4040 c0000201 01bb")[..]),
		(
			"[2001:db8::1]:443",
			&hex!("809f81a7 4040 20010db8000000000000000000000001 01bb")[..],
		),
	] {
		let frame = frame::ObservedAddress {
			sequence: VarInt(64),
			address: addr.parse().unwrap(),
		};
		let mut buf = Vec::new();
		frame.encode(&mut buf);
		assert_eq!(buf, bytes);
		let mut frames = frame::Iter::new(buf.into(), false).unwrap();
		assert_matches!(frames.next(), Some(Ok(Frame::ObservedAddress(value))) if value == frame);
		assert!(frames.next().is_none());
		for end in 1..bytes.len() {
			assert!(
				frame::Iter::new(Bytes::copy_from_slice(&bytes[..end]), false)
					.unwrap()
					.next()
					.unwrap()
					.is_err()
			);
		}
	}
	let mut buf = Vec::new();
	buf.write_var(0x9f81a176);
	for (value, valid) in [
		(&[1, 0][..], true),
		(&[1, 1], true),
		(&[2, 0x40, 2], true),
		(&[1, 3], false),
		(&[2, 1, 0], false),
		(&[0], false),
	] {
		let field = [buf.as_slice(), value].concat();
		assert_eq!(
			TransportParameters::read(Side::Server, &mut field.as_slice()).is_ok(),
			valid
		);
		assert!(TransportParameters::read(Side::Server, &mut field.repeat(2).as_slice()).is_err());
	}
}

#[test]
fn dual_stack_reports_native_ipv4_without_changing_the_route() {
	let mut pair = Pair::default();
	pair.client.addr = "[::ffff:192.0.2.1]:1234".parse().unwrap();
	let (client, server) = pair.connect();
	assert_eq!(pair.server_conn_mut(server).remote_address(), pair.client.addr);
	assert_eq!(
		pair.client_conn_mut(client).observed_address(),
		Some("192.0.2.1:1234".parse().unwrap())
	);
}

#[test]
fn handshake_rebinding_and_close() {
	let mut pair = Pair::default();
	let (client, server) = pair.connect();
	let original = pair.client.addr;
	assert_eq!(pair.server_conn_mut(server).observed_address(), None);
	let a = Counter::new();
	let b = Counter::new();

	for waiter in [&a, &b] {
		let conn = pair.client_conn_mut(client);
		assert_matches!(conn.poll_observed_address(waiter, None), Poll::Ready(Ok(addr)) if addr == original);
		assert!(conn.poll_observed_address(waiter, Some(original)).is_pending());
	}
	pair.client.addr.set_port(original.port() + 1);
	pair.client_conn_mut(client).ping();
	pair.drive_client();
	pair.drive_server();
	assert_eq!(
		pair.server_conn_mut(server).stats().frame_tx.observed_address,
		1,
		"still validating"
	);
	pair.drive();
	for waiter in [&a, &b] {
		assert!(waiter.wakes() > 0);
		assert_matches!(pair.client_conn_mut(client).poll_observed_address(waiter, Some(original)), Poll::Ready(Ok(addr)) if addr == pair.client.addr);
	}
	let wait = Counter::new();
	let now = pair.time;
	let latest = Some(pair.client.addr);
	let conn = pair.client_conn_mut(client);
	assert!(conn.poll_observed_address(&wait, latest).is_pending());
	conn.close(now, VarInt(0), String::new());
	assert!(wait.wakes() > 0);
	assert_matches!(conn.poll_observed_address(&wait, Some(original)), Poll::Ready(Ok(addr)) if Some(addr)==latest);
	assert_matches!(conn.poll_observed_address(&wait, latest), Poll::Ready(Err(_)));
}

#[test]
fn stale_reports_in_new_packets_do_not_replace_the_latest_address() {
	let mut pair = Pair::default();
	let (client, server) = pair.connect();
	let now = pair.time;
	let wait = Counter::new();
	for (sequence, port) in [(2, 443), (4, 443), (4, 444), (3, 445)] {
		let mut payload = Vec::new();
		frame::ObservedAddress {
			sequence: VarInt(sequence),
			address: SocketAddr::new(pair.client.addr.ip(), port),
		}
		.encode(&mut payload);
		let packet = pair.server_conn_mut(server).forge_packet(now, SpaceId::Data, &payload);
		pair.client.inbound.push_back((now, None, packet.as_slice().into()));
		pair.client.receive_only(now, pair.server.addr);
		let conn = pair.client_conn_mut(client);
		let addr = conn.observed_address().unwrap();
		assert_eq!(addr.port(), 443);
		assert_eq!(wait.wakes(), 0);
		assert!(conn.poll_observed_address(&wait, Some(addr)).is_pending());
	}
	assert_eq!(pair.client_conn_mut(client).stats().frame_rx.observed_address, 5);
}

#[test]
fn no_support_and_unsolicited_frame() {
	let mut config = client_config();
	config.transport.address_discovery = crate::transport::AddressDiscovery::Off;
	let mut pair = Pair::default();
	let (client, server) = pair.connect_with(config);
	assert_eq!(pair.server_conn_mut(server).observed_address(), None);
	assert_eq!(pair.client_conn_mut(client).observed_address(), None);
	let now = pair.time;
	let forged = pair
		.server_conn_mut(server)
		.forge_packet(now, SpaceId::Data, &hex!("809f81a6 00 c0000201 01bb"));
	pair.client.inbound.push_back((now, None, forged.as_slice().into()));
	pair.client.receive_only(now, pair.server.addr);
	assert_matches!(pair.client_conn_mut(client).error(), Some(ConnectionError::TransportError(e)) if e.code == TransportErrorCode::PROTOCOL_VIOLATION);
}

#[test]
fn lost_report_is_retried_unless_superseded() {
	for supersede in [false, true] {
		let mut pair = Pair::default();
		let (client, server) = pair.connect();
		let original = pair.client.addr;
		pair.client.addr.set_port(original.port() + 1);
		pair.client_conn_mut(client).ping();
		// Hold the report after the PATH_RESPONSE until the server declares it lost.
		while pair.server_conn_mut(server).stats().frame_tx.observed_address == 1 {
			assert!(pair.step());
		}
		let held = mem::take(&mut pair.client.inbound);
		assert!(!held.is_empty());
		assert_eq!(pair.client_conn_mut(client).observed_address(), Some(original));
		if supersede {
			pair.client.addr.set_port(original.port() + 2);
			pair.client_conn_mut(client).ping();
		}
		pair.drive();
		assert_eq!(pair.server_conn_mut(server).stats().frame_tx.observed_address, 3);
		assert_eq!(pair.client_conn_mut(client).observed_address(), Some(pair.client.addr));
		pair.client.inbound = held;
		pair.drive();
		assert_eq!(pair.client_conn_mut(client).observed_address(), Some(pair.client.addr));
		assert!(!pair.client_conn_mut(client).is_closed());
	}
}

#[test]
fn discovery_directions() {
	use crate::transport::AddressDiscovery::*;
	for server_mode in [Auto, Off, Send, Receive, Both] {
		for client_mode in [Auto, Off, Send, Receive, Both] {
			let mut server = server_config();
			server.transport.address_discovery = server_mode;
			let mut config = client_config();
			config.transport.address_discovery = client_mode;
			let mut pair = Pair::new(Default::default(), server);
			let (c, s) = pair.connect_with(config);
			let to_client = matches!(server_mode, Auto | Send | Both) && matches!(client_mode, Auto | Receive | Both);
			let to_server = matches!(client_mode, Send | Both) && matches!(server_mode, Receive | Both);
			assert_eq!(
				pair.client_conn_mut(c).observed_address(),
				to_client.then_some(pair.client.addr)
			);
			assert_eq!(
				pair.server_conn_mut(s).observed_address(),
				to_server.then_some(pair.server.addr)
			);
		}
	}
}
