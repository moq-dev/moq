//! Packet-level defenses and path changes

use super::*;
use crate::crypto::{self, KeyPair, Keys};

const MSG: &[u8] = b"hello";

/// Failed decryptions a [`Limited`] connection tolerates
const INTEGRITY_LIMIT: u64 = 3;

/// Client crypto whose packet keys tolerate only [`INTEGRITY_LIMIT`] failed decryptions
struct Limited(Arc<dyn crypto::ClientConfig>);

impl crypto::ClientConfig for Limited {
	fn start_session(
		self: Arc<Self>,
		version: Version,
		server_name: &str,
		params: &TransportParameters,
	) -> Result<Box<dyn crypto::Session>, crate::endpoint::ConnectError> {
		let inner = self.0.clone().start_session(version, server_name, params)?;
		Ok(Box::new(LimitedSession(inner)))
	}

	fn multipath(&self) -> bool {
		self.0.multipath()
	}
}

struct LimitedSession(Box<dyn crypto::Session>);

struct LimitedKey(Box<dyn crypto::PacketKey>);

impl crypto::PacketKey for LimitedKey {
	fn encrypt(&self, path: crate::path::Id, packet: u64, buf: &mut [u8], header_len: usize) {
		self.0.encrypt(path, packet, buf, header_len)
	}
	fn decrypt(
		&self,
		path: crate::path::Id,
		packet: u64,
		header: &[u8],
		payload: &mut BytesMut,
	) -> Result<(), crypto::CryptoError> {
		self.0.decrypt(path, packet, header, payload)
	}
	fn tag_len(&self) -> usize {
		self.0.tag_len()
	}
	fn confidentiality_limit(&self) -> u64 {
		self.0.confidentiality_limit()
	}
	fn integrity_limit(&self) -> u64 {
		INTEGRITY_LIMIT
	}
}

fn limit_pair(keys: KeyPair<Box<dyn crypto::PacketKey>>) -> KeyPair<Box<dyn crypto::PacketKey>> {
	KeyPair {
		local: Box::new(LimitedKey(keys.local)),
		remote: Box::new(LimitedKey(keys.remote)),
	}
}

fn limit(keys: Keys) -> Keys {
	Keys {
		header: keys.header,
		packet: limit_pair(keys.packet),
	}
}

impl crypto::Session for LimitedSession {
	fn initial_keys(&self, dst_cid: ConnectionId, side: Side) -> Keys {
		limit(self.0.initial_keys(dst_cid, side))
	}
	fn handshake_data(&self) -> Option<crypto::HandshakeData> {
		self.0.handshake_data()
	}
	fn peer_identity(&self) -> Option<Vec<rustls::pki_types::CertificateDer<'static>>> {
		self.0.peer_identity()
	}
	fn is_handshaking(&self) -> bool {
		self.0.is_handshaking()
	}
	fn read_handshake(&mut self, space: SpaceId, buf: &[u8]) -> Result<bool, TransportError> {
		self.0.read_handshake(space, buf)
	}
	fn transport_parameters(&self) -> Result<Option<TransportParameters>, TransportError> {
		self.0.transport_parameters()
	}
	fn write_handshake(&mut self, buf: &mut Vec<u8>) -> Option<Keys> {
		self.0.write_handshake(buf).map(limit)
	}
	fn next_1rtt_keys(&mut self) -> Option<KeyPair<Box<dyn crypto::PacketKey>>> {
		self.0.next_1rtt_keys().map(limit_pair)
	}
	fn is_valid_retry(&self, orig_dst_cid: ConnectionId, header: &[u8], payload: &[u8]) -> bool {
		self.0.is_valid_retry(orig_dst_cid, header, payload)
	}
	fn confirmed(&mut self) {
		self.0.confirmed()
	}
}

