//! What an authentic Initial that a server discards, for its token or its source connection ID, must
//! leave as it was: the packet was not processed

use super::*;

/// A server that sent its first flight, and what it takes to seal the client's Initials
struct Accepted {
	pair: Pair,
	server_ch: ConnectionHandle,
	orig_dst_cid: ConnectionId,
	client_cid: ConnectionId,
	server_cid: ConnectionId,
}

impl Accepted {
	fn new() -> Self {
		let mut pair = Pair::default();
		pair.begin_connect(client_config());
		pair.drive_client();
		let (orig_dst_cid, client_cid) = cids(&pair.server.inbound[0].2);
		pair.drive_server();
		let server_ch = pair.server.assert_accept();
		let (_, server_cid) = cids(&pair.client.inbound[0].2);
		Self {
			pair,
			server_ch,
			orig_dst_cid: ConnectionId::new(&orig_dst_cid),
			client_cid: ConnectionId::new(&client_cid),
			server_cid: ConnectionId::new(&server_cid),
		}
	}

	/// Hand the server a PING in an Initial with packet number `NUMBER`, returning how many PINGs
	/// it has read
	fn ping(&mut self, src_cid: ConnectionId, token: &'static [u8]) -> u64 {
		const NUMBER: u8 = 9;
		let header = InitialHeader {
			dst_cid: self.server_cid,
			src_cid,
			token: Bytes::from_static(token),
			number: PacketNumber::U8(NUMBER),
			version: 1,
		};
		let packet = seal_initial(Side::Client, self.orig_dst_cid, header, NUMBER.into(), &[0x01]);
		let (now, client) = (self.pair.time, self.pair.client.addr);
		self.pair.server.inbound.push_back((now, None, packet));
		self.pair.server.receive_only(now, client);
		self.pair.server_conn_mut(self.server_ch).stats().frame_rx.ping
	}

	/// Hand the server each kind of Initial it discards
	fn discarded(&mut self, kind: Discarded) {
		let read = match kind {
			Discarded::Token => self.ping(self.client_cid, b"x"),
			Discarded::SourceCid => self.ping(ConnectionId::new(&[7; 5]), b""),
		};
		assert_eq!(read, 0, "{kind:?}");
	}
}

#[derive(Debug, Clone, Copy)]
enum Discarded {
	Token,
	SourceCid,
}

/// The client's own packet with the same number is still read, once (RFC 9000 section 12.3)
#[test]
fn discarded_initial_leaves_its_packet_number() {
	let _guard = subscribe();
	for kind in [Discarded::Token, Discarded::SourceCid] {
		let mut accepted = Accepted::new();
		accepted.discarded(kind);
		let client_cid = accepted.client_cid;
		assert_eq!(accepted.ping(client_cid, b""), 1, "{kind:?}");
		assert_eq!(accepted.ping(client_cid, b""), 1, "read a duplicate");
	}
}

/// Only a packet that was processed restarts the timeout (RFC 9000 section 10.1)
#[test]
fn discarded_initial_leaves_the_handshake_timeout() {
	let _guard = subscribe();
	let timeout = transport::Config::default().handshake_timeout;
	for kind in [None, Some(Discarded::Token), Some(Discarded::SourceCid)] {
		let mut accepted = Accepted::new();
		let start = accepted.pair.time;
		accepted.pair.time = start.saturating_add(timeout / 2);
		match kind {
			Some(kind) => accepted.discarded(kind),
			None => assert_eq!(accepted.ping(accepted.client_cid, b""), 1),
		}
		let conn = accepted.pair.server_conn_mut(accepted.server_ch);
		assert_eq!(conn.error(), None);
		conn.handle_timeout(start.saturating_add(timeout));
		assert_eq!(
			conn.error(),
			kind.map(|_| &ConnectionError::HandshakeTimeout),
			"{kind:?}"
		);
	}
}