/// Packets that fail authentication past the integrity limit kill the connection silently
#[test]
fn aead_integrity_limit() {
	let _guard = subscribe();
	let mut pair = pair_with(|_| {});
	let quic = Arc::new(crypto::rustls::QuicClientConfig::new(Arc::new(client_crypto())));
	let mut config = client::Config::from_crypto(Arc::new(Limited(quic)));
	config.transport = transport();
	let (client_ch, server_ch) = pair.connect_with(config);

	for sent in 1..=INTEGRITY_LIMIT + 1 {
		let now = pair.time;
		let mut packet = pair
			.server_conn_mut(server_ch)
			.forge_packet(now, SpaceId::Data, &[0; 32]);
		// Flip a byte of the AEAD tag
		*packet.last_mut().unwrap() ^= 0xff;
		pair.client.inbound.push_back((now, None, packet.as_slice().into()));
		pair.drive_client();
		let lost = lost(pair.client_conn_mut(client_ch));
		if sent <= INTEGRITY_LIMIT {
			assert_eq!(lost, None);
		} else {
			assert_matches!(
				lost,
				Some(ConnectionError::TransportError(TransportError {
					code: TransportErrorCode::AEAD_LIMIT_REACHED,
					..
				}))
			);
		}
	}

	// The client sends no CONNECTION_CLOSE
	assert!(pair.client_conn_mut(client_ch).is_drained());
	assert!(pair.server.inbound.is_empty());
}

/// A replayed packet is discarded before its frames are processed
#[test]
fn duplicate_packet_is_discarded() {
	let _guard = subscribe();
	let (mut pair, client_ch, server_ch) = connected();
	pair.drive();
	let s = pair
		.client_streams(client_ch)
		.open(Dir::Uni, Default::default())
		.unwrap();
	pair.client_send(client_ch, s).write(&mut &MSG[..]).unwrap();
	pair.drive_client();
	assert_eq!(pair.server.inbound.len(), 1);
	let duplicate = pair.server.inbound[0].clone();
	pair.server.inbound.push_back(duplicate);
	let before = pair.server_conn_mut(server_ch).stats().frame_rx.stream;
	pair.drive();

	assert_eq!(pair.server_conn_mut(server_ch).stats().frame_rx.stream, before + 1);
	assert_eq!(pair.server_streams(server_ch).accept(Dir::Uni), Some(s));
	let mut recv = pair.server_recv(server_ch, s);
	let mut chunks = recv.test_reader();
	assert_eq!(chunks.next(usize::MAX).unwrap().unwrap(), MSG);
	assert_eq!(chunks.try_next(usize::MAX), Poll::Pending);
}

/// Rebuilds a Retry datagram with `src_cid`, under a valid integrity tag
fn forge_retry(retry: &[u8], src_cid: &[u8], orig_dst_cid: ConnectionId) -> Vec<u8> {
	let version = Version::from_wire(u32::from_be_bytes(retry[1..5].try_into().unwrap())).unwrap();
	let dst_cid_end = 6 + retry[5] as usize;
	let src_cid_end = dst_cid_end + 1 + retry[dst_cid_end] as usize;
	let mut packet = retry[..dst_cid_end].to_vec();
	packet.push(src_cid.len() as u8);
	packet.extend_from_slice(src_cid);
	packet.extend_from_slice(&retry[src_cid_end..retry.len() - 16]);
	let tag = server_config().crypto.retry_tag(version, orig_dst_cid, &packet);
	packet.extend_from_slice(&tag);
	packet
}

/// Rewrites the server's Retry datagram, given the client's original DCID, into the datagrams
/// the client receives instead
type Mangle = fn(&[u8], ConnectionId) -> Vec<Vec<u8>>;

/// A Retry whose integrity tag fails
fn bad_tag(retry: &[u8], _: ConnectionId) -> Vec<Vec<u8>> {
	let mut retry = retry.to_vec();
	*retry.last_mut().unwrap() ^= 0xff;
	vec![retry]
}

/// A Retry naming the client's original DCID as the server's new CID
fn same_cid(retry: &[u8], orig_dst_cid: ConnectionId) -> Vec<Vec<u8>> {
	vec![forge_retry(retry, &orig_dst_cid, orig_dst_cid)]
}

/// The server's Retry, then a second, different one
fn second(retry: &[u8], orig_dst_cid: ConnectionId) -> Vec<Vec<u8>> {
	vec![retry.to_vec(), forge_retry(retry, &[0x22; 8], orig_dst_cid)]
}

/// Starts a connection the server Retries, queueing for the client what `mangle` makes of the
/// Retry, and returning the client's original DCID
fn retried(mangle: Mangle) -> (Pair, ConnectionHandle, ConnectionId) {
	let mut pair = pair_with(|_| {});
	pair.server.handle_incoming = Box::new(validate_incoming);
	let client_ch = pair.begin_connect(client_with(|_| {}));
	pair.drive_client();
	let initial = &pair.server.inbound[0].2;
	let orig_dst_cid = ConnectionId::new(&initial[6..6 + initial[5] as usize]);
	pair.drive_server();
	let (time, ecn, retry) = pair.client.inbound.pop_back().unwrap();
	assert!(pair.client.inbound.is_empty());
	assert_eq!(retry[0] & 0xf0, 0xf0, "a Retry");
	for datagram in mangle(&retry, orig_dst_cid) {
		pair.client.inbound.push_back((time, ecn, datagram.as_slice().into()));
	}
	(pair, client_ch, orig_dst_cid)
}

/// The client's next Initial keeps its original DCID unless it accepted a Retry
#[test]
fn invalid_retry_is_discarded() {
	let _guard = subscribe();
	for (mangle, accepted) in [(bad_tag as Mangle, false), (same_cid, false), (second, true)] {
		let (mut pair, _, orig_dst_cid) = retried(mangle);
		pair.drive_client();
		while pair.server.inbound.is_empty() {
			pair.time = pair.client.next_wakeup().unwrap();
			pair.drive_client();
		}
		let initial = &pair.server.inbound[0].2;
		let dst_cid = ConnectionId::new(&initial[6..6 + initial[5] as usize]);
		assert_eq!(dst_cid != orig_dst_cid, accepted);
	}
}

/// The client follows the first Retry and ignores the second
#[test]
fn second_retry_is_discarded() {
	let _guard = subscribe();
	let (mut pair, client_ch, _) = retried(second);
	pair.drive();
	assert_connected(pair.client_conn_mut(client_ch));
}

/// A discarded Retry does not stop the client from following the server's genuine Retry of its
/// retransmitted Initial
#[test]
fn retry_after_invalid_retry() {
	let _guard = subscribe();
	for mangle in [bad_tag as Mangle, same_cid] {
		let (mut pair, client_ch, _) = retried(mangle);
		pair.drive();
		assert_connected(pair.client_conn_mut(client_ch));
	}
}

/// A discarded Retry does not stop the client from processing a Version Negotiation packet
#[test]
fn version_negotiation_after_invalid_retry() {
	let _guard = subscribe();
	for mangle in [bad_tag as Mangle, same_cid] {
		let (mut pair, client_ch, orig_dst_cid) = retried(mangle);
		let (time, _, retry) = pair.client.inbound.back().unwrap();
		let time = *time;
		// Echo the client's CIDs, offering only a reserved version
		let dst_cid_end = 6 + retry[5] as usize;
		let mut vn = vec![0x80, 0, 0, 0, 0];
		vn.extend_from_slice(&retry[5..dst_cid_end]);
		vn.push(orig_dst_cid.len() as u8);
		vn.extend_from_slice(&orig_dst_cid);
		vn.extend_from_slice(&[0x0a, 0x1a, 0x2a, 0x3a]);
		pair.client.inbound.push_back((time, None, vn.as_slice().into()));
		pair.drive_client();
		assert_matches!(
			lost(pair.client_conn_mut(client_ch)),
			Some(ConnectionError::VersionMismatch)
		);
	}
}

/// A packet that arrives from a new address moves the server to it, and when the new address
/// never answers the challenge, the server falls back to the address it validated before
#[test]
fn path_validation_failure_reverts() {
	let _guard = subscribe();
	let (mut pair, client_ch, server_ch) = connected();
	pair.drive();
	let old = pair.client.addr;
	let new = SocketAddr::new(old.ip(), old.port() + 1);

	// One client packet arrives from the new address, as if forwarded by an attacker
	pair.client_conn_mut(client_ch).ping();
	pair.drive_client();
	let now = pair.time;
	pair.server.drive(now, new);
	assert_eq!(pair.server_conn_mut(server_ch).remote_address(), new);

	// Nothing the server sends arrives, and the client stays silent
	while pair.server_conn_mut(server_ch).remote_address() == new {
		pair.server.outbound.clear();
		pair.time = pair.server.next_wakeup().expect("validation times out");
		let now = pair.time;
		pair.server.drive(now, old);
	}
	pair.server.outbound.clear();
	assert_eq!(pair.server_conn_mut(server_ch).remote_address(), old);
	assert_eq!(pair.server_conn_mut(server_ch).stats().frame_tx.observed_address, 1);

	// The connection still works on the old path
	let s = pair
		.client_streams(client_ch)
		.open(Dir::Uni, Default::default())
		.unwrap();
	pair.client_send(client_ch, s).write(&mut &MSG[..]).unwrap();
	pair.drive();
	assert_eq!(pair.server_streams(server_ch).accept(Dir::Uni), Some(s));
}

/// The RTT the server measures after the client's port changes
fn rtt_after_rebinding(ip: IpAddr) -> (Duration, Duration) {
	let _guard = subscribe();
	let mut pair = pair_with(|_| {});
	pair.client.addr = SocketAddr::new(ip, pair.client.addr.port());
	pair.server.addr = SocketAddr::new(ip, pair.server.addr.port());
	let (client_ch, server_ch) = pair.connect_with(client_with(|_| {}));
	pair.drive();
	let before = pair.server_conn_mut(server_ch).rtt();

	let new = SocketAddr::new(ip, pair.client.addr.port() + 1);
	pair.client.addr = new;
	pair.client_conn_mut(client_ch).ping();
	pair.drive_client();
	let now = pair.time;
	pair.server.drive(now, new);
	assert_eq!(pair.server_conn_mut(server_ch).remote_address(), new);
	(before, pair.server_conn_mut(server_ch).rtt())
}

/// A port change on the same address looks like NAT rebinding and keeps the path's RTT and
/// congestion state: over IPv4, over IPv6, and over IPv4 that a dual-stack socket reports as
/// IPv4-mapped IPv6
#[test]
fn rebinding_keeps_path_state() {
	for ip in [
		IpAddr::from(Ipv4Addr::LOCALHOST),
		Ipv6Addr::LOCALHOST.into(),
		Ipv4Addr::LOCALHOST.to_ipv6_mapped().into(),
	] {
		let (before, after) = rtt_after_rebinding(ip);
		assert_eq!(before, after, "{ip}");
	}
}

/// A move to another IP address starts the path over from the initial RTT
#[test]
fn address_change_resets_path_state() {
	let _guard = subscribe();
	let (mut pair, client_ch, server_ch) = connected();
	pair.drive();
	assert_ne!(
		pair.server_conn_mut(server_ch).rtt(),
		transport::Config::default().initial_rtt
	);

	pair.client.addr = SocketAddr::new(Ipv4Addr::LOCALHOST.into(), pair.next_port());
	pair.client_conn_mut(client_ch).ping();
	pair.drive_client();
	let now = pair.time;
	pair.server.drive(now, pair.client.addr);
	assert_eq!(pair.server_conn_mut(server_ch).remote_address(), pair.client.addr);
	assert_eq!(
		pair.server_conn_mut(server_ch).rtt(),
		transport::Config::default().initial_rtt
	);
}

/// A copy of the client's packet an attacker forwards from another address moves the server
/// there, and the client's next packet from the address it never left moves the server back to
/// the path it validated, with that path's RTT and congestion state (RFC 9000 §9.3.3)
#[test]
fn spurious_migration_returns_to_the_validated_path() {
	let _guard = subscribe();
	let (mut pair, client_ch, server_ch) = connected();
	pair.drive();
	let client = pair.client.addr;
	let rtt = pair.server_conn_mut(server_ch).rtt();
	assert_ne!(rtt, transport::Config::default().initial_rtt);

	// The forwarded copy arrives first, so the client's own is a duplicate
	pair.client_conn_mut(client_ch).ping();
	pair.drive_client();
	let forwarded = SocketAddr::new(Ipv4Addr::new(192, 0, 2, 1).into(), 4433);
	let now = pair.time;
	pair.server.drive(now, forwarded);
	assert_eq!(pair.server_conn_mut(server_ch).remote_address(), forwarded);
	assert_eq!(
		pair.server_conn_mut(server_ch).rtt(),
		transport::Config::default().initial_rtt
	);

	// The server challenges the address it left, and the client answers from it
	pair.drive();
	let server = pair.server_conn_mut(server_ch);
	assert_eq!(server.remote_address(), client);
	assert_eq!(server.rtt(), rtt);
	assert!(!server.has_prev_path());
}

/// Once the path a client moved to validates, the server lets go of the one it left
#[test]
fn validated_migration_releases_the_previous_path() {
	let _guard = subscribe();
	let (mut pair, client_ch, server_ch) = connected();
	pair.drive();
	pair.client.addr = SocketAddr::new(Ipv4Addr::LOCALHOST.into(), pair.next_port());
	pair.client_conn_mut(client_ch).ping();
	pair.drive_client();
	let now = pair.time;
	pair.server.drive(now, pair.client.addr);
	assert!(pair.server_conn_mut(server_ch).has_prev_path());

	pair.drive();
	let client = pair.client.addr;
	let server = pair.server_conn_mut(server_ch);
	assert_eq!(server.remote_address(), client);
	assert!(!server.has_prev_path());
}

/// Data the server sent toward a forwarded copy's address goes again once the client, back on
/// the address it never left, returns the server to the path it validated, including data sent
/// toward an earlier forwarded address another copy moved the server on from
#[test]
fn falling_back_resends_what_the_abandoned_paths_sent() {
	for hops in [1, 2] {
		resend_after_falling_back(hops);
	}
}

/// Moves the server across `hops` forwarded addresses, sending data toward the first, then back
fn resend_after_falling_back(hops: u8) {
	let _guard = subscribe();
	// Nothing ack-eliciting follows the fall back to show the data lost: no MTU probe, and no
	// spare connection ID to retire, as a client with zero-length ones has none
	let cids: fn() -> Box<dyn ConnectionIdGenerator> = || Box::new(RandomConnectionIdGenerator::new(0));
	let client = Endpoint::new(
		crate::endpoint::Config {
			cid_generator: Some(Arc::new(cids)),
			..Default::default()
		},
		true,
	)
	.unwrap();
	let mut server = server_config();
	server.transport.mtu_discovery = false;
	let server = Endpoint::new(
		crate::endpoint::Config {
			server: Some(server),
			..Default::default()
		},
		true,
	)
	.unwrap();
	let mut pair = Pair::new_from_endpoint(client, server);
	// Multipath refuses the client's zero-length CIDs
	let (client_ch, server_ch) = pair.connect_with(client_with(|t| {
		t.mtu_discovery = false;
		one_path(t);
	}));
	pair.drive();
	let client = pair.client.addr;

	// A PING padded large enough that the anti-amplification limit lets the server send data
	// toward it, which the client does not track, so nothing it sent waits on the server's ACK
	let forward = |pair: &mut Pair, hop: u8| {
		let mut ping = vec![0; 1000];
		ping[0] = 0x01;
		let now = pair.time;
		let packet = pair.client_conn_mut(client_ch).forge_packet(now, SpaceId::Data, &ping);
		pair.server.inbound.push_back((now, None, packet.as_slice().into()));
		let forwarded = SocketAddr::new(Ipv4Addr::new(192, 0, 2, hop).into(), 4433);
		pair.server.drive(now, forwarded);
		assert_eq!(pair.server_conn_mut(server_ch).remote_address(), forwarded);
	};
	forward(&mut pair, 1);

	// Sent toward the forwarded address, which never delivers it
	let s = pair
		.server_streams(server_ch)
		.open(Dir::Uni, Default::default())
		.unwrap();
	pair.server_send(server_ch, s).write(&mut &MSG[..]).unwrap();
	// The client hears nothing until the server's pacer lets the data go
	loop {
		pair.drive_server();
		if pair.server_conn_mut(server_ch).stats().frame_tx.stream > 0 {
			break;
		}
		pair.time = pair.server.next_wakeup().expect("the pacer releases the data");
	}
	for hop in 2..=hops {
		forward(&mut pair, hop);
	}

	pair.drive();
	assert_eq!(pair.server_conn_mut(server_ch).remote_address(), client, "{hops} hops");
	assert_eq!(pair.client_streams(client_ch).accept(Dir::Uni), Some(s), "{hops} hops");
}

/// A pair connecting until the server's first MTU probe, the only datagram past the initial MTU,
/// which it returns undelivered
fn hold_first_probe() -> (
	Pair,
	ConnectionHandle,
	ConnectionHandle,
	(Instant, Option<EcnCodepoint>, BytesMut),
) {
	let mut pair = pair_with(|_| {});
	let client_ch = pair.begin_connect(client_with(|_| {}));
	let probe = loop {
		assert!(pair.step(), "no probe sent");
		let i = pair
			.client
			.inbound
			.iter()
			.position(|(_, _, packet)| packet.len() > usize::from(INITIAL_MTU));
		if let Some(i) = i {
			break pair.client.inbound.remove(i).unwrap();
		}
	};
	pair.drive_client();
	pair.drive_server();
	let server_ch = pair.server.assert_accept();
	(pair, client_ch, server_ch, probe)
}

/// An MTU probe the server sent before a forwarded copy moved it stays the validated path's, so
/// the client's ACK of it, arriving while the server is away, still completes it there
#[test]
fn probe_acked_while_away_completes_on_its_path() {
	let _guard = subscribe();
	let (mut pair, client_ch, server_ch, probe) = hold_first_probe();
	pair.client_conn_mut(client_ch).ping();
	pair.drive_client();
	let client = pair.client.addr;
	let forwarded = SocketAddr::new(Ipv4Addr::new(192, 0, 2, 1).into(), 4433);
	let now = pair.time;
	pair.server.drive(now, forwarded);
	assert_eq!(pair.server_conn_mut(server_ch).remote_address(), forwarded);

	// The client acknowledges the probe from the address it never left
	pair.client.inbound.push_back(probe);
	pair.drive();
	let server = pair.server_conn_mut(server_ch);
	assert_eq!(server.remote_address(), client);
	assert!(server.path_mtu() > INITIAL_MTU, "{}", server.path_mtu());
}

/// A port change while an MTU probe is in flight leaves that probe to the path that sent it, and
/// the new path searches on from the MTU confirmed so far
#[test]
fn rebinding_with_a_probe_in_flight_keeps_searching() {
	let _guard = subscribe();
	let (mut pair, client_ch, server_ch, probe) = hold_first_probe();
	let port = pair.next_port();
	pair.client.addr.set_port(port);
	pair.client_conn_mut(client_ch).ping();
	pair.drive_client();
	let now = pair.time;
	let client = pair.client.addr;
	pair.server.drive(now, client);
	assert_eq!(pair.server_conn_mut(server_ch).remote_address(), client);

	// The client acknowledges the probe from its new port, while the old path is still kept
	pair.client.inbound.push_back(probe);
	pair.drive();
	let server = pair.server_conn_mut(server_ch);
	assert!(!server.has_prev_path());
	assert!(server.path_mtu() > INITIAL_MTU, "{}", server.path_mtu());
}

/// Losses among full-size packets the old path sent, interleaved with ACKs of others, are that
/// path's feedback, so a port change while they are in flight finds no black hole on the new
/// path
#[test]
fn rebinding_amid_old_path_losses_finds_no_black_hole() {
	let _guard = subscribe();
	let (mut pair, client_ch, server_ch) = connected();
	pair.drive();
	let mtu = pair.server_conn_mut(server_ch).path_mtu();
	assert!(mtu > INITIAL_MTU, "{mtu}");

	// Full-size packets the client receives only every other one of
	let s = pair
		.server_streams(server_ch)
		.open(Dir::Uni, Default::default())
		.unwrap();
	pair.server_send(server_ch, s).write(&mut &[0; 10_000][..]).unwrap();
	pair.drive_server();
	let sent = mem::take(&mut pair.client.inbound);
	assert!(sent.len() >= 8, "{}", sent.len());

	// The client's port changes before it acknowledges any of them
	let port = pair.next_port();
	pair.client.addr.set_port(port);
	pair.client_conn_mut(client_ch).ping();
	pair.drive_client();
	let now = pair.time;
	let client = pair.client.addr;
	pair.server.drive(now, client);
	assert!(pair.server_conn_mut(server_ch).has_prev_path());

	pair.client.inbound.extend(sent.into_iter().skip(1).step_by(2));
	pair.drive();
	let server = pair.server_conn_mut(server_ch);
	assert_eq!(server.stats().path.black_holes_detected, 0);
	assert_eq!(server.path_mtu(), mtu);
}
