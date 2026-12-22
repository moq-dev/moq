//! The path lifecycle (RFC 10069): opening, validating, and abandoning the paths beyond path 0,
//! what a peer can make an end hold while it does, the frames naming a path an end does not hold,
//! and failover between paths by their status and whether they answer, over seeded links shaped
//! like a bufferbloated bottleneck
//!
//! A cut, where a test needs one, drops everything both ways for a while: a link that went down,
//! not random loss.

use std::num::NonZeroU8;

use super::*;
use crate::{
	crypto::{self, KeyPair, Keys},
	frame::{self, AckFrequency, NewConnectionId, PathAbandon, PathAck, PathStatus, RetireConnectionId},
	path::{self, Id as PathId, Local, Reason, State, Status},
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

/// Carry `conn`'s data on open path `id`, which ranking chooses once it answers and is live, as
/// this end calls every other open path a backup, which the peer hears and ranks by too
fn carry_on(conn: &mut Connection, id: PathId) {
	for other in conn.paths() {
		if other != id && !matches!(conn.path_state(other), Some(State::Abandoned(_))) {
			conn.set_path_status(other, Status::Backup).unwrap();
		}
	}
	conn.set_path_status(id, Status::Available).unwrap();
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
	during: impl FnMut(&mut Pair),
) {
	transfer_from(pair, [client_ch, server_ch], true, len, during);
}

/// [`transfer`] from the client, when `from_client` is set, or the server, `handles` being the
/// client's and the server's
fn transfer_from(
	pair: &mut Pair,
	[client_ch, server_ch]: [ConnectionHandle; 2],
	from_client: bool,
	len: usize,
	mut during: impl FnMut(&mut Pair),
) {
	let s = match from_client {
		true => pair.client_streams(client_ch).open(Dir::Uni, Default::default()),
		false => pair.server_streams(server_ch).open(Dir::Uni, Default::default()),
	}
	.unwrap();
	let data = vec![0xab; len];
	let mut written = 0;
	let mut read = 0;
	let deadline = pair.time.saturating_add(Duration::from_secs(120));
	while read < len {
		assert!(pair.time < deadline, "transfer stalled at {read} of {len} bytes");
		during(pair);
		if written < len {
			let mut send = match from_client {
				true => pair.client_send(client_ch, s),
				false => pair.server_send(server_ch, s),
			};
			if let Poll::Ready(Ok(n)) = send.try_write(&mut &data[written..]) {
				written += n;
			}
			if written == len {
				send.finish().unwrap();
			}
		}
		if !pair.step() {
			// Idle, as when the window is full and nothing is in flight: let time pass
			pair.time = pair.time.saturating_add(Duration::from_millis(1));
		}
		let mut recv = match from_client {
			true => {
				let _ = pair.server_streams(server_ch).accept(Dir::Uni);
				pair.server_recv(server_ch, s)
			}
			false => {
				let _ = pair.client_streams(client_ch).accept(Dir::Uni);
				pair.client_recv(client_ch, s)
			}
		};
		let mut chunks = recv.test_reader();
		while let Poll::Ready(Ok(Some(bytes))) = chunks.try_next(usize::MAX) {
			assert!(bytes.iter().all(|&b| b == 0xab));
			read += bytes.len();
		}
	}
	assert!(!pair.client_conn_mut(client_ch).is_closed());
	assert!(!pair.server_conn_mut(server_ch).is_closed());
}

/// Step the pair until `done`, or panic once `span` has passed
fn step_until(pair: &mut Pair, span: Duration, mut done: impl FnMut(&mut Pair) -> bool) {
	let deadline = pair.time.saturating_add(span);
	while !done(pair) {
		assert!(pair.time < deadline, "not done after {span:?}");
		if !pair.step() {
			pair.time = pair.time.saturating_add(Duration::from_millis(1));
		}
	}
}

/// Failed opens a [`Limited`] server tolerates
const INTEGRITY_LIMIT: u64 = 3;

/// Server crypto whose packet keys tolerate only [`INTEGRITY_LIMIT`] failed opens
struct Limited(Arc<dyn crypto::ServerConfig>);

impl crypto::ServerConfig for Limited {
	fn provider(&self) -> Option<&Arc<rustls::crypto::CryptoProvider>> {
		self.0.provider()
	}

	fn initial_keys(&self, version: crate::Version, dst_cid: ConnectionId) -> Option<Keys> {
		self.0.initial_keys(version, dst_cid).map(limit)
	}

	fn retry_tag(&self, version: crate::Version, orig_dst_cid: ConnectionId, packet: &[u8]) -> [u8; 16] {
		self.0.retry_tag(version, orig_dst_cid, packet)
	}

	fn start_session(
		self: Arc<Self>,
		version: crate::Version,
		params: &TransportParameters,
	) -> Result<Box<dyn crypto::Session>, TransportError> {
		let inner = self.0.clone().start_session(version, params)?;
		Ok(Box::new(LimitedSession(inner)))
	}

	fn multipath(&self) -> bool {
		self.0.multipath()
	}
}

struct LimitedSession(Box<dyn crypto::Session>);

impl crypto::Session for LimitedSession {
	fn initial_keys(&self, dst_cid: ConnectionId, side: Side) -> Keys {
		limit(self.0.initial_keys(dst_cid, side))
	}
	fn handshake_data(&self) -> Option<crypto::HandshakeData> {
		self.0.handshake_data()
	}
	fn peer_identity(&self) -> Option<Vec<CertificateDer<'static>>> {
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

struct LimitedKey(Box<dyn crypto::PacketKey>);

impl crypto::PacketKey for LimitedKey {
	fn encrypt(&self, path: PathId, packet: u64, buf: &mut [u8], header_len: usize) {
		self.0.encrypt(path, packet, buf, header_len)
	}
	fn decrypt(
		&self,
		path: PathId,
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

/// Packets to a connection ID of a path ID the client has not used that fail to open count toward
/// the integrity limit, as a held path's do, so one past it ends the connection (RFC 9001
/// section 6.6)
#[test]
fn failed_opens_of_unopened_paths_count_toward_the_integrity_limit() {
	let _guard = subscribe();
	let tls = crypto::rustls::QuicServerConfig::new(Arc::new(server_crypto()));
	let mut server_config = server::Config::from_crypto(Arc::new(Limited(Arc::new(tls))));
	server_config.transport.max_paths = NonZeroU8::new(2);
	let mut pair = Pair::new(Default::default(), server_config);
	let mut config = client_config();
	config.transport.max_paths = NonZeroU8::new(2);
	let (client_ch, server_ch) = pair.connect_with(config);
	let cid = pair.client_conn_mut(client_ch).remote_cid(PathId(1)).unwrap();
	let from = SocketAddr::new(Ipv6Addr::LOCALHOST.into(), pair.next_port());
	let client_addr = pair.client.addr;
	for sent in 1..=INTEGRITY_LIMIT + 1 {
		let mut forged = vec![0x40];
		forged.extend_from_slice(&cid);
		forged.extend_from_slice(&[sent as u8; 64]);
		let now = pair.time;
		pair.server.receive_from(now, None, &forged, from);
		pair.server.receive_only(now, client_addr);
		let server = pair.server_conn_mut(server_ch);
		assert_eq!(server.path_state(PathId(1)), None, "no path opened");
		let expected = (sent > INTEGRITY_LIMIT).then_some(TransportErrorCode::AEAD_LIMIT_REACHED);
		assert_eq!(transport_error(server), expected, "after {sent} failed opens");
	}
}

/// A path the client opens before it hears the server's key update, in the phase the server left,
/// opens at the server, which still keeps that phase's keys, and validates
#[test]
fn path_opens_in_the_phase_the_server_left() {
	let _guard = subscribe();
	let (mut pair, client_ch, server_ch) = connected(2, Link::default());
	assert!(pair.server_conn_mut(server_ch).force_key_update());
	let phase = pair.client_conn_mut(client_ch).key_phase();
	assert_ne!(pair.server_conn_mut(server_ch).key_phase(), phase);
	let open = to_server(&pair, SECOND);
	let now = pair.time;
	let id = pair.client_conn_mut(client_ch).open_path(now, open).unwrap();
	pair.drive_client();
	assert_eq!(pair.client_conn_mut(client_ch).key_phase(), phase);
	// The client's first packet on the new path, in the phase the server left
	let at = pair.server.inbound_from.back().expect("sent on the new path").0;
	pair.time = at;
	let client_addr = pair.client.addr;
	pair.server.receive_only(at, client_addr);
	let server = pair.server_conn_mut(server_ch);
	assert_eq!(
		server.path_state(id),
		Some(State::Validating),
		"opened on its first packet"
	);
	assert!(server.stats().frame_rx.path_challenge > 0, "read its challenge");
	pair.drive();
	for conn in both(&mut pair) {
		assert_eq!(conn.path_state(id), Some(State::Live));
		assert!(!conn.is_closed());
	}
	let phase = pair.server_conn_mut(server_ch).key_phase();
	assert_eq!(pair.client_conn_mut(client_ch).key_phase(), phase);
}

/// A path the client opens on its next key update, which it starts while the server still keeps
/// the keys from before the last, opens at the server, which follows the update from that path's
/// first packet and answers its challenge
#[test]
fn path_opens_on_the_next_key_update() {
	let _guard = subscribe();
	let (mut pair, client_ch, server_ch) = connected(2, Link::default());
	assert!(pair.client_conn_mut(client_ch).force_key_update());
	pair.client_conn_mut(client_ch).ping();
	pair.drive();
	assert!(pair.server_conn_mut(server_ch).holds_prev_keys());
	let phase = pair.server_conn_mut(server_ch).key_phase();
	assert_eq!(pair.client_conn_mut(client_ch).key_phase(), phase);
	// Path 0 reaches the server no more, so the update arrives on the new path alone
	pair.to_server.loss = 1.0;
	pair.client_conn_mut(client_ch).force_key_update_early();
	let open = to_server(&pair, SECOND);
	let now = pair.time;
	let id = pair.client_conn_mut(client_ch).open_path(now, open).unwrap();
	pair.drive_client();
	let at = pair.server.inbound_from.back().expect("sent on the new path").0;
	pair.time = at;
	let client_addr = pair.client.addr;
	pair.server.receive_only(at, client_addr);
	let phase = pair.client_conn_mut(client_ch).key_phase();
	let server = pair.server_conn_mut(server_ch);
	assert_eq!(
		server.path_state(id),
		Some(State::Validating),
		"opened on its first packet"
	);
	assert_eq!(server.key_phase(), phase, "followed the update");
	assert!(server.stats().frame_rx.path_challenge > 0, "read its challenge");
	pair.to_server.loss = 0.0;
	pair.drive();
	for conn in both(&mut pair) {
		assert_eq!(conn.path_state(id), Some(State::Live));
		assert!(!conn.is_closed());
	}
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

/// Repeatedly losing HANDSHAKE_DONE must not spend the new path's validation window.
#[test]
fn open_path_delayed_confirmation() {
	let _guard = subscribe();
	let (mut pair, config) = pair(Some(2), Some(2));
	pair.add_path(SECOND);
	let server_addr = pair.server.addr;
	let client_ch = pair.begin_connect(config);
	pair.drive_client();
	pair.drive_server();
	let now = pair.time;
	pair.client.receive_only(now, server_addr);
	let open = to_server(&pair, SECOND);
	let id = pair.client_conn_mut(client_ch).open_path(now, open).unwrap();
	pair.to_client.loss = 1.0;
	let end = now.saturating_add(Duration::from_secs(5));
	while pair.time < end {
		assert!(pair.step());
	}
	let server_ch = *pair.server.connections.keys().next().unwrap();
	assert!(pair.server_conn_mut(server_ch).stats().frame_tx.handshake_done > 1);
	let client = pair.client_conn_mut(client_ch);
	assert!(peek(|waiter| client.poll_handshake_confirmed(waiter)).is_pending());
	assert_eq!(client.path_state(id), Some(State::Validating));
	assert_eq!(client.path_idle_at(id), None);
	assert_eq!(client.keep_alive_at(id), None);
	pair.to_client.loss = 0.0;
	pair.drive();
	assert_eq!(pair.client_conn_mut(client_ch).path_state(id), Some(State::Live));
}

/// Open path 2 after MAX_PATH_ID but before PATH_NEW_CONNECTION_ID.
fn waiting_for_cid() -> (Pair, ConnectionHandle, ConnectionHandle) {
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
	(pair, client_ch, server_ch)
}

#[test]
fn open_path_delayed_connection_id() {
	let _guard = subscribe();
	let (mut pair, client_ch, server_ch) = waiting_for_cid();
	// Let the client run its timers before delivering the server's queued IDs.
	pair.time = pair.time.saturating_add(Duration::from_secs(5));
	pair.client.drive_outgoing(pair.time);
	let client = pair.client_conn_mut(client_ch);
	let id = PathId(2);
	assert_eq!(client.path_state(id), Some(State::Validating));
	assert_eq!(client.path_idle_at(id), None);
	assert_eq!(client.keep_alive_at(id), None);
	pair.drive();
	assert_eq!(pair.client_conn_mut(client_ch).path_state(id), Some(State::Live));
	assert_eq!(pair.server_conn_mut(server_ch).path_state(id), Some(State::Live));
}

/// A path the client opens as soon as the server raises its path limit, before the server's
/// connection ID for it arrives, asks for one only if the ID still has not arrived when it next
/// sends: one that arrives first leaves it nothing to send for it
#[test]
fn open_path_before_its_connection_id() {
	let _guard = subscribe();
	let (mut pair, client_ch, server_ch) = waiting_for_cid();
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
	assert!(
		pair.server.endpoint.path_cids(server_ch, PathId::ZERO).is_empty(),
		"the server still routes path 0's connection IDs"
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
	carry_on(pair.client_conn_mut(client_ch), id);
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
		local_ip: None,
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
	// The last report's ACK leaves the two idle deadlines a flight apart. Advance
	// both clocks before delivering either PATH_ABANDON, so each end has to time
	// out the path itself rather than learning of its abandonment from the peer.
	let deadlines = both(&mut pair).map(|conn| conn.path_idle_at(id).unwrap());
	let first = deadlines[0].min(deadlines[1]);
	let before = first.saturating_sub(pair.latency);
	let span = before - pair.time;
	keep_busy(&mut pair, client_ch, span);
	pair.time = deadlines[0].max(deadlines[1]);
	let now = pair.time;
	for conn in both(&mut pair) {
		conn.handle_timeout(now);
	}
	pair.drive();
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

/// The path left alone once another is freed runs no idle timer of its own, which nothing would
/// restart, so it never times out while it carries traffic, and stays open as another path opens
#[test]
fn lone_path_left_runs_no_idle_timer() {
	let _guard = subscribe();
	let (mut pair, config) = pair(Some(3), Some(3));
	pair.latency = Duration::from_millis(20);
	let mut config = config;
	config.transport.idle_timeout = Some(Duration::from_secs(3));
	let (client_ch, server_ch) = pair.connect_with(config);
	pair.add_path(SECOND);
	pair.add_path(Local(2));
	let id = open_second(&mut pair, client_ch, server_ch);
	let now = pair.time;
	pair.client_conn_mut(client_ch).abandon_path(now, id).unwrap();
	keep_busy(&mut pair, client_ch, Duration::from_secs(1));
	for conn in both(&mut pair) {
		assert_eq!(conn.paths(), [PathId::ZERO], "freed");
		assert_eq!(conn.path_idle_at(PathId::ZERO), None);
		events(conn);
	}
	// Busy past the idle timeout, then another path opens
	keep_busy(&mut pair, client_ch, Duration::from_secs(4));
	let open = to_server(&pair, Local(2));
	let now = pair.time;
	let third = pair.client_conn_mut(client_ch).open_path(now, open).unwrap();
	keep_busy(&mut pair, client_ch, Duration::from_secs(1));
	for conn in both(&mut pair) {
		assert_eq!(conn.path_state(third), Some(State::Live));
		assert_eq!(conn.path_state(PathId::ZERO), Some(State::Live));
		assert!(
			!events(conn).iter().any(|event| event.id == PathId::ZERO),
			"path 0 changed"
		);
	}
}

/// A path whose idle timeout ran out while the only other path still validates stays timed out
/// as a third path opens meanwhile, and is abandoned as soon as the validating one validates
#[test]
fn idle_path_stays_timed_out_as_another_opens() {
	let _guard = subscribe();
	let (mut pair, config) = pair(Some(3), Some(3));
	pair.latency = Duration::from_millis(20);
	let mut config = config;
	config.transport.idle_timeout = Some(Duration::from_secs(5));
	let (client_ch, server_ch) = pair.connect_with(config);
	let second = pair.add_path(SECOND);
	let third = pair.add_path(Local(2));
	let start = pair.time;
	// Path 0 stops reaching the server
	pair.to_server.loss = 1.0;
	keep_busy(&mut pair, client_ch, Duration::from_millis(4500));
	let open = to_server(&pair, SECOND);
	let now = pair.time;
	let id = pair.client_conn_mut(client_ch).open_path(now, open).unwrap();
	pair.drive_client();
	// Past the client's first packet on path 1, which opens it at the server, what the client sends
	// there is held, its answer to the server's challenge too, while the server's path 0 runs out
	// its idle timeout, 5 s after it last heard
	let server_addr = pair.server.addr;
	let until = start.saturating_add(Duration::from_millis(5200));
	let mut held = Vec::new();
	while pair.time < until || pair.client_conn_mut(client_ch).stats().frame_tx.path_response == 0 {
		assert!(
			pair.time < start.saturating_add(Duration::from_secs(8)),
			"never answered"
		);
		pair.drive_server();
		let now = pair.time;
		pair.client.drive(now, server_addr);
		held.extend(
			mem::take(&mut pair.client.outbound_on)
				.into_iter()
				.map(|(_, _, datagram)| datagram),
		);
		pair.client.outbound.clear();
		let next = min_opt(pair.client.next_wakeup(), pair.server.next_wakeup()).map_or(until, |next| next.min(until));
		pair.time = next.max(pair.time.saturating_add(Duration::from_micros(1)));
	}
	let server = pair.server_conn_mut(server_ch);
	assert_eq!(server.path_state(id), Some(State::Validating));
	assert_eq!(server.path_state(PathId::ZERO), Some(State::Live));

	// A third path opens, and its first packet reaches the server ahead of the held answer
	let open = to_server(&pair, Local(2));
	let now = pair.time;
	let next = pair.client_conn_mut(client_ch).open_path(now, open).unwrap();
	pair.client.drive(now, server_addr);
	let third_addr = pair.extra[third].addr;
	for (local, _, datagram) in mem::take(&mut pair.client.outbound_on) {
		match local == SECOND {
			true => held.push(datagram),
			false => pair.server.receive_from(now, None, &datagram, third_addr),
		}
	}
	let client_addr = pair.client.addr;
	pair.server.receive_only(now, client_addr);
	let server = pair.server_conn_mut(server_ch);
	assert_eq!(server.path_state(next), Some(State::Validating));
	assert_eq!(server.path_state(PathId::ZERO), Some(State::Live));

	let second_addr = pair.extra[second].addr;
	for datagram in held {
		pair.server.receive_from(now, None, &datagram, second_addr);
	}
	pair.server.receive_only(now, client_addr);
	let server = pair.server_conn_mut(server_ch);
	assert_eq!(server.path_state(id), Some(State::Live));
	assert_eq!(
		server.path_state(PathId::ZERO),
		Some(State::Abandoned(Reason::TimedOut)),
		"the timed out path is abandoned"
	);
}

/// Data leaving a path the peer abandoned while none is live moves to an open path holding a
/// connection ID of the peer's, which can send, before one that holds none
#[test]
fn data_moves_to_a_path_that_can_send() {
	let _guard = subscribe();
	let (mut pair, config) = pair(Some(3), Some(3));
	pair.add_path(SECOND);
	pair.add_path(Local(2));
	let server_addr = pair.server.addr;
	let client_ch = pair.begin_connect(config);
	pair.drive_client();
	pair.drive_server();
	let now = pair.time;
	pair.client.receive_only(now, server_addr);
	let server_ch = *pair.server.connections.keys().next().unwrap();
	// A connection ID for path 2, but none yet for path 1, reaches the client with the
	// HANDSHAKE_DONE
	let packet =
		pair.server_conn_mut(server_ch)
			.forge_packet(now, SpaceId::Data, &[new_cid(2, 0), vec![0x1e]].concat());
	pair.client.inbound.push_back((now, None, packet.as_slice().into()));
	pair.client.receive_only(now, server_addr);
	let client = pair.client_conn_mut(client_ch);
	assert!(peek(|waiter| client.poll_handshake_confirmed(waiter)).is_ready());
	assert!(!client.has_remote_cid(PathId(1)));
	assert!(client.has_remote_cid(PathId(2)));
	for (local, id) in [(SECOND, PathId(1)), (Local(2), PathId(2))] {
		assert_eq!(client.open_path(now, path::Open::new(local, server_addr)), Ok(id));
	}
	// The server abandons path 0 before either validates
	let packet = pair
		.server_conn_mut(server_ch)
		.forge_packet(now, SpaceId::Data, &abandon(0, VarInt(0)));
	pair.client.inbound.push_back((now, None, packet.as_slice().into()));
	pair.client.receive_only(now, server_addr);
	let client = pair.client_conn_mut(client_ch);
	assert_eq!(transport_error(client), None);
	assert_matches!(client.path_state(PathId::ZERO), Some(State::Abandoned(_)));
	assert_eq!(client.path_state(PathId(1)), Some(State::Validating));
	assert_eq!(client.path_state(PathId(2)), Some(State::Validating));
	assert_eq!(client.data_path_id(), PathId(2));
}

/// The idle timeout is shorter than the new path's first round trip.
#[test]
fn path_idle_allows_a_slow_path_to_validate() {
	let _guard = subscribe();
	let (mut pair, mut config) = pair(Some(2), Some(2));
	config.transport.idle_timeout = Some(Duration::from_secs(1));
	let (client_ch, _) = pair.connect_with(config);
	let slow = pair.add_path(SECOND);
	pair.extra[slow].latency = Duration::from_millis(750);
	let open = to_server(&pair, SECOND);
	let now = pair.time;
	let id = pair.client_conn_mut(client_ch).open_path(now, open).unwrap();

	keep_busy(&mut pair, client_ch, Duration::from_secs(2));
	assert_eq!(pair.client_conn_mut(client_ch).path_state(id), Some(State::Live));
}

/// An abandoned path with a long round trip drains on its own probe timeout, but stretches neither
/// how long the old keys are kept after a key update nor the idle timeout, which take the open
/// paths' alone
#[test]
fn abandoned_slow_path_stretches_no_deadline() {
	let _guard = subscribe();
	const IDLE: Duration = Duration::from_secs(4);
	let (mut pair, config) = pair(Some(2), Some(2));
	pair.latency = Duration::from_millis(20);
	let mut config = config;
	config.transport.idle_timeout = Some(IDLE);
	let (client_ch, server_ch) = pair.connect_with(config);
	let slow = pair.add_path(SECOND);
	pair.extra[slow].latency = Duration::from_secs(1);
	let open = to_server(&pair, SECOND);
	let now = pair.time;
	let id = pair.client_conn_mut(client_ch).open_path(now, open).unwrap();
	// Path 0 stays busy, so it does not idle out while the slow path validates
	keep_busy(&mut pair, client_ch, Duration::from_secs(6));
	for conn in both(&mut pair) {
		assert_eq!(conn.path_state(id), Some(State::Live));
		assert_eq!(conn.path_state(PathId::ZERO), Some(State::Live));
	}
	let now = pair.time;
	pair.client_conn_mut(client_ch).abandon_path(now, id).unwrap();
	keep_busy(&mut pair, client_ch, Duration::from_millis(500));
	assert_eq!(
		pair.client_conn_mut(client_ch).path_state(id),
		Some(State::Abandoned(Reason::Local))
	);

	// The old keys go three of path 0's probe timeouts after the update ends
	assert!(pair.client_conn_mut(client_ch).force_key_update());
	keep_busy(&mut pair, client_ch, Duration::from_secs(1));
	let phase = pair.server_conn_mut(server_ch).key_phase();
	let client = pair.client_conn_mut(client_ch);
	assert_eq!(client.key_phase(), phase);
	assert!(
		!client.holds_prev_keys(),
		"kept for the abandoned path's probe timeouts"
	);
	assert_eq!(
		client.path_state(id),
		Some(State::Abandoned(Reason::Local)),
		"drained on path 0's probe timeout"
	);

	// With path 0, the one open path, down, the connection idles out after its idle timeout
	for link in [&mut pair.to_server, &mut pair.to_client] {
		link.loss = 1.0;
	}
	let cut = pair.time;
	step_until(&mut pair, Duration::from_secs(30), |pair| {
		pair.client_conn_mut(client_ch).is_closed()
	});
	assert_matches!(pair.client_conn_mut(client_ch).error(), Some(ConnectionError::TimedOut));
	let idle = pair.time - cut;
	assert!(idle < IDLE + Duration::from_millis(100), "idled out after {idle:?}");
}

// Connection IDs and reset tokens

/// The client issues its second path's CIDs, with their reset tokens, before that path opens:
/// once it does, the server expects a stateless reset on it from the client's second address,
/// not the first path's, and from the moment it abandons the path, before freeing it, none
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
	pair.server.endpoint_events_only();
	assert_eq!(
		pair.server_conn_mut(server_ch).path_state(id),
		Some(State::Abandoned(Reason::Local)),
		"not freed yet"
	);
	assert!(!pair.server.endpoint.is_stateless_reset(second, &reset));
	let client_addr = pair.client.addr;
	pair.server.receive_from(now, None, &reset, second);
	pair.server.receive_only(now, client_addr);
	assert!(!pair.server_conn_mut(server_ch).is_closed());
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
	client.requeue_lost_new_cid(id, 1);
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

/// Each end's connection IDs of a path keep rotating every lifetime once the path whose IDs expire
/// first, which the retirement timer was set for, is abandoned and freed before they do
#[test]
fn cids_keep_rotating_once_the_first_to_expire_is_freed() {
	let _guard = subscribe();
	const LIFETIME: Duration = Duration::from_secs(4);
	let (mut pair, config) = rotating(2, LIFETIME);
	pair.latency = Duration::from_millis(20);
	let (client_ch, server_ch) = pair.connect_with(config);
	let start = pair.time;
	pair.add_path(SECOND);
	pair.add_path(Local(2));
	// Path 1 opens and is freed, which lets either end use path ID 2, whose IDs are issued after
	// path 0's and expire after them
	keep_busy(&mut pair, client_ch, Duration::from_millis(500));
	let first = open_second(&mut pair, client_ch, server_ch);
	let now = pair.time;
	pair.client_conn_mut(client_ch).abandon_path(now, first).unwrap();
	step_until(&mut pair, Duration::from_secs(1), |pair| {
		let conn = pair.client_conn_mut(client_ch);
		conn.path_state(first).is_none() && conn.remote_max_path_id() >= Some(PathId(2))
	});
	let open = to_server(&pair, Local(2));
	let now = pair.time;
	let id = pair.client_conn_mut(client_ch).open_path(now, open).unwrap();
	assert_eq!(id, PathId(2));
	keep_busy(&mut pair, client_ch, Duration::from_millis(300));
	// Path 0 is abandoned and freed before its IDs expire
	let now = pair.time;
	pair.client_conn_mut(client_ch).abandon_path(now, PathId::ZERO).unwrap();
	while both(&mut pair).iter().any(|conn| conn.paths() != [id]) {
		keep_busy(&mut pair, client_ch, Duration::from_millis(100));
	}
	assert!(
		pair.time < start.saturating_add(LIFETIME),
		"freed after its IDs expired"
	);
	for _ in 0..4 {
		let issued = |pair: &Pair| {
			let client = pair.client.path_cids(client_ch, id);
			let server = pair.server.path_cids(server_ch, id);
			[client, server].map(|cids| *cids.keys().next_back().expect("routed"))
		};
		let before = issued(&pair);
		keep_busy(&mut pair, client_ch, LIFETIME);
		let after = issued(&pair);
		assert!(after[0] > before[0], "the client's rotated no more");
		assert!(after[1] > before[1], "the server's rotated no more");
	}
	assert!(!pair.client_conn_mut(client_ch).is_closed());
}

/// A NEW_CONNECTION_ID lost while its connection IDs expired goes again with a Retire Prior To no
/// later than its own sequence, which the peer takes, on either route and on any path
#[test]
fn lost_cid_resent_after_its_ids_expired() {
	let _guard = subscribe();
	const LIFETIME: Duration = Duration::from_secs(1);
	for paths in [0, 2] {
		let (mut pair, config) = rotating(paths, LIFETIME);
		pair.latency = Duration::from_millis(20);
		let (client_ch, server_ch) = pair.connect_with(config);
		let id = match paths {
			0 => PathId::ZERO,
			_ => {
				pair.add_path(SECOND);
				open_second(&mut pair, client_ch, server_ch)
			}
		};
		// Until a connection ID expires, Retire Prior To moving past it, before the server retires it
		let deadline = pair.time.saturating_add(3 * LIFETIME);
		let expired = loop {
			if let Some(sequence) = pair.client_conn_mut(client_ch).expired_unretired_cid(id) {
				break sequence;
			}
			assert!(pair.time < deadline, "no connection ID expired on {paths} paths");
			if !pair.step() {
				pair.time = pair.time.saturating_add(Duration::from_millis(1));
			}
		};
		pair.client_conn_mut(client_ch).requeue_lost_new_cid(id, expired);
		keep_busy(&mut pair, client_ch, Duration::from_millis(200));
		let server = pair.server_conn_mut(server_ch);
		assert_eq!(transport_error(server), None, "on {paths} paths");
	}
}

/// A path opened while the peer's retirement of its ID's rotated-out connection ID arrives asks
/// for no more of them than the peer allows, counting those it already asked for
#[test]
fn path_opened_as_its_rotated_cid_retires_stays_within_the_limit() {
	let _guard = subscribe();
	const LIFETIME: Duration = Duration::from_secs(1);
	let (mut pair, config) = rotating(2, LIFETIME);
	pair.latency = Duration::from_millis(20);
	let (client_ch, server_ch) = pair.connect_with(config);
	pair.add_path(SECOND);
	let id = PathId(1);
	// Until the client's one connection ID for path ID 1 rotates and the server sends back its
	// retirement of the one replaced
	let first = pair.server_conn_mut(server_ch).remote_cid(id);
	let deadline = pair.time.saturating_add(3 * LIFETIME);
	while pair.server_conn_mut(server_ch).remote_cid(id) == first {
		assert!(pair.time < deadline, "path ID 1's connection ID never rotated");
		if !pair.step() {
			pair.time = pair.time.saturating_add(Duration::from_millis(1));
		}
	}
	assert_eq!(pair.client_conn_mut(client_ch).local_cids(id), Some(2));
	// The client opens the path just before that retirement arrives
	pair.time = pair.client.inbound.iter().map(|&(at, ..)| at).max().expect("in flight");
	let open = to_server(&pair, SECOND);
	let now = pair.time;
	assert_eq!(pair.client_conn_mut(client_ch).open_path(now, open), Ok(id));
	pair.drive_client();
	keep_busy(&mut pair, client_ch, Duration::from_millis(500));
	let limit = pair.client_conn_mut(client_ch).peer_params_cids_limit();
	for conn in both(&mut pair) {
		assert_eq!(transport_error(conn), None);
	}
	let held = pair.client_conn_mut(client_ch).local_cids(id).unwrap();
	assert!(
		held <= limit,
		"{held} connection IDs over the server's limit of {limit}"
	);
}

/// A PATH_RETIRE_CONNECTION_ID lost after its path was abandoned is not sent again: the path's
/// connection IDs of the peer's went with it
#[test]
fn lost_retirement_of_an_abandoned_path_goes_no_more() {
	let _guard = subscribe();
	let (mut pair, client_ch, server_ch) = connected(2, Link::default());
	let id = open_second(&mut pair, client_ch, server_ch);
	// What the server sends next is lost, the retirement of the client's first ID for path 1 too
	pair.to_client.loss = 1.0;
	pair.extra[0].to_client.loss = 1.0;
	let mut frame = Vec::new();
	NewConnectionId {
		path: Some(VarInt::from_u32(id.0)),
		sequence: pair.client_conn_mut(client_ch).peer_params_cids_limit(),
		retire_prior_to: 1,
		id: ConnectionId::new(&[0xab, 0xcd, 1, 2, 3, 4, 5, 6]),
		reset_token: [0xef; crate::RESET_TOKEN_SIZE].into(),
	}
	.encode(&mut frame);
	let retired = pair.server_conn_mut(server_ch).stats().frame_tx.retire_connection_id;
	client_sends(&mut pair, client_ch, &frame);
	let now = pair.time;
	let server = pair.server_conn_mut(server_ch);
	assert_eq!(transport_error(server), None);
	let retired = match server.stats().frame_tx.retire_connection_id {
		sent if sent > retired => sent,
		_ => panic!("the server retired nothing"),
	};
	server.abandon_path(now, id).unwrap();
	pair.to_client.loss = 0.0;
	pair.extra[0].to_client.loss = 0.0;
	keep_busy(&mut pair, client_ch, Duration::from_secs(2));
	let server = pair.server_conn_mut(server_ch);
	assert_eq!(server.stats().frame_tx.retire_connection_id, retired, "sent again");
	assert_eq!(server.path_state(id), None, "freed");
	assert!(!server.is_closed());
}

// Recovery, keys, and acknowledgement frequency across paths

/// Reordering on the path carrying the data raises that path's packet threshold alone
#[test]
fn reordering_raises_only_its_own_paths_threshold() {
	let _guard = subscribe();
	let (mut pair, client_ch, server_ch) = connected(2, Link::default());
	let id = open_second(&mut pair, client_ch, server_ch);
	carry_on(pair.client_conn_mut(client_ch), id);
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
	carry_on(pair.client_conn_mut(client_ch), id);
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

/// Write 1000 bytes on `s` every 10 ms for `span`, as media short of a bloated link's rate, and
/// read them at the server as they arrive
fn media(pair: &mut Pair, client_ch: ConnectionHandle, server_ch: ConnectionHandle, s: StreamId, span: Duration) {
	let end = pair.time.saturating_add(span);
	let mut next_write = pair.time;
	while pair.time < end {
		if pair.time >= next_write {
			pair.client_send(client_ch, s).write(&mut &[0xab; 1000][..]).unwrap();
			next_write = next_write.saturating_add(Duration::from_millis(10));
		}
		pair.drive_client();
		pair.drive_server();
		let _ = pair.server_streams(server_ch).accept(Dir::Uni);
		let mut recv = pair.server_recv(server_ch, s);
		let mut chunks = recv.test_reader();
		while let Poll::Ready(Ok(Some(_))) = chunks.try_next(usize::MAX) {}
		let wakeups = [pair.client.next_wakeup(), pair.server.next_wakeup(), Some(next_write)];
		pair.time = pair.time.max(wakeups.into_iter().flatten().min().unwrap());
	}
}

/// The bandwidth probe paces only the path carrying data, which alone resends data to probe: a
/// packet another path sends costs it nothing
#[test]
fn bandwidth_probe_paces_only_the_data_path() {
	let _guard = subscribe();
	let (mut pair, client_ch, server_ch) = connected(2, bloated(200_000));
	let id = open_second(&mut pair, client_ch, server_ch);
	pair.client_conn_mut(client_ch).set_probe_target(2_000_000);
	let s = pair
		.client_streams(client_ch)
		.open(Dir::Uni, Default::default())
		.unwrap();
	media(&mut pair, client_ch, server_ch, s, Duration::from_secs(2));
	assert!(
		pair.client_conn_mut(client_ch)
			.path_stats(PathId::ZERO)
			.unwrap()
			.sent_bandwidth_probes
			> 0
	);
	pair.drive();
	// A PATH_CHALLENGE on path 1, which the client answers there
	pair.time = pair.time.saturating_add(Duration::from_millis(100));
	let now = pair.time;
	let credit = pair.client_conn_mut(client_ch).bandwidth_probe_credit(now);
	assert!(credit > 0);
	let challenge = pair
		.server_conn_mut(server_ch)
		.forge_packet_on(now, id, &[0x1a, 1, 2, 3, 4, 5, 6, 7, 8]);
	pair.client.inbound.push_back((now, None, challenge.as_slice().into()));
	let server_addr = pair.server.addr;
	pair.client.receive_only(now, server_addr);
	let mut buf = Vec::new();
	let client = pair.client_conn_mut(client_ch);
	let (_, local) = client.transmit(now, 1, &mut buf).expect("the answer");
	assert_eq!(local, Some(SECOND));
	assert_eq!(client.bandwidth_probe_credit(now), credit, "charged path 1's packet");
}

/// Once the data moves to another path, the bandwidth probe resends what is in flight there as
/// soon as that path's controller probes: nothing it counted on the path it left, whose packet
/// numbers and estimates are that path's own, holds it back. Path 1 carried only its own frames
/// until then, so its controller warms up on the media it now carries.
#[test]
fn bandwidth_probe_follows_the_data_path() {
	let _guard = subscribe();
	let (mut pair, client_ch, server_ch) = connected(2, bloated(200_000));
	let id = open_second(&mut pair, client_ch, server_ch);
	pair.client_conn_mut(client_ch).set_probe_target(2_000_000);
	let s = pair
		.client_streams(client_ch)
		.open(Dir::Uni, Default::default())
		.unwrap();
	media(&mut pair, client_ch, server_ch, s, Duration::from_secs(2));
	assert!(
		pair.client_conn_mut(client_ch)
			.path_stats(PathId::ZERO)
			.unwrap()
			.sent_bandwidth_probes
			> 0
	);
	pair.drive();
	// The data moves to path 1, whose packet numbers are far below path 0's
	let now = pair.time;
	let client = pair.client_conn_mut(client_ch);
	// Each packet takes the path's next number, skipped ones aside, so path 0's last is past this
	let left_at = client.path_stats(PathId::ZERO).unwrap().sent_packets;
	client.abandon_path(now, PathId::ZERO).unwrap();
	assert_eq!(client.data_path_id(), id);
	media(&mut pair, client_ch, server_ch, s, Duration::from_millis(200));
	let client = pair.client_conn_mut(client_ch);
	assert!(
		client.path_stats(id).unwrap().sent_bandwidth_probes > 0,
		"resent nothing in flight on path 1"
	);
	let (newest, _) = client.newest_sent(id).unwrap();
	assert!(
		newest < left_at,
		"path 1 numbered past path 0, so the check proves nothing"
	);
}

/// The server's next key update, which it starts as soon as it may with path 1 carrying its data,
/// while the client still keeps the keys from before the last, which ended on path 0, is followed
/// at once: path 1 carried nothing since, so the client tries the next keys once the old fail
#[test]
fn next_key_update_on_a_path_quiet_since_the_last() {
	let _guard = subscribe();
	let (mut pair, client_ch, server_ch) = connected(2, Link::default());
	let id = open_second(&mut pair, client_ch, server_ch);
	assert!(pair.server_conn_mut(server_ch).force_key_update());
	pair.server_conn_mut(server_ch).ping();
	pair.drive();
	let phase = pair.server_conn_mut(server_ch).key_phase();
	let client = pair.client_conn_mut(client_ch);
	assert_eq!(client.key_phase(), phase);
	assert!(client.holds_prev_keys());
	// Path 0 reaches the client no more, so the next update arrives on path 1 alone
	pair.to_client.loss = 1.0;
	let server = pair.server_conn_mut(server_ch);
	server.force_key_update_early();
	carry_on(server, id);
	server.ping();
	pair.drive_server();
	let at = pair.client.inbound.back().expect("sent on path 1").0;
	pair.time = at;
	let server_addr = pair.server.addr;
	pair.client.receive_only(at, server_addr);
	let phase = pair.server_conn_mut(server_ch).key_phase();
	assert_eq!(pair.client_conn_mut(client_ch).key_phase(), phase, "followed at once");
	pair.to_client.loss = 0.0;
	pair.drive();
	for conn in both(&mut pair) {
		assert!(!conn.is_closed());
		assert_eq!(conn.key_phase(), phase);
	}
}

/// A client keeping an abandoned path with a long round trip, whose peer updates its keys twice in
/// a row, the second time on a path that carried nothing since the first while path 0 is down,
/// reads on: every byte arrives before path 0 heals, long before the abandoned path's probe
/// timeouts would have let the client's old keys go
#[test]
fn second_key_update_with_a_slow_path_abandoned() {
	let _guard = subscribe();
	let (mut pair, client_ch, server_ch) = connected(3, Link::default());
	pair.extra[0].latency = Duration::from_secs(1);
	let slow = open_second(&mut pair, client_ch, server_ch);
	let third = pair.add_path(Local(2));
	let open = to_server(&pair, Local(2));
	let now = pair.time;
	let fast = pair.client_conn_mut(client_ch).open_path(now, open).unwrap();
	keep_busy(&mut pair, client_ch, Duration::from_millis(500));
	let now = pair.time;
	pair.client_conn_mut(client_ch).abandon_path(now, slow).unwrap();
	keep_busy(&mut pair, client_ch, Duration::from_millis(500));
	for conn in both(&mut pair) {
		assert_eq!(conn.path_state(fast), Some(State::Live));
		assert_matches!(conn.path_state(slow), Some(State::Abandoned(_)));
	}
	// The server updates on path 0, and the client follows, while path 2 reaches it no more
	pair.extra[third].to_client.loss = 1.0;
	assert!(pair.server_conn_mut(server_ch).force_key_update());
	pair.server_conn_mut(server_ch).ping();
	keep_busy(&mut pair, client_ch, Duration::from_millis(200));
	let phase = pair.server_conn_mut(server_ch).key_phase();
	assert_eq!(pair.client_conn_mut(client_ch).key_phase(), phase);
	// Path 0 goes down as path 2 comes back, and the server updates again at once, with the data
	// on path 2
	pair.to_server.loss = 1.0;
	pair.to_client.loss = 1.0;
	pair.extra[third].to_client.loss = 0.0;
	let server = pair.server_conn_mut(server_ch);
	server.force_key_update_early();
	carry_on(server, fast);
	carry_on(pair.client_conn_mut(client_ch), fast);
	let start = pair.time;
	transfer(&mut pair, client_ch, server_ch, 100_000, |_| {});
	let took = pair.time - start;
	assert!(took < Duration::from_secs(2), "delivered after {took:?}");
	pair.to_server.loss = 0.0;
	pair.to_client.loss = 0.0;
	keep_busy(&mut pair, client_ch, Duration::from_secs(1));
	let phase = pair.server_conn_mut(server_ch).key_phase();
	for conn in both(&mut pair) {
		assert!(!conn.is_closed());
		assert_eq!(conn.key_phase(), phase);
	}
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
	// The Initial keys are gone: an Initial PING to path 0 goes unread, and closes nothing
	let pings = pair.client_conn_mut(client_ch).stats().frame_rx.ping;
	let ping = pair
		.server_conn_mut(server_ch)
		.forge_packet(now, SpaceId::Initial, &[0x01]);
	pair.client.inbound.push_back((now, None, ping.as_slice().into()));
	pair.client.receive_only(now, server_addr);
	let client = pair.client_conn_mut(client_ch);
	assert!(client.error().is_none());
	assert_eq!(
		client.stats().frame_rx.ping,
		pings,
		"an Initial read with keys already dropped"
	);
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
	carry_on(pair.client_conn_mut(client_ch), id);
	transfer(&mut pair, client_ch, server_ch, 100_000, |_| {});
	pair.drive();
	let client_addr = pair.client.addr;
	let server = pair.server_conn_mut(server_ch);
	assert_eq!(server.path_remote(id), Some(moved));
	assert_eq!(server.path_remote(PathId::ZERO), Some(client_addr));
	assert_eq!(server.path_state(id), Some(State::Live));
	assert!(server.stats().frame_tx.observed_address >= 3);
	assert_eq!(server.stats().frame_rx.observed_address, 0);
	assert_eq!(pair.client_conn_mut(client_ch).observed_address(), Some(client_addr));
}

/// A path that moves before the client's first connection ID for it arrives cannot challenge the new
/// address yet, so waiting for that ID spends none of its validation window
#[test]
fn rebinding_before_the_first_connection_id() {
	let _guard = subscribe();
	let (mut pair, mut config) = pair(Some(2), Some(2));
	pair.latency = Duration::from_millis(20);
	// The client's own validation of path 1 outlasts the wait, as only the server's is under test
	config.transport.initial_rtt = Duration::from_secs(3);
	let (client_ch, server_ch) = pair.connect_with(config);
	pair.add_path(SECOND);
	let id = PathId(1);
	// The server has none of the client's connection IDs for path 1, and path 0 loses the datagram
	// that issues more as the path opens
	pair.server_conn_mut(server_ch).forget_remote_cids(id);
	pair.to_server.loss = 1.0;
	let (now, open) = (pair.time, to_server(&pair, SECOND));
	assert_eq!(pair.client_conn_mut(client_ch).open_path(now, open), Ok(id));
	pair.drive_client();
	pair.to_server.loss = 0.0;
	pair.time = pair.time.saturating_add(pair.latency);
	pair.drive_server();
	let first = pair.extra[0].addr;
	assert_eq!(pair.server_conn_mut(server_ch).path_remote(id), Some(first));

	// The client's NAT rebinds, and a PING, which is not probing, comes from the new port
	let moved = SocketAddr::new(Ipv6Addr::LOCALHOST.into(), pair.next_port());
	pair.extra[0].addr = moved;
	let (now, server_addr) = (pair.time, pair.server.addr);
	let packet = pair.client_conn_mut(client_ch).forge_packet_on(now, id, &[0x01; 32]);
	pair.rules.received(now, moved, server_addr, &packet);
	pair.server.receive_from(now, None, &packet, moved);
	pair.drive_server();
	let server = pair.server_conn_mut(server_ch);
	assert_eq!(server.path_remote(id), Some(moved));
	assert_eq!(server.path_state(id), Some(State::Validating));

	// Beyond three probe timeouts, while path 0 answers and so could carry a PATH_ABANDON
	for _ in 0..50 {
		pair.time = pair.time.saturating_add(Duration::from_millis(100));
		let mut frames = vec![0x01];
		if let Some((newest, _)) = pair.server_conn_mut(server_ch).newest_sent(PathId::ZERO) {
			let mut ranges = ArrayRangeSet::new();
			ranges.insert(newest..newest + 1);
			PathAck::encode(PathId::ZERO, 0, &ranges, None, &mut frames);
		}
		client_sends(&mut pair, client_ch, &frames);
	}
	let server = pair.server_conn_mut(server_ch);
	assert!(!server.has_remote_cid(id));
	assert_eq!(server.path_state(id), Some(State::Validating));

	// The client sends its connection IDs again, and the server validates the new address
	pair.drive();
	assert_eq!(pair.client_conn_mut(client_ch).path_state(id), Some(State::Live));
	let server = pair.server_conn_mut(server_ch);
	assert_eq!(server.path_state(id), Some(State::Live));
	assert_eq!(server.path_remote(id), Some(moved));
}

/// A live path that moves to a new address validates it anew, which the server reports as the path
/// validating, then live again
#[test]
fn live_path_that_moves_reports_validating() {
	let _guard = subscribe();
	let (mut pair, client_ch, server_ch) = connected(2, Link::default());
	let id = open_second(&mut pair, client_ch, server_ch);
	events(pair.server_conn_mut(server_ch));
	let moved = SocketAddr::new(Ipv6Addr::LOCALHOST.into(), pair.next_port());
	pair.extra[0].addr = moved;
	// A PING on path 1 from the new address, which is not probing
	carry_on(pair.client_conn_mut(client_ch), id);
	pair.client_conn_mut(client_ch).ping();
	pair.drive_client();
	let at = pair.server.inbound_from.back().expect("sent on path 1").0;
	pair.time = at;
	let client_addr = pair.client.addr;
	pair.server.receive_only(at, client_addr);
	let server = pair.server_conn_mut(server_ch);
	assert_eq!(server.path_remote(id), Some(moved));
	assert_eq!(server.path_state(id), Some(State::Validating));
	assert_eq!(
		events(server),
		[path::Event {
			id,
			state: State::Validating,
		}]
	);
	pair.drive();
	let server = pair.server_conn_mut(server_ch);
	assert_eq!(server.path_state(id), Some(State::Live));
	assert_eq!(events(server), [path::Event { id, state: State::Live }]);
}

/// A path the client opened before the handshake was confirmed may send once the HANDSHAKE_DONE
/// arrives, which wakes a driver waiting on the client's transmit
#[test]
fn handshake_done_wakes_a_path_waiting_on_confirmation() {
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
	let client = pair.client_conn_mut(client_ch);
	assert!(peek(|waiter| client.poll_handshake_confirmed(waiter)).is_pending());
	assert_eq!(
		client.open_path(now, path::Open::new(SECOND, server_addr)),
		Ok(PathId(1))
	);
	// The driver sends what the client has, the rest of its handshake, and waits
	let driver = Counter::new();
	let mut buf = Vec::new();
	while client.poll_transmit(&driver, now, 1, &mut buf).is_ready() {
		buf.clear();
	}
	assert_eq!(driver.wakes(), 0);
	// A connection ID for path 1, then the HANDSHAKE_DONE
	let cid = pair
		.server_conn_mut(server_ch)
		.forge_packet(now, SpaceId::Data, &new_cid(1, 0));
	pair.client.inbound.push_back((now, None, cid.as_slice().into()));
	pair.client.receive_only(now, server_addr);
	let client = pair.client_conn_mut(client_ch);
	assert!(client.has_remote_cid(PathId(1)));
	assert_eq!(client.path_idle_at(PathId(1)), None);
	assert_eq!(client.keep_alive_at(PathId(1)), None);
	while client.poll_transmit(&driver, now, 1, &mut buf).is_ready() {
		buf.clear();
	}
	let wakes = driver.wakes();
	let done = pair
		.server_conn_mut(server_ch)
		.forge_packet(now, SpaceId::Data, &[0x1e]);
	pair.client.inbound.push_back((now, None, done.as_slice().into()));
	pair.client.receive_only(now, server_addr);
	let client = pair.client_conn_mut(client_ch);
	assert!(peek(|waiter| client.poll_handshake_confirmed(waiter)).is_ready());
	assert!(driver.wakes() > wakes, "the driver waits on");
	let (_, local) = client.transmit(now, 1, &mut buf).expect("path 1 sends");
	assert_eq!(local, Some(SECOND));
}

/// A packet path 1 sends first leaves the data path's pacing deadline standing, so a driver that
/// sleeps until the connection's next timeout before polling again still wakes for the data
#[test]
fn another_paths_transmit_keeps_the_data_paths_pacing() {
	let _guard = subscribe();
	let (mut pair, client_ch, server_ch) = connected(2, bloated(1_000_000));
	let id = open_second(&mut pair, client_ch, server_ch);
	let paced = paced(&mut pair, client_ch);
	let mut buf = Vec::new();
	// A PATH_CHALLENGE on path 1 that the client answers there
	let now = pair.time;
	let challenge = pair
		.server_conn_mut(server_ch)
		.forge_packet_on(now, id, &[0x1a, 1, 2, 3, 4, 5, 6, 7, 8]);
	// Ahead of what is still in flight to arrive later
	let at = pair.client.inbound.partition_point(|&(arrival, ..)| arrival <= now);
	pair.client.inbound.insert(at, (now, None, challenge.as_slice().into()));
	let server_addr = pair.server.addr;
	pair.client.receive_only(now, server_addr);
	let client = pair.client_conn_mut(client_ch);
	let (_, local) = client.transmit(now, 1, &mut buf).expect("the answer");
	assert_eq!(local, Some(SECOND));
	let next = client.poll_timeout().unwrap();
	assert!(next <= paced, "woken {:?} after the pacer", next - paced);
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

/// Write until the client's data waits on its pacer, which wakes it sooner than anything else,
/// and return when the pacer releases it
fn paced(pair: &mut Pair, client_ch: ConnectionHandle) -> Instant {
	let s = pair
		.client_streams(client_ch)
		.open(Dir::Uni, Default::default())
		.unwrap();
	// Queue a burst before driving either end. A write per wakeup can leave the
	// sender congestion-limited until the unread stream runs out of credit.
	pair.client_send(client_ch, s)
		.write(&mut &[0xab; 64 * 1024][..])
		.unwrap();
	pair.drive_client();
	let now = pair.time;
	let client = pair.client_conn_mut(client_ch);
	let next = client.poll_timeout().unwrap();
	assert!(client.pacing_release(now).is_some() && next < now.saturating_add(Duration::from_millis(2)));
	next
}

/// The data path's pacing deadline stands when its own transmit sends a keep-alive probe first,
/// which asks the pacer nothing
#[test]
fn data_paths_keep_alive_probe_keeps_its_pacing() {
	let _guard = subscribe();
	let (mut pair, client_ch, server_ch) = connected(2, bloated(1_000_000));
	open_second(&mut pair, client_ch, server_ch);
	let paced = paced(&mut pair, client_ch);
	let mut buf = Vec::new();
	let now = pair.time;
	let client = pair.client_conn_mut(client_ch);
	client.queue_keep_alive_probe(PathId::ZERO);
	let (_, local) = client.transmit(now, 1, &mut buf).expect("the probe");
	assert_eq!(local, None);
	let next = client.poll_timeout().unwrap();
	assert!(next <= paced, "woken {:?} after the pacer", next - paced);
}

/// The abandoned paths' acknowledgements leave the frames beside them room however many ranges
/// the peer left them: those not due go behind the data, and those due take no more than half
/// the room the data would have
#[test]
fn abandoned_paths_acks_leave_the_data_room() {
	let _guard = subscribe();
	for due in [false, true] {
		let (mut pair, client_ch, server_ch) = connected(4, Link::default());
		let mut ids = vec![open_second(&mut pair, client_ch, server_ch)];
		for local in [Local(2), Local(3)] {
			pair.add_path(local);
			let open = to_server(&pair, local);
			let now = pair.time;
			let id = pair.client_conn_mut(client_ch).open_path(now, open).unwrap();
			step_until(&mut pair, Duration::from_secs(2), |pair| {
				both(pair).iter().all(|conn| conn.path_state(id) == Some(State::Live))
			});
			ids.push(id);
		}
		let now = pair.time;
		let client = pair.client_conn_mut(client_ch);
		for &id in &ids {
			client.abandon_path(now, id).unwrap();
			// About 370 bytes of PATH_ACK each, together nearly a whole packet
			client.spread_acks(id, 40, due, now);
		}
		let s = pair
			.client_streams(client_ch)
			.open(Dir::Uni, Default::default())
			.unwrap();
		pair.client_send(client_ch, s).write(&mut &[0xab; 4000][..]).unwrap();
		let mut buf = Vec::new();
		let deadline = now.saturating_add(Duration::from_secs(1));
		let bytes = loop {
			let now = pair.time;
			assert!(now < deadline, "sent no data");
			let client = pair.client_conn_mut(client_ch);
			buf.clear();
			if client.transmit(now, 1, &mut buf).is_some()
				&& let Some((_, bytes)) = client.newest_sent(PathId::ZERO).filter(|&(_, bytes)| bytes > 0)
			{
				break bytes;
			}
			pair.time = client.poll_timeout().unwrap_or(deadline).max(now);
		};
		assert!(bytes >= 500, "{bytes} bytes of data beside the ACKs, due: {due}");
	}
}

/// A loss probe that takes an old packet's frames sends none for a path abandoned since, and
/// pings rather than go out with nothing that elicits an acknowledgement
#[test]
fn probe_sends_no_frames_of_an_abandoned_path() {
	let _guard = subscribe();
	let (mut pair, client_ch, server_ch) = connected(2, Link::default());
	let id = open_second(&mut pair, client_ch, server_ch);
	// What the client sends on path 0 from now on is lost, a PATH_NEW_CONNECTION_ID for path 1
	// first
	pair.to_server.loss = 1.0;
	let client = pair.client_conn_mut(client_ch);
	let newest = client.newest_local_cid(id);
	client.requeue_lost_new_cid(id, newest);
	pair.drive_client();
	let now = pair.time;
	pair.client_conn_mut(client_ch).abandon_path(now, id).unwrap();
	pair.drive_client();
	let sent = |pair: &mut Pair| {
		let frames = pair.client_conn_mut(client_ch).stats().frame_tx;
		(frames.new_connection_id, frames.ping + frames.immediate_ack)
	};
	let (cids, pings) = sent(&mut pair);
	// Through the probe timeouts that follow
	let end = pair.time.saturating_add(Duration::from_secs(2));
	step_until(&mut pair, Duration::from_secs(3), |pair| pair.time >= end);
	let (cids_after, pings_after) = sent(&mut pair);
	assert_eq!(cids_after, cids, "sent path 1's connection ID again");
	assert!(pings_after > pings, "probed with nothing to elicit an acknowledgement");
}

/// A late packet on a path abandoned once its probe timeout fired brings no loss probe forward:
/// the path sends nothing more
#[test]
fn late_packet_on_an_abandoned_path_arms_no_probe() {
	let _guard = subscribe();
	let (mut pair, client_ch, server_ch) = connected(2, Link::default());
	let id = open_second(&mut pair, client_ch, server_ch);
	let real = pair.extra[0].addr;
	// The server's data goes on path 1, which then carries nothing either way
	carry_on(pair.server_conn_mut(server_ch), id);
	pair.extra[0].to_client.loss = 1.0;
	pair.extra[0].to_server.loss = 1.0;
	let s = pair
		.server_streams(server_ch)
		.open(Dir::Uni, Default::default())
		.unwrap();
	pair.server_send(server_ch, s).write(&mut &[0xab; 4000][..]).unwrap();
	let end = pair.time.saturating_add(Duration::from_secs(1));
	step_until(&mut pair, Duration::from_secs(2), |pair| pair.time >= end);
	let now = pair.time;
	pair.server_conn_mut(server_ch).abandon_path(now, id).unwrap();
	assert_eq!(pair.server_conn_mut(server_ch).loss_detection_at(id), None);
	// The client, yet to hear of it, sends on path 1 once more
	let server_addr = pair.server.addr;
	let packet = pair.client_conn_mut(client_ch).forge_packet_on(now, id, &[0x01]);
	pair.rules.received(now, real, server_addr, &packet);
	pair.server.receive_from(now, None, &packet, real);
	let client_addr = pair.client.addr;
	pair.server.receive_only(now, client_addr);
	assert_eq!(pair.server_conn_mut(server_ch).loss_detection_at(id), None);
}

/// A late PATH_ACK of an abandoned path credits what it acknowledges but declares nothing lost:
/// what the path had in flight went again on another path already
#[test]
fn late_ack_of_an_abandoned_path_declares_nothing_lost() {
	let _guard = subscribe();
	let (mut pair, client_ch, server_ch) = connected(2, Link::default());
	let id = open_second(&mut pair, client_ch, server_ch);
	carry_on(pair.server_conn_mut(server_ch), id);
	pair.extra[0].to_client.loss = 1.0;
	let s = pair
		.server_streams(server_ch)
		.open(Dir::Uni, Default::default())
		.unwrap();
	pair.server_send(server_ch, s).write(&mut &[0xab; 8000][..]).unwrap();
	pair.drive_server();
	let (newest, _) = pair.server_conn_mut(server_ch).newest_sent(id).unwrap();
	let now = pair.time;
	pair.server_conn_mut(server_ch).abandon_path(now, id).unwrap();
	// The client acknowledges only the newest packet of path 1, late, on path 0
	let mut ranges = ArrayRangeSet::new();
	ranges.insert(newest..newest + 1);
	let mut frame = Vec::new();
	PathAck::encode(id, 0, &ranges, None, &mut frame);
	client_sends(&mut pair, client_ch, &frame);
	let server = pair.server_conn_mut(server_ch);
	assert_eq!(transport_error(server), None);
	assert_eq!(server.path_stats(id).expect("draining").lost_packets, 0);
}

/// A path that idled out while the only other path was validating a new address gives way once
/// that path falls back to the address it left, live again
#[test]
fn idle_path_gives_way_once_the_other_falls_back() {
	let _guard = subscribe();
	let idle = Duration::from_secs(5);
	let (mut pair, mut config) = pair(Some(2), Some(2));
	config.transport.idle_timeout = Some(idle);
	pair.latency = Duration::from_millis(20);
	let (client_ch, server_ch) = pair.connect_with(config);
	pair.add_path(SECOND);
	let one = open_second(&mut pair, client_ch, server_ch);
	// The server stops hearing path 0
	pair.to_server.loss = 1.0;
	let (real, server_addr) = (pair.extra[0].addr, pair.server.addr);
	let step = |pair: &mut Pair, span: Duration, from: Option<SocketAddr>| {
		let end = pair.time.saturating_add(span);
		if let Some(from) = from {
			let now = pair.time;
			let packet = pair.client_conn_mut(client_ch).forge_packet_on(now, one, &[0x01]);
			pair.rules.received(now, from, server_addr, &packet);
			pair.server.receive_from(now, None, &packet, from);
		}
		while pair.time < end {
			pair.drive_client();
			pair.drive_server();
			let next = min_opt(pair.client.next_wakeup(), pair.server.next_wakeup()).unwrap_or(end);
			pair.time = next.max(pair.time.saturating_add(Duration::from_micros(100))).min(end);
		}
	};
	// Path 1 heard until just before path 0's idle timer runs out at the server
	loop {
		let now = pair.time;
		let left = pair
			.server_conn_mut(server_ch)
			.path_idle_at(PathId::ZERO)
			.unwrap()
			.saturating_duration_since(now);
		if left <= Duration::from_millis(30) {
			break;
		}
		step(
			&mut pair,
			Duration::from_millis(100).min(left - Duration::from_millis(30)),
			Some(real),
		);
	}
	// Path 1 moves to another address, whose probe goes unanswered
	pair.extra[0].to_client.loss = 1.0;
	let elsewhere = SocketAddr::new(Ipv6Addr::LOCALHOST.into(), pair.next_port());
	step(&mut pair, Duration::from_millis(1), Some(elsewhere));
	// Path 0 runs out with no other path live, so it waits
	step(&mut pair, Duration::from_millis(60), None);
	assert_eq!(pair.server_conn_mut(server_ch).path_state(one), Some(State::Validating));
	assert_eq!(pair.server_conn_mut(server_ch).path_idle_at(PathId::ZERO), None);
	// Path 1 falls back to the address it left
	step(&mut pair, Duration::from_millis(1_500), None);
	assert_eq!(pair.server_conn_mut(server_ch).path_state(one), Some(State::Live));
	pair.extra[0].to_client.loss = 0.0;
	for _ in 0..100 {
		step(&mut pair, Duration::from_millis(100), Some(real));
	}
	assert_ne!(
		pair.server_conn_mut(server_ch).path_state(PathId::ZERO),
		Some(State::Live)
	);
}

/// A path that carries no data sending at its own pacing deadline leaves the data path's, which
/// comes later, standing: each path keeps its own
#[test]
fn another_paths_paced_send_keeps_the_data_paths_pacing() {
	let _guard = subscribe();
	let (mut pair, config) = pair(Some(2), Some(2));
	// Path 0 slow to pace, path 1 quick
	pair.latency = Duration::from_millis(100);
	let (client_ch, server_ch) = pair.connect_with(config);
	pair.add_path(SECOND);
	pair.extra[0].latency = Duration::from_millis(5);
	let id = open_second(&mut pair, client_ch, server_ch);
	let start = pair.time;
	// Write on `path` as the data path until its pacer holds the rest back
	let paced = |pair: &mut Pair, path: PathId| {
		let s = pair
			.client_streams(client_ch)
			.open(Dir::Uni, Default::default())
			.unwrap();
		carry_on(pair.client_conn_mut(client_ch), path);
		let now = pair.time;
		for _ in 0..200 {
			let _ = pair.client_send(client_ch, s).write(&mut &[0xab; 1200][..]);
			let mut buf = Vec::new();
			if pair.client_conn_mut(client_ch).transmit(now, 1, &mut buf).is_none() {
				return pair.client_conn_mut(client_ch).poll_timeout().unwrap();
			}
		}
		panic!("never paced");
	};
	// Path 1's pacer holds its answer to a challenge until its own deadline
	let other = paced(&mut pair, id);
	let challenge = pair
		.server_conn_mut(server_ch)
		.forge_packet_on(start, id, &[0x1a, 1, 2, 3, 4, 5, 6, 7, 8]);
	let at = pair.client.inbound.partition_point(|&(arrival, ..)| arrival <= start);
	pair.client
		.inbound
		.insert(at, (start, None, challenge.as_slice().into()));
	let server_addr = pair.server.addr;
	pair.client.receive_only(start, server_addr);
	// Path 0, the data path now, paced too, its deadline later
	paced(&mut pair, PathId::ZERO);
	assert!(
		other < start.saturating_add(Duration::from_millis(1)),
		"path 1 paced {:?}",
		other - start
	);
	// Path 1's deadline comes, and it answers
	let client = pair.client_conn_mut(client_ch);
	client.handle_timeout(other);
	let mut buf = Vec::new();
	let (_, local) = client.transmit(other, 1, &mut buf).expect("the answer");
	assert_eq!(local, Some(SECOND));
	// The data path's pacer still wakes the connection, well before any other timer
	let next = client.poll_timeout().unwrap();
	assert!(
		next < start.saturating_add(Duration::from_millis(20)),
		"woken {:?} after the start",
		next - start
	);
}

/// Deliver `frames` to the client in a 1-RTT packet of the server's on its data path, now, and
/// let the client take it alone
pub(super) fn server_sends(pair: &mut Pair, server_ch: ConnectionHandle, frames: &[u8]) {
	let now = pair.time;
	let packet = pair.server_conn_mut(server_ch).forge_packet(now, SpaceId::Data, frames);
	let at = pair.client.inbound.partition_point(|&(arrival, ..)| arrival <= now);
	pair.client.inbound.insert(at, (now, None, packet.as_slice().into()));
	let server_addr = pair.server.addr;
	pair.client.receive_only(now, server_addr);
}

/// A loss probe on the one path left takes an old packet's PATH_NEW_CONNECTION_ID of a path ID
/// gone since, and sends a PING rather than nothing: an ID never opened and spent by the peer's
/// PATH_ABANDON, the same after `quiet` non-eliciting packets that make the probe acknowledge
/// them too, or a path opened and freed
fn last_path_probe(freed: bool, quiet: usize) {
	let (mut pair, config) = pair(Some(2), Some(2));
	// Path 0 slow, so path 1 drains and is freed before path 0's probe timeout
	pair.latency = Duration::from_millis(150);
	let (client_ch, server_ch) = pair.connect_with(config);
	pair.add_path(SECOND);
	pair.extra[0].latency = Duration::from_millis(5);
	let id = match freed {
		true => open_second(&mut pair, client_ch, server_ch),
		false => PathId(1),
	};
	// A peer without ACK_FREQUENCY, whose probes have no IMMEDIATE_ACK to carry
	pair.client_conn_mut(client_ch).disable_peer_ack_frequency();
	// What the client sends from now on is lost, a PATH_NEW_CONNECTION_ID for path 1 first
	pair.to_server.loss = 1.0;
	pair.extra[0].to_server.loss = 1.0;
	let client = pair.client_conn_mut(client_ch);
	let newest = client.newest_local_cid(id);
	client.requeue_lost_new_cid(id, newest);
	pair.drive_client();
	if freed {
		let now = pair.time;
		pair.client_conn_mut(client_ch).abandon_path(now, id).unwrap();
		pair.drive_client();
	}
	server_sends(&mut pair, server_ch, &abandon(1, VarInt::from_u32(0)));
	for _ in 0..quiet {
		server_sends(&mut pair, server_ch, &[0x00; 4]);
	}
	pair.to_client.loss = 1.0;
	pair.extra[0].to_client.loss = 1.0;
	// What the client still sends at once, its answering PATH_ABANDON among it, goes before path
	// 0's probe timeout, hundreds of milliseconds on
	let settled = pair.time.saturating_add(Duration::from_millis(50));
	pair.drive_client();
	while let Some(at) = pair.client.next_wakeup().filter(|&at| at < settled) {
		pair.time = at.max(pair.time);
		pair.drive_client();
	}
	let sent = |pair: &mut Pair| {
		let stats = pair.client_conn_mut(client_ch).stats();
		(
			stats.udp_tx.datagrams,
			stats.frame_tx.ping + stats.frame_tx.immediate_ack,
			stats.frame_tx.new_connection_id,
		)
	};
	let (datagrams, pings, cids) = sent(&mut pair);
	let deadline = pair.time.saturating_add(Duration::from_secs(5));
	// Until path 1 is gone at the client, before path 0's first probe
	while pair.client_conn_mut(client_ch).paths() != [PathId::ZERO] {
		assert!(pair.time < deadline, "path 1 never went");
		pair.time = pair.client.next_wakeup().unwrap().max(pair.time);
		pair.drive_client();
	}
	assert_eq!(sent(&mut pair).0, datagrams, "probed before path 1 went");
	// Path 0's probe
	while sent(&mut pair).0 == datagrams {
		assert!(pair.time < deadline, "never probed");
		pair.time = pair.client.next_wakeup().unwrap().max(pair.time);
		pair.drive_client();
	}
	let (datagrams_after, pings_after, cids_after) = sent(&mut pair);
	assert_eq!(cids_after, cids, "sent path 1's connection ID again");
	assert!(
		pings_after - pings >= datagrams_after - datagrams,
		"{} probes, {} with a PING",
		datagrams_after - datagrams,
		pings_after - pings
	);
}

/// [`last_path_probe`] for each way the path ID goes
#[test]
fn probe_on_the_last_path_sends_no_frames_of_a_gone_path() {
	let _guard = subscribe();
	last_path_probe(false, 0);
	last_path_probe(false, 12);
	last_path_probe(true, 0);
}

/// An abandoned path's due PATH_ACK goes out beside the data however many ranges the peer left
/// it, its oldest left out to fit, and a GSO batch whose ACKs do not all fit its first segment
/// sends no second one they would leave empty
#[test]
fn due_path_ack_fits_beside_the_data() {
	let _guard = subscribe();
	for gso in [false, true] {
		let (mut pair, mut config) = pair(Some(4), Some(4));
		// The smallest datagram, which a 64-range PATH_ACK fills half of
		config.transport.mtu_discovery = false;
		pair.latency = Duration::from_millis(20);
		let (client_ch, server_ch) = pair.connect_with(config);
		pair.add_path(SECOND);
		let mut ids = vec![open_second(&mut pair, client_ch, server_ch)];
		if gso {
			pair.add_path(Local(2));
			let open = to_server(&pair, Local(2));
			let now = pair.time;
			let id = pair.client_conn_mut(client_ch).open_path(now, open).unwrap();
			step_until(&mut pair, Duration::from_secs(2), |pair| {
				both(pair).iter().all(|conn| conn.path_state(id) == Some(State::Live))
			});
			ids.push(id);
		}
		let now = pair.time;
		let client = pair.client_conn_mut(client_ch);
		// One PATH_ACK of 64 ranges, or two of 27 and 40, about 250 and 370 bytes
		let ranges: &[u64] = if gso { &[27, 40] } else { &[64] };
		for (&id, &count) in ids.iter().zip(ranges) {
			client.abandon_path(now, id).unwrap();
			client.spread_acks(id, count, true, now);
		}
		// Path 0's own ACK ahead of them, which leaves the 64-range one more than half the room
		if !gso {
			client.spread_acks(PathId::ZERO, 10, true, now);
		}
		let s = pair
			.client_streams(client_ch)
			.open(Dir::Uni, Default::default())
			.unwrap();
		let len = if gso { 100 } else { 20_000 };
		pair.client_send(client_ch, s).write(&mut &vec![0xab; len][..]).unwrap();
		// One transmit, the first data packet, or one GSO batch
		let mut buf = Vec::new();
		let client = pair.client_conn_mut(client_ch);
		let datagrams = if gso { 10 } else { 1 };
		let (transmit, _) = client.transmit(now, datagrams, &mut buf).expect("the data");
		let (_, bytes) = client.newest_sent(PathId::ZERO).unwrap();
		assert!(gso || bytes > 0, "the packet carried no data");
		// Both PATH_ACKs and the data fit the first datagram, so a batch has no segment left for them
		assert_eq!(transmit.segment_size, None, "a second segment, GSO: {gso}");
		for &id in &ids {
			assert!(!client.acks_due(id), "{id}'s PATH_ACK still waits, GSO: {gso}");
		}
	}
}

/// A path that carries no data bundles its own ACK when it sends anyway, as the data path does
#[test]
fn path_without_data_bundles_its_ack() {
	let _guard = subscribe();
	let (mut pair, client_ch, server_ch) = connected(2, Link::default());
	let id = open_second(&mut pair, client_ch, server_ch);
	pair.drive();
	let now = pair.time;
	let before = pair.client_conn_mut(client_ch).stats().frame_tx.acks;
	let challenge = pair
		.server_conn_mut(server_ch)
		.forge_packet_on(now, id, &[0x1a, 1, 2, 3, 4, 5, 6, 7, 8]);
	let at = pair.client.inbound.partition_point(|&(arrival, ..)| arrival <= now);
	pair.client.inbound.insert(at, (now, None, challenge.as_slice().into()));
	let server_addr = pair.server.addr;
	pair.client.receive_only(now, server_addr);
	let mut buf = Vec::new();
	let client = pair.client_conn_mut(client_ch);
	let (_, local) = client.transmit(now, 1, &mut buf).expect("the answer");
	assert_eq!(local, Some(SECOND));
	assert!(client.stats().frame_tx.acks > before, "answered without its ACK");
}

/// A packet of ACKs alone whose datagram, shrunk by the anti-amplification limit, has no room for
/// even the newest range of an abandoned path's due PATH_ACK, its fields at their widest, waits
/// rather than go out with no frame
#[test]
fn acks_too_wide_for_a_small_datagram_wait() {
	let _guard = subscribe();
	let (mut pair, client_ch, server_ch) = connected(2, Link::default());
	let id = open_second(&mut pair, client_ch, server_ch);
	// The server abandons path 1, its PATH_ABANDON lost, so the path waits on the client's
	pair.to_client.loss = 1.0;
	pair.extra[0].to_client.loss = 1.0;
	let now = pair.time;
	pair.server_conn_mut(server_ch).abandon_path(now, id).unwrap();
	pair.drive_server();
	// The client moves path 0 to an address the server has yet to validate
	let moved = SocketAddr::new(Ipv6Addr::LOCALHOST.into(), pair.next_port());
	let now = pair.time;
	let mut ping = vec![0x01];
	ping.extend_from_slice(&[0; 40]);
	let packet = pair.client_conn_mut(client_ch).forge_packet(now, SpaceId::Data, &ping);
	pair.server.inbound.push_back((now, None, packet.as_slice().into()));
	pair.server.drive(now, moved);
	pair.server.outbound.clear();
	// Path 1's PATH_ACK falls due, too wide for a datagram the budget leaves 73 bytes
	let server = pair.server_conn_mut(server_ch);
	server.widest_acks(id);
	server.set_anti_amplification_budget(73);
	let before = server.stats();
	let mut buf = Vec::new();
	let _ = server.transmit(now, 1, &mut buf);
	let after = server.stats();
	let datagrams = after.udp_tx.datagrams - before.udp_tx.datagrams;
	let acks = after.frame_tx.acks - before.frame_tx.acks;
	assert!(acks >= datagrams, "{datagrams} datagrams, {acks} ACKs");
}

/// A path that moves, its connection IDs of the peer's spent, expects the stateless reset from
/// its new address all the same
#[test]
fn reset_token_follows_a_path_out_of_connection_ids() {
	let _guard = subscribe();
	let (mut pair, client_ch, server_ch) = connected(2, Link::default());
	let id = open_second(&mut pair, client_ch, server_ch);
	// Path 1 moves again and again, past its last spare connection ID of the client's
	let server_addr = pair.server.addr;
	let mut last = pair.extra[0].addr;
	for _ in 0..8 {
		last = SocketAddr::new(Ipv6Addr::LOCALHOST.into(), pair.next_port());
		pair.time = pair.time.saturating_add(Duration::from_micros(200));
		let now = pair.time;
		let packet = pair.client_conn_mut(client_ch).forge_packet_on(now, id, &[0x01]);
		pair.rules.received(now, last, server_addr, &packet);
		pair.server.receive_from(now, None, &packet, last);
		pair.server.drive(now, last);
		pair.server.outbound.clear();
	}
	assert_eq!(pair.server_conn_mut(server_ch).path_remote(id), Some(last));
	let token = pair.server_conn_mut(server_ch).reset_token(id).unwrap();
	let mut reset = vec![0x40; 64];
	reset[64 - crate::RESET_TOKEN_SIZE..].copy_from_slice(&token);
	assert!(pair.server.endpoint.is_stateless_reset(last, &reset));
}

/// The data moves off a path that cannot send, with no connection ID of the peer's, as soon as
/// another open path gets one
#[test]
fn data_moves_to_a_path_once_it_can_send() {
	let _guard = subscribe();
	let (mut pair, client_ch, server_ch) = connected(3, Link::default());
	pair.add_path(Local(2));
	let now = pair.time;
	let client = pair.client_conn_mut(client_ch);
	// Paths 1 and 2 open with none of the server's connection IDs yet
	client.forget_remote_cids(PathId(1));
	client.forget_remote_cids(PathId(2));
	let (second, third) = (to_server(&pair, SECOND), to_server(&pair, Local(2)));
	let client = pair.client_conn_mut(client_ch);
	assert_eq!(client.open_path(now, second), Ok(PathId(1)));
	assert_eq!(client.open_path(now, third), Ok(PathId(2)));
	// The server abandons path 0, which leaves the data on path 1, unable to send
	server_sends(&mut pair, server_ch, &abandon(0, VarInt::from_u32(0)));
	assert_eq!(pair.client_conn_mut(client_ch).data_path_id(), PathId(1));
	// Path 2 gets a connection ID of the server's
	server_sends(&mut pair, server_ch, &new_cid(2, 0));
	assert_eq!(pair.client_conn_mut(client_ch).data_path_id(), PathId(2));
}

/// A path that carries no data writes no abandoned path's PATH_ACK, so a packet of ACKs alone there
/// never counts on one fitting: a datagram its anti-amplification limit leaves too small for its
/// own widest PATH_ACK waits, rather than go out with no frame
#[test]
fn abandoned_acks_count_only_on_the_data_path() {
	let _guard = subscribe();
	let (mut pair, client_ch, server_ch) = connected(3, Link::default());
	let first = open_second(&mut pair, client_ch, server_ch);
	pair.add_path(Local(2));
	let open = to_server(&pair, Local(2));
	let now = pair.time;
	let second = pair.client_conn_mut(client_ch).open_path(now, open).unwrap();
	step_until(&mut pair, Duration::from_secs(2), |pair| {
		both(pair)
			.iter()
			.all(|conn| conn.path_state(second) == Some(State::Live))
	});
	pair.drive();
	let server_addr = pair.server.addr;
	// The client moves path 1 to an address the server has yet to validate, which the server
	// challenges
	let moved = SocketAddr::new(Ipv6Addr::LOCALHOST.into(), pair.next_port());
	pair.time = pair.time.saturating_add(Duration::from_micros(200));
	let now = pair.time;
	let mut ping = vec![0x01];
	ping.extend_from_slice(&[0; 40]);
	let packet = pair.client_conn_mut(client_ch).forge_packet_on(now, first, &ping);
	pair.rules.received(now, moved, server_addr, &packet);
	pair.server.receive_from(now, None, &packet, moved);
	pair.server.drive(now, moved);
	pair.server.outbound.clear();
	assert_eq!(pair.server_conn_mut(server_ch).path_remote(first), Some(moved));
	// The server abandons path 2, its PATH_ABANDON lost, and acknowledges a late packet there: a
	// one-range PATH_ACK, due, that only the data path writes
	pair.server_conn_mut(server_ch).abandon_path(now, second).unwrap();
	pair.server.drive(now, moved);
	pair.server.outbound.clear();
	let server = pair.server_conn_mut(server_ch);
	server.spread_acks(second, 1, true, now);
	assert!(server.acks_due(second));
	// Path 1's own PATH_ACK falls due, too wide for the 73-byte datagram its budget leaves
	server.widest_acks(first);
	server.set_path_anti_amplification_budget(first, 73);
	let mut buf = Vec::new();
	for _ in 0..4 {
		let before = server.stats().frame_tx;
		buf.clear();
		if server.transmit(now, 1, &mut buf).is_none() {
			break;
		}
		let after = server.stats().frame_tx;
		let frames = after.acks + super::multipath::non_ack_frames(&after)
			- before.acks
			- super::multipath::non_ack_frames(&before);
		assert!(frames > 0, "a datagram went out with no frame");
	}
	assert!(
		!server.acks_due(second),
		"the data path never wrote the abandoned path's PATH_ACK"
	);
}

/// A path the client opens holding a connection ID of the server's from the start takes the data
/// from a data path that cannot send
#[test]
fn data_moves_to_a_path_opened_with_the_peers_cid() {
	let _guard = subscribe();
	let (mut pair, client_ch, server_ch) = connected(3, Link::default());
	pair.add_path(Local(2));
	let now = pair.time;
	// Path 1 opens with none of the server's connection IDs yet
	pair.client_conn_mut(client_ch).forget_remote_cids(PathId(1));
	let (second, third) = (to_server(&pair, SECOND), to_server(&pair, Local(2)));
	assert_eq!(pair.client_conn_mut(client_ch).open_path(now, second), Ok(PathId(1)));
	// The server abandons path 0, which leaves the data on path 1, unable to send
	server_sends(&mut pair, server_ch, &abandon(0, VarInt::from_u32(0)));
	assert_eq!(pair.client_conn_mut(client_ch).data_path_id(), PathId(1));
	// Path 2 opens holding a connection ID of the server's
	let now = pair.time;
	let client = pair.client_conn_mut(client_ch);
	assert_eq!(client.open_path(now, third), Ok(PathId(2)));
	assert_eq!(client.data_path_id(), PathId(2));
}

/// A path the server accepts holding a connection ID of the client's from the start takes the
/// data from a data path that cannot send
#[test]
fn data_moves_to_a_path_accepted_with_the_peers_cid() {
	let _guard = subscribe();
	let (mut pair, client_ch, server_ch) = connected(3, Link::default());
	pair.add_path(Local(2));
	let first = open_second(&mut pair, client_ch, server_ch);
	// The server loses the client's connection IDs for path 1, and the client abandons path 0,
	// which leaves the server's data on path 1, unable to send
	pair.server_conn_mut(server_ch).forget_remote_cids(first);
	client_sends(&mut pair, client_ch, &abandon(0, VarInt::from_u32(0)));
	assert_eq!(pair.server_conn_mut(server_ch).data_path_id(), first);
	// Path 2 opens, the server holding the client's connection ID for it, and the server hears its
	// first packet, before the client could answer anything the server sent
	let now = pair.time;
	let third = to_server(&pair, Local(2));
	assert_eq!(pair.client_conn_mut(client_ch).open_path(now, third), Ok(PathId(2)));
	pair.drive_client();
	pair.time = pair.time.saturating_add(Duration::from_millis(25));
	let (now, client_addr) = (pair.time, pair.client.addr);
	pair.server.receive_only(now, client_addr);
	let server = pair.server_conn_mut(server_ch);
	assert!(server.path_state(PathId(2)).is_some(), "path 2 not accepted");
	assert!(!server.has_remote_cid(first));
	assert_eq!(server.data_path_id(), PathId(2));
}

/// A GSO batch whose planned data no longer fits the segment its first datagram set ends there,
/// leaving the data to a batch at full size, rather than send the abandoned paths' acknowledgements
/// in a segment with a PING
#[test]
fn gso_ends_where_the_planned_data_no_longer_fits() {
	let _guard = subscribe();
	let (mut pair, mut config) = pair(Some(4), Some(4));
	config.transport.mtu_discovery = false;
	pair.latency = Duration::from_millis(20);
	let (client_ch, server_ch) = pair.connect_with(config);
	pair.add_path(SECOND);
	let mut ids = vec![open_second(&mut pair, client_ch, server_ch)];
	for local in [Local(2), Local(3)] {
		pair.add_path(local);
		let open = to_server(&pair, local);
		let now = pair.time;
		let id = pair.client_conn_mut(client_ch).open_path(now, open).unwrap();
		step_until(&mut pair, Duration::from_secs(2), |pair| {
			both(pair).iter().all(|conn| conn.path_state(id) == Some(State::Live))
		});
		ids.push(id);
	}
	// A transfer the congestion controller learns from, so a batch may hold several segments
	let warm = pair
		.client_streams(client_ch)
		.open(Dir::Uni, Default::default())
		.unwrap();
	pair.client_send(client_ch, warm)
		.write(&mut &vec![0; 1 << 20][..])
		.unwrap();
	pair.drive();
	let now = pair.time;
	let client = pair.client_conn_mut(client_ch);
	for &id in &ids {
		client.abandon_path(now, id).unwrap();
		client.spread_acks(id, 64, true, now);
	}
	// A short stream write ahead of a datagram that fits a full segment and no smaller one
	let s = pair
		.client_streams(client_ch)
		.open(Dir::Uni, Default::default())
		.unwrap();
	pair.client_send(client_ch, s).set_priority(1).unwrap();
	pair.client_send(client_ch, s).write(&mut &[0xab; 20][..]).unwrap();
	pair.client_datagrams(client_ch)
		.send(&[0xcd; 1000][..], Default::default())
		.unwrap();
	// The first datagram carries the stream data and a PATH_ACK, which leave the datagram no room,
	// and sets a segment size the datagram cannot fit: the batch ends there
	let client = pair.client_conn_mut(client_ch);
	let before = client.stats().frame_tx;
	let mut buf = Vec::new();
	let (transmit, _) = client.transmit(now, 4, &mut buf).expect("the data");
	let after = client.stats().frame_tx;
	assert_eq!(after.stream, before.stream + 1);
	assert_eq!(
		after.ping, before.ping,
		"a segment its planned datagram no longer fit carried a PING"
	);
	assert_eq!(transmit.segment_size, None, "the batch went on past its first datagram");
	// Batch by batch, the datagram goes at full size behind the acknowledgements
	for _ in 0..8 {
		buf.clear();
		if client.transmit(now, 4, &mut buf).is_none() || client.stats().frame_tx.datagram > before.datagram {
			break;
		}
	}
	assert_eq!(
		client.stats().frame_tx.datagram,
		before.datagram + 1,
		"the datagram never went"
	);
}

// Failover: path statuses, ranking, and moving data off a silent path

/// Data on a busy path that goes silent both ways moves to another live path at its first probe
/// timeout, at whichever end sends it, though the peer's ACKs kept arriving until the cut, and
/// what the silent path had in flight goes again there, so the transfer completes long before the
/// silent path could idle out. With the peer streaming back, its data, already in flight at the
/// cut, keeps arriving too, and both ends move at their first.
#[test]
fn silent_data_path_fails_over_from_either_end() {
	let _guard = subscribe();
	for (rate, from_client, back, cut) in [
		(1_000_000, true, false, 500),
		(1_000_000, false, false, 500),
		(250_000, true, false, 500),
		(4_000_000, false, false, 500),
		(1_000_000, true, true, 1000),
		(500_000, false, true, 500),
	] {
		let (mut pair, client_ch, server_ch) = connected(2, bloated(rate));
		let id = open_second(&mut pair, client_ch, server_ch);
		let cut = pair.time.saturating_add(Duration::from_millis(cut));
		// The receiver's stream back, which it keeps writing and the sender reads
		let back = back.then(|| {
			match from_client {
				true => pair.server_streams(server_ch).open(Dir::Uni, Default::default()),
				false => pair.client_streams(client_ch).open(Dir::Uni, Default::default()),
			}
			.unwrap()
		});
		let data = vec![0xcd; 1 << 20];
		let mut moved = [None; 2];
		transfer_from(&mut pair, [client_ch, server_ch], from_client, 2_000_000, |pair| {
			if pair.time >= cut && pair.to_server.loss == 0.0 {
				pair.to_server.loss = 1.0;
				pair.to_client.loss = 1.0;
			}
			if let Some(s) = back {
				let mut recv = match from_client {
					true => {
						let _ = pair.server_send(server_ch, s).try_write(&mut &data[..]);
						let _ = pair.client_streams(client_ch).accept(Dir::Uni);
						pair.client_recv(client_ch, s)
					}
					false => {
						let _ = pair.client_send(client_ch, s).try_write(&mut &data[..]);
						let _ = pair.server_streams(server_ch).accept(Dir::Uni);
						pair.server_recv(server_ch, s)
					}
				};
				let mut chunks = recv.test_reader();
				while let Poll::Ready(Ok(Some(_))) = chunks.try_next(usize::MAX) {}
			}
			let now = pair.time;
			for (end, conn) in moved.iter_mut().zip(both(pair)) {
				if end.is_none() && now >= cut && conn.data_path_id() == id {
					*end = Some((now - cut, conn.pto_count(PathId::ZERO)));
				}
			}
		});
		// The receiver of a one-way transfer may still hear data queued before the cut once its own
		// ACK was due, as it would behind a bloated link, which excuses its first probe timeout
		let ends: &[usize] = match (back, from_client) {
			(Some(_), _) => &[0, 1],
			(None, true) => &[0],
			(None, false) => &[1],
		};
		for &end in ends {
			let name = ["client", "server"][end];
			let (moved, ptos) = moved[end].expect("the data never moved");
			eprintln!("{rate} B/s, from the client: {from_client}, back: {back:?}: the {name} moved after {moved:?}");
			assert_eq!(
				ptos,
				Some(1),
				"{rate} B/s, from the client: {from_client}: the {name} moved after {moved:?}"
			);
			assert!(moved < Duration::from_secs(1), "the {name} moved after {moved:?}");
		}
		for conn in both(&mut pair) {
			assert_eq!(conn.path_state(PathId::ZERO), Some(State::Live), "nothing idled out");
			assert_eq!(conn.data_path_id(), id);
		}
	}
}

/// A NAT binding's lifetime without traffic, the shortest common one, under which a backup's
/// keep-alive probes must keep it
const NAT_TIMEOUT: Duration = Duration::from_secs(30);

/// A backup, which either end may call one, carries no data while an available path answers, and
/// sends only its keep-alive probes, often enough that a NAT keeps its binding; once the available
/// path goes silent, after the backup sat idle past the NAT's timeout, the backup takes the
/// transfer over within a few probe timeouts, and gives it back once that path heals
#[test]
fn backup_idles_until_the_available_path_goes_silent() {
	let _guard = subscribe();
	for server in [false, true] {
		let (mut pair, client_ch, server_ch) = connected(2, bloated(1_000_000));
		let mut open = to_server(&pair, SECOND);
		let now = pair.time;
		let id = match server {
			// The server calls the path a backup once it opens
			true => {
				let id = pair.client_conn_mut(client_ch).open_path(now, open).unwrap();
				pair.drive();
				pair.server_conn_mut(server_ch)
					.set_path_status(id, Status::Backup)
					.unwrap();
				id
			}
			false => {
				open.status = Status::Backup;
				pair.client_conn_mut(client_ch).open_path(now, open).unwrap()
			}
		};
		pair.drive();
		for conn in both(&mut pair) {
			assert_eq!(conn.path_state(id), Some(State::Live));
		}
		// A transfer on path 0 leaves the backup to its own frames
		let sent = |pair: &mut Pair, id| pair.client_conn_mut(client_ch).path_stats(id).unwrap().sent_packets;
		let before = [sent(&mut pair, PathId::ZERO), sent(&mut pair, id)];
		transfer(&mut pair, client_ch, server_ch, 500_000, |_| {});
		for conn in both(&mut pair) {
			assert_eq!(conn.data_path_id(), PathId::ZERO);
		}
		let data = sent(&mut pair, PathId::ZERO) - before[0];
		let backup = sent(&mut pair, id) - before[1];
		assert!(backup * 50 < data, "the backup sent {backup} packets beside {data}");

		// Idle well past the NAT's timeout, while the backup's client end, which a NAT binding
		// keeps, never goes as long without sending
		let start = pair.time;
		let (mut last, mut sent_at, mut gap) = (0, pair.time, Duration::ZERO);
		while pair.time < start.saturating_add(3 * NAT_TIMEOUT) {
			let packets = pair.client_conn_mut(client_ch).path_stats(id).unwrap().sent_packets;
			if packets != last {
				(last, sent_at) = (packets, pair.time);
			}
			gap = gap.max(pair.time - sent_at);
			if !pair.step() {
				let next = min_opt(pair.client.next_wakeup(), pair.server.next_wakeup());
				pair.time = next
					.map_or(pair.time, |next| next.max(pair.time))
					.saturating_add(Duration::from_millis(1));
			}
		}
		assert!(gap < NAT_TIMEOUT, "the backup went {gap:?} without sending");

		let cut = pair.time;
		let mut moved = None;
		transfer(&mut pair, client_ch, server_ch, 1_000_000, |pair| {
			if pair.to_server.loss == 0.0 && pair.time >= cut.saturating_add(Duration::from_millis(200)) {
				pair.to_server.loss = 1.0;
				pair.to_client.loss = 1.0;
			}
			let now = pair.time;
			if moved.is_none() && pair.client_conn_mut(client_ch).data_path_id() == id {
				moved = Some(now - cut);
			}
		});
		let moved = moved.expect("the data never moved to the backup");
		assert!(moved < Duration::from_secs(2), "moved after {moved:?}");
		for conn in both(&mut pair) {
			assert_eq!(conn.path_state(id), Some(State::Live));
		}

		// Once path 0 heals, its probes are answered, and the data returns there from the backup
		pair.to_server.loss = 0.0;
		pair.to_client.loss = 0.0;
		keep_busy(&mut pair, client_ch, Duration::from_secs(2));
		for conn in both(&mut pair) {
			assert_eq!(conn.path_state(PathId::ZERO), Some(State::Live));
			assert_eq!(conn.data_path_id(), PathId::ZERO, "the data stayed on the backup");
		}
	}
}

/// A path either end calls a backup ranks below an available one at both: the server calling the
/// data path a backup moves both ends' data to the available path, and calling it available again
/// leaves the data where it is, as data moves only when its path falls behind
#[test]
fn backup_from_either_end_moves_data_off_the_path() {
	let _guard = subscribe();
	let (mut pair, client_ch, server_ch) = connected(2, Link::default());
	let id = open_second(&mut pair, client_ch, server_ch);
	pair.server_conn_mut(server_ch)
		.set_path_status(PathId::ZERO, Status::Backup)
		.unwrap();
	assert_eq!(pair.server_conn_mut(server_ch).data_path_id(), id, "moved at once");
	keep_busy(&mut pair, client_ch, Duration::from_millis(500));
	assert_eq!(
		pair.client_conn_mut(client_ch).remote_status(PathId::ZERO).0,
		Some(Status::Backup)
	);
	for conn in both(&mut pair) {
		assert_eq!(conn.data_path_id(), id);
	}
	// Unchanged status sends nothing; a change sends one frame, with the next sequence number
	let server = pair.server_conn_mut(server_ch);
	server.set_path_status(PathId::ZERO, Status::Backup).unwrap();
	server.set_path_status(PathId::ZERO, Status::Available).unwrap();
	keep_busy(&mut pair, client_ch, Duration::from_millis(500));
	assert_eq!(
		pair.client_conn_mut(client_ch).remote_status(PathId::ZERO).0,
		Some(Status::Available)
	);
	let (tx, _) = pair.server_conn_mut(server_ch).path_frame_stats().unwrap();
	let (_, rx) = pair.client_conn_mut(client_ch).path_frame_stats().unwrap();
	assert_eq!((tx.path_status, rx.path_status), (2, 2));
	for conn in both(&mut pair) {
		assert_eq!(conn.data_path_id(), id, "the incumbent stays within its tier");
	}
}

/// A path's status is refused before multipath is negotiated, for a path not open, and once the
/// connection is closed
#[test]
fn path_status_is_refused_without_an_open_path() {
	let _guard = subscribe();
	let (mut pair, config) = pair(None, Some(2));
	let (client_ch, _) = pair.connect_with(config);
	let client = pair.client_conn_mut(client_ch);
	assert_eq!(
		client.set_path_status(PathId::ZERO, Status::Backup),
		Err(path::Error::NotNegotiated)
	);

	let (mut pair, client_ch, server_ch) = connected(2, Link::default());
	let id = open_second(&mut pair, client_ch, server_ch);
	let now = pair.time;
	let client = pair.client_conn_mut(client_ch);
	assert_eq!(
		client.set_path_status(PathId(3), Status::Backup),
		Err(path::Error::Unknown)
	);
	client.abandon_path(now, id).unwrap();
	assert_eq!(client.set_path_status(id, Status::Backup), Err(path::Error::Unknown));
	client.close(now, VarInt(0), String::new());
	assert_eq!(
		client.set_path_status(PathId::ZERO, Status::Backup),
		Err(path::Error::ConnectionLost)
	);
}

/// A PATH_STATUS of a path ID the peer has not opened yet is kept, and counts once it opens; one
/// no newer than the last changes nothing, and one for a path ID retired is dropped, so what is
/// kept stays within the path limit
#[test]
fn status_of_a_path_not_yet_open_is_kept() {
	let _guard = subscribe();
	let (mut pair, client_ch, server_ch) = connected(3, Link::default());
	let status = |path: u32, sequence: u32, status: Status| {
		let mut frame = Vec::new();
		frame::PathStatus {
			path: VarInt::from_u32(path),
			sequence: VarInt::from_u32(sequence),
			status,
		}
		.encode(&mut frame);
		frame
	};
	// Path 1 a backup, then an older available that came late
	client_sends(&mut pair, client_ch, &status(1, 2, Status::Backup));
	client_sends(&mut pair, client_ch, &status(1, 1, Status::Available));
	let server = pair.server_conn_mut(server_ch);
	assert_eq!(server.remote_status(PathId(1)), (Some(Status::Backup), 1));
	assert!(!server.is_closed());
	// The client opens path 1, which the server ranks as the backup the client said it is: calling
	// path 0 a backup too leaves the data there, rather than moving it to an available path 1
	let id = open_second(&mut pair, client_ch, server_ch);
	assert_eq!(id, PathId(1));
	let server = pair.server_conn_mut(server_ch);
	assert_eq!(server.remote_status(id).0, Some(Status::Backup));
	server.set_path_status(PathId::ZERO, Status::Backup).unwrap();
	assert_eq!(server.data_path_id(), PathId::ZERO);
	// Path 1 is abandoned and freed, which retires its ID, and its status with it
	let now = pair.time;
	pair.client_conn_mut(client_ch).abandon_path(now, id).unwrap();
	keep_busy(&mut pair, client_ch, Duration::from_secs(1));
	let server = pair.server_conn_mut(server_ch);
	assert_eq!(server.path_state(id), None);
	assert_eq!(server.remote_status(id), (None, 0));
	// A status of the retired ID changes nothing
	client_sends(&mut pair, client_ch, &status(1, 3, Status::Backup));
	let server = pair.server_conn_mut(server_ch);
	assert_eq!(server.remote_status(id), (None, 0));
	assert!(!server.is_closed());
}

/// A PATH_STATUS that is lost goes again only while it is the path's latest: of two changes lost
/// in a row, only the second is resent
#[test]
fn only_the_latest_lost_status_goes_again() {
	let _guard = subscribe();
	let (mut pair, client_ch, server_ch) = connected(2, Link::default());
	let id = open_second(&mut pair, client_ch, server_ch);
	pair.to_server.loss = 1.0;
	let client = pair.client_conn_mut(client_ch);
	client.set_path_status(id, Status::Backup).unwrap();
	pair.drive_client();
	pair.client_conn_mut(client_ch)
		.set_path_status(id, Status::Available)
		.unwrap();
	pair.drive_client();
	pair.server.inbound.clear();
	pair.to_server.loss = 0.0;
	keep_busy(&mut pair, client_ch, Duration::from_secs(2));
	let (tx, _) = pair.client_conn_mut(client_ch).path_frame_stats().unwrap();
	let (_, rx) = pair.server_conn_mut(server_ch).path_frame_stats().unwrap();
	assert_eq!((tx.path_status, rx.path_status), (3, 1));
	assert_eq!(
		pair.server_conn_mut(server_ch).remote_status(id).0,
		Some(Status::Available)
	);
}

/// The server's PATH_STATUS sent to an address a forwarded copy of a packet moved path 0 to, which
/// it then left, goes again once it returns to the client's own
#[test]
fn status_sent_to_a_spurious_address_goes_again() {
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
	// The client's own next packet returns the server to its address
	pair.client.inbound.clear();
	pair.client_conn_mut(client_ch).ping();
	pair.drive();
	let client_addr = pair.client.addr;
	assert_eq!(
		pair.server_conn_mut(server_ch).path_remote(PathId::ZERO),
		Some(client_addr)
	);
	let (_, rx) = pair.client_conn_mut(client_ch).path_frame_stats().unwrap();
	assert_eq!(rx.path_status, 1);
	assert_eq!(pair.server_conn_mut(server_ch).path_frames_in_flight(PathId::ZERO), 0);
}

/// Each end idles out the path it stops hearing only once another path answers it: with path 0
/// cut toward the server and path 1 toward the client for longer than the idle timeout, each end
/// still hears one path, but neither has one that answers, so neither abandons the other's, which
/// would leave no path both ends hold (RFC 10069 section 3.4); once both heal, the connection
/// carries on
#[test]
fn one_way_cuts_crossing_abandon_nothing() {
	let _guard = subscribe();
	let (mut pair, config) = pair(Some(2), Some(2));
	pair.latency = Duration::from_millis(20);
	let mut config = config;
	config.transport.idle_timeout = Some(Duration::from_secs(5));
	let (client_ch, server_ch) = pair.connect_with(config);
	pair.add_path(SECOND);
	let id = open_second(&mut pair, client_ch, server_ch);
	pair.to_server.loss = 1.0;
	pair.extra[0].to_client.loss = 1.0;
	keep_busy(&mut pair, client_ch, Duration::from_secs(12));
	for conn in both(&mut pair) {
		assert!(!conn.is_closed(), "{:?}", conn.error());
	}
	pair.to_server.loss = 0.0;
	pair.extra[0].to_client.loss = 0.0;
	keep_busy(&mut pair, client_ch, Duration::from_secs(2));
	transfer(&mut pair, client_ch, server_ch, 100_000, |_| {});
	for conn in both(&mut pair) {
		assert!(!conn.is_closed(), "{:?}", conn.error());
		let open = [PathId::ZERO, id].map(|id| conn.path_state(id));
		assert!(open.contains(&Some(State::Live)), "{open:?}");
	}
}

/// An abandoned path holds its slot until it is freed, and no slot is kept spare: with two paths
/// allowed, a replacement opens only once the abandoned one is freed, which a limit of three
/// avoids
#[test]
fn abandoned_path_holds_its_slot_until_freed() {
	let _guard = subscribe();
	for paths in [2, 3] {
		let (mut pair, client_ch, server_ch) = connected(paths, Link::default());
		let id = open_second(&mut pair, client_ch, server_ch);
		let now = pair.time;
		pair.client_conn_mut(client_ch).abandon_path(now, id).unwrap();
		pair.add_path(Local(2));
		let open = to_server(&pair, Local(2));
		let opened = pair.client_conn_mut(client_ch).open_path(now, open);
		match paths {
			2 => assert_eq!(opened, Err(path::Error::Limit), "a slot was kept spare"),
			_ => assert_eq!(opened, Ok(PathId(2))),
		}
		if paths == 2 {
			keep_busy(&mut pair, client_ch, Duration::from_secs(1));
			let now = pair.time;
			let client = pair.client_conn_mut(client_ch);
			assert_eq!(client.path_state(id), None, "freed");
			assert_eq!(client.open_path(now, open), Ok(PathId(2)));
		}
		pair.drive();
		assert_eq!(pair.server_conn_mut(server_ch).path_state(PathId(2)), Some(State::Live));
	}
}

/// Data stays on path 0 until the handshake is confirmed, as only it carries the handshake's
/// packets, whatever the client ranks the paths by meanwhile; once confirmed, it moves
#[test]
fn data_stays_on_path_zero_until_confirmation() {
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
	let id = client.open_path(now, path::Open::new(SECOND, server_addr)).unwrap();
	// Path 0 misses a probe timeout, the client's Finished lost, so it no longer answers, while
	// path 1 has nothing in flight to miss one with
	let now = pair.time;
	pair.client.drive_outgoing(now);
	pair.client.outbound.clear();
	let at = pair.client_conn_mut(client_ch).loss_detection_at(PathId::ZERO).unwrap();
	pair.time = at;
	pair.client.timeouts.insert(client_ch, at);
	pair.client.drive_outgoing(at);
	assert!(!pair.client.outbound.is_empty(), "no probe went");
	let client = pair.client_conn_mut(client_ch);
	client.set_path_status(PathId::ZERO, Status::Backup).unwrap();
	assert_eq!(client.data_path_id(), PathId::ZERO, "moved before confirmation");
	assert!(pair.client.outbound_on.is_empty(), "sent on path 1 before confirmation");
	pair.drive();
	let client = pair.client_conn_mut(client_ch);
	assert!(peek(|waiter| client.poll_handshake_confirmed(waiter)).is_ready());
	assert_eq!(client.path_state(id), Some(State::Live));
	assert_eq!(client.data_path_id(), id);
}

/// Path 0 rebinding to a new address validates it anew, which a server's amplification limit
/// holds to three times what it hears there: meanwhile the server's data rides the other live path,
/// where it stays once path 0 validates, as data moves only when its path falls behind, so the
/// transfer never stalls on the limit
#[test]
fn data_rides_another_path_while_a_rebinding_validates() {
	let _guard = subscribe();
	let (mut pair, client_ch, server_ch) = connected(2, bloated(1_000_000));
	let id = open_second(&mut pair, client_ch, server_ch);
	let rebind = pair.time.saturating_add(Duration::from_millis(300));
	let mut moved = false;
	transfer_from(&mut pair, [client_ch, server_ch], false, 1_000_000, |pair| {
		if pair.time >= rebind && pair.client.addr.port() == 44433 {
			pair.client.addr = SocketAddr::new(Ipv6Addr::LOCALHOST.into(), pair.next_port());
		}
		moved |= pair.server_conn_mut(server_ch).data_path_id() == id;
	});
	assert!(moved, "the data stayed on the validating path");
	keep_busy(&mut pair, client_ch, Duration::from_secs(1));
	let client_addr = pair.client.addr;
	let server = pair.server_conn_mut(server_ch);
	assert_eq!(server.path_remote(PathId::ZERO), Some(client_addr));
	assert_eq!(server.path_state(PathId::ZERO), Some(State::Live));
	assert_eq!(server.data_path_id(), id);
}

/// The close a packet prompts goes on the path that packet came on, which is heard, rather than
/// on a data path gone silent
#[test]
fn close_goes_on_the_path_just_heard() {
	let _guard = subscribe();
	let (mut pair, client_ch, server_ch) = connected(2, Link::default());
	let id = open_second(&mut pair, client_ch, server_ch);
	// Path 0 goes silent both ways before either end's loss detection notices
	pair.to_server.loss = 1.0;
	pair.to_client.loss = 1.0;
	// The client sends the server a frame it may not on path 1: a STREAM frame on a stream the
	// server opens, which closes the connection
	let now = pair.time;
	let stream = [0x08, 0x01, 0xab];
	let packet = pair.client_conn_mut(client_ch).forge_packet_on(now, id, &stream);
	let client_addr = pair.extra[0].addr;
	pair.time = now.saturating_add(pair.latency);
	pair.server.receive_from(pair.time, None, &packet, client_addr);
	pair.drive_server();
	let server = pair.server_conn_mut(server_ch);
	assert_eq!(transport_error(server), Some(TransportErrorCode::STREAM_STATE_ERROR));
	pair.drive();
	assert_matches!(
		pair.client_conn_mut(client_ch).error(),
		Some(ConnectionError::ConnectionClosed(close)) if close.error_code == TransportErrorCode::STREAM_STATE_ERROR,
		"the client never heard the close"
	);
}

/// One client stream written a little at a time and read at the server, tracking the longest the
/// server waited for bytes the client had written
struct Trickle {
	s: StreamId,
	written: usize,
	read: usize,
	/// When the server last read anything, or had read everything written
	last: Instant,
	stall: Duration,
	/// When the client writes next
	next: Instant,
}

impl Trickle {
	fn new(pair: &mut Pair, client_ch: ConnectionHandle) -> Self {
		let s = pair
			.client_streams(client_ch)
			.open(Dir::Uni, Default::default())
			.unwrap();
		Self {
			s,
			written: 0,
			read: 0,
			last: pair.time,
			stall: Duration::ZERO,
			next: pair.time,
		}
	}

	/// Forget the stalls so far, from now on
	fn restart(&mut self, pair: &Pair) {
		self.stall = Duration::ZERO;
		self.last = pair.time;
	}

	/// Write `len` bytes every `every` from the client until `until`, none when `len` is zero,
	/// reading at the server
	fn run(
		&mut self,
		pair: &mut Pair,
		[client_ch, server_ch]: [ConnectionHandle; 2],
		until: Instant,
		len: usize,
		every: Duration,
	) {
		let data = vec![0; len];
		while pair.time < until {
			if len > 0 && pair.time >= self.next {
				if let Poll::Ready(Ok(n)) = pair.client_send(client_ch, self.s).try_write(&mut &data[..]) {
					self.written += n;
				}
				self.next = pair.time.saturating_add(every);
			}
			pair.drive_client();
			pair.drive_server();
			let _ = pair.server_streams(server_ch).accept(Dir::Uni);
			let mut got = 0;
			let mut recv = pair.server_recv(server_ch, self.s);
			let mut chunks = recv.test_reader();
			while let Poll::Ready(Ok(Some(bytes))) = chunks.try_next(usize::MAX) {
				got += bytes.len();
			}
			self.read += got;
			if got > 0 || self.read == self.written {
				self.last = pair.time;
			}
			self.stall = self.stall.max(pair.time - self.last);
			let mut wake = min_opt(pair.client.next_wakeup(), pair.server.next_wakeup());
			if len > 0 {
				wake = min_opt(wake, Some(self.next));
			}
			let step = pair.time.saturating_add(Duration::from_micros(50));
			pair.time = wake.unwrap_or(until).max(step).min(until);
		}
	}
}

/// A sender that keeps writing re-arms its probe timeout with every packet, yet its path fails
/// over one probe timeout after the peer stops acknowledging, not once the writes pause
#[test]
fn a_sender_that_keeps_writing_fails_over() {
	let _guard = subscribe();
	let (mut pair, client_ch, server_ch) = connected(2, Link::default());
	let id = open_second(&mut pair, client_ch, server_ch);
	let handles = [client_ch, server_ch];
	let mut flow = Trickle::new(&mut pair, client_ch);
	let start = pair.time;
	let at = |millis: u64| start.saturating_add(Duration::from_millis(millis));
	// A burst fills the path's history, then a steady trickle keeps it sending
	flow.run(&mut pair, handles, at(2000), 60_000, Duration::from_millis(5));
	let every = Duration::from_millis(20);
	flow.run(&mut pair, handles, at(6000), 1200, every);
	pair.to_server.loss = 1.0;
	pair.to_client.loss = 1.0;
	flow.run(&mut pair, handles, at(6500), 1200, every);
	assert_eq!(
		pair.client_conn_mut(client_ch).data_path_id(),
		id,
		"data still on the cut path"
	);
	flow.restart(&pair);
	flow.run(&mut pair, handles, at(10_000), 0, every);
	assert_eq!(flow.read, flow.written);
}

/// Keep-alive PINGs sent faster than the probe timeout each re-arm it, yet an idle path that
/// stops answering fails over one probe timeout after its peer went silent
#[test]
fn keep_alives_do_not_hold_off_failover() {
	let _guard = subscribe();
	let (mut pair, client_ch, server_ch) = connected(2, Link::default());
	let id = open_second(&mut pair, client_ch, server_ch);
	// Under the path's probe timeout at a 40 ms round trip
	let limits = Limits {
		ping_interval: Some(Duration::from_millis(30)),
		..Limits::default()
	};
	pair.client_conn_mut(client_ch).set_limits(limits).unwrap();
	let handles = [client_ch, server_ch];
	let mut flow = Trickle::new(&mut pair, client_ch);
	let every = Duration::from_millis(10);
	let cut = pair.time.saturating_add(Duration::from_millis(500));
	flow.run(&mut pair, handles, cut, 0, every);
	assert_eq!(pair.client_conn_mut(client_ch).data_path_id(), PathId::ZERO);
	pair.to_server.loss = 1.0;
	pair.to_client.loss = 1.0;
	while pair.client_conn_mut(client_ch).data_path_id() != id {
		assert!(
			pair.time - cut < Duration::from_secs(1),
			"no failover a second after the cut"
		);
		let until = pair.time.saturating_add(every);
		flow.run(&mut pair, handles, until, 0, every);
	}
}

/// The only path dies; a second later the application opens another, which takes the data, and
/// what the dead path held in flight goes on the new one, as the first probe timeout found
/// nowhere better to send it
#[test]
fn data_left_on_a_dead_path_goes_again_on_a_replacement() {
	let _guard = subscribe();
	let (mut pair, client_ch, server_ch) = connected(2, Link::default());
	let handles = [client_ch, server_ch];
	let mut flow = Trickle::new(&mut pair, client_ch);
	let start = pair.time;
	let at = |millis: u64| start.saturating_add(Duration::from_millis(millis));
	let every = Duration::from_millis(5);
	flow.run(&mut pair, handles, at(500), 1500, every);
	pair.to_server.loss = 1.0;
	pair.to_client.loss = 1.0;
	flow.run(&mut pair, handles, at(1500), 1500, every);
	let open = to_server(&pair, SECOND);
	let now = pair.time;
	let id = pair.client_conn_mut(client_ch).open_path(now, open).unwrap();
	flow.restart(&pair);
	flow.run(&mut pair, handles, at(3000), 1500, every);
	assert_eq!(pair.client_conn_mut(client_ch).data_path_id(), id);
	flow.run(&mut pair, handles, at(60_000), 0, every);
	assert_eq!(flow.read, flow.written);
	assert!(flow.stall < Duration::from_secs(3), "delivery stalled {:?}", flow.stall);
}

/// Path 0 dies and path 1 takes the data; path 1 dies too while path 0 is still down, so its first
/// probe timeout finds nowhere better; path 0 heals and takes the data back, and what path 1 held
/// goes on it
#[test]
fn data_left_on_a_path_cut_after_failover_goes_again_when_the_first_heals() {
	let _guard = subscribe();
	let (mut pair, client_ch, server_ch) = connected(2, Link::default());
	let id = open_second(&mut pair, client_ch, server_ch);
	let handles = [client_ch, server_ch];
	let mut flow = Trickle::new(&mut pair, client_ch);
	let start = pair.time;
	let at = |millis: u64| start.saturating_add(Duration::from_millis(millis));
	let every = Duration::from_millis(5);
	flow.run(&mut pair, handles, at(500), 1500, every);
	pair.to_server.loss = 1.0;
	pair.to_client.loss = 1.0;
	flow.run(&mut pair, handles, at(1500), 1500, every);
	assert_eq!(pair.client_conn_mut(client_ch).data_path_id(), id);
	pair.extra[0].to_server.loss = 1.0;
	pair.extra[0].to_client.loss = 1.0;
	flow.run(&mut pair, handles, at(2500), 1500, every);
	pair.to_server.loss = 0.0;
	pair.to_client.loss = 0.0;
	flow.restart(&pair);
	flow.run(&mut pair, handles, at(60_000), 0, every);
	assert_eq!(pair.client_conn_mut(client_ch).data_path_id(), PathId::ZERO);
	assert_eq!(flow.read, flow.written);
	assert!(flow.stall < Duration::from_secs(5), "delivery stalled {:?}", flow.stall);
}

/// Available path 0 is dead and the backup carries an app-limited sender's data; the backup drops
/// for 400 ms, so the dead available path outranks it and takes the data until the backup answers
/// again, and what path 0 held meanwhile goes on the backup once it does
#[test]
fn data_left_on_a_dead_available_path_goes_again_after_a_backup_blip() {
	let _guard = subscribe();
	let (mut pair, client_ch, server_ch) = connected(2, Link::default());
	let id = open_second(&mut pair, client_ch, server_ch);
	pair.client_conn_mut(client_ch)
		.set_path_status(id, Status::Backup)
		.unwrap();
	let handles = [client_ch, server_ch];
	let mut flow = Trickle::new(&mut pair, client_ch);
	let start = pair.time;
	let at = |millis: u64| start.saturating_add(Duration::from_millis(millis));
	// Under the window path 0 has left when it dies, so what goes on it leaves at once
	let every = Duration::from_millis(200);
	flow.run(&mut pair, handles, at(500), 1000, every);
	pair.to_server.loss = 1.0;
	pair.to_client.loss = 1.0;
	flow.run(&mut pair, handles, at(1500), 1000, every);
	assert_eq!(pair.client_conn_mut(client_ch).data_path_id(), id);
	pair.extra[0].to_server.loss = 1.0;
	pair.extra[0].to_client.loss = 1.0;
	flow.run(&mut pair, handles, at(1900), 1000, every);
	assert_eq!(pair.client_conn_mut(client_ch).data_path_id(), PathId::ZERO);
	pair.extra[0].to_server.loss = 0.0;
	pair.extra[0].to_client.loss = 0.0;
	flow.restart(&pair);
	flow.run(&mut pair, handles, at(4000), 1000, every);
	flow.run(&mut pair, handles, at(60_000), 0, every);
	assert_eq!(pair.client_conn_mut(client_ch).data_path_id(), id);
	assert_eq!(flow.read, flow.written);
	assert!(flow.stall < Duration::from_secs(1), "delivery stalled {:?}", flow.stall);
}

/// A closed connection counts the RFC 10069 frames it receives, as it does the rest, though it
/// processes none
#[test]
fn closed_counts_the_path_frames_it_receives() {
	let _guard = subscribe();
	let (mut pair, client_ch, server_ch) = connected(2, Link::default());
	let now = pair.time;
	pair.client_conn_mut(client_ch).close(now, VarInt(0), String::new());
	let mut frames = Vec::new();
	PathStatus {
		path: VarInt(0),
		sequence: VarInt(1),
		status: Status::Backup,
	}
	.encode(&mut frames);
	frame::encode_max_path_id(PathId(3), &mut frames);
	let packet = pair
		.server_conn_mut(server_ch)
		.forge_packet(now, SpaceId::Data, &frames);
	pair.client.inbound.push_back((now, None, packet.as_slice().into()));
	pair.client.receive_only(now, pair.server.addr);
	let (_, rx) = pair.client_conn_mut(client_ch).path_frame_stats().unwrap();
	assert_eq!((rx.path_status, rx.max_path_id), (1, 1));
}

/// A client whose handshake completed and whose Finished the server heard, seeded with `seed`,
/// and the server's reply, its HANDSHAKE_DONE among it, lost
fn unconfirmed(seed: u64) -> (Pair, ConnectionHandle, ConnectionHandle) {
	entropy::reseed(seed);
	let (mut pair, config) = pair(Some(2), Some(2));
	pair.add_path(SECOND);
	let client_ch = pair.begin_connect(config);
	pair.drive_client();
	pair.drive_server();
	let now = pair.time;
	let (server_addr, client_addr) = (pair.server.addr, pair.client.addr);
	pair.client.receive_only(now, server_addr);
	// Through what the client paces out, its connection IDs for path 1 among it
	for _ in 0..20 {
		pair.drive_client();
		let now = pair.time;
		pair.server.drive(now, client_addr);
		pair.server.outbound.clear();
		pair.time = now.saturating_add(Duration::from_millis(1));
	}
	let server_ch = *pair.server.connections.keys().next().unwrap();
	assert!(pair.server_conn_mut(server_ch).remote_cid(PathId(1)).is_some());
	(pair, client_ch, server_ch)
}

/// A client closing before the handshake is confirmed, or closed by a frame on path 1, still sends
/// its CONNECTION_CLOSE, on path 0, as only path 0 may send until confirmation
#[test]
fn close_before_confirmation_goes_on_path_zero() {
	let _guard = subscribe();
	const SEED: u64 = 7;
	// The connection ID the server issues for path 1, which the same seed issues again
	let issued = {
		let (mut pair, client_ch, _) = unconfirmed(SEED);
		pair.drive();
		pair.client_conn_mut(client_ch).remote_cid(PathId(1)).unwrap()
	};
	for local_close in [false, true] {
		let (mut pair, client_ch, server_ch) = unconfirmed(SEED);
		let now = pair.time;
		let (server_addr, second) = (pair.server.addr, pair.extra[0].addr);
		// Path 1's connection ID reaches the client ahead of the HANDSHAKE_DONE
		let mut frame = Vec::new();
		NewConnectionId {
			path: Some(VarInt::from_u32(1)),
			sequence: 0,
			retire_prior_to: 0,
			id: issued,
			reset_token: [0xcd; crate::RESET_TOKEN_SIZE].into(),
		}
		.encode(&mut frame);
		let packet = pair.server_conn_mut(server_ch).forge_packet(now, SpaceId::Data, &frame);
		pair.client.receive_from(now, None, &packet, server_addr);
		pair.client.receive_only(now, server_addr);
		let client = pair.client_conn_mut(client_ch);
		assert!(peek(|waiter| client.poll_handshake_confirmed(waiter)).is_pending());
		let id = client.open_path(now, path::Open::new(SECOND, server_addr)).unwrap();
		// The server hears path 1 open, as from a client that sends on it early
		let mut ping = vec![0x01];
		ping.resize(1200, 0);
		let packet = pair.client_conn_mut(client_ch).forge_packet_on(now, id, &ping);
		pair.server.receive_from(now, None, &packet, second);
		pair.server.receive_only(now, second);
		assert_eq!(pair.server_conn_mut(server_ch).path_state(id), Some(State::Validating));
		if local_close {
			pair.client_conn_mut(client_ch).close(now, VarInt(0), String::new());
		}
		// A packet on path 1: a PING after a local close, or a frame that closes the client
		let payload = match local_close {
			true => vec![0x01],
			false => abandon(99, VarInt(0)),
		};
		let packet = pair.server_conn_mut(server_ch).forge_packet_on(now, id, &payload);
		pair.client.receive_from(now, None, &packet, server_addr);
		pair.client.drive(now, server_addr);
		let client = pair.client_conn_mut(client_ch);
		assert!(client.is_closed());
		assert!(
			!client.owes_close(),
			"the close never went (local close: {local_close})"
		);
		assert!(
			!pair.client.outbound.is_empty(),
			"nothing went on path 0 (local close: {local_close})"
		);
	}
}

/// Each end's data path, the client's first
fn data_paths(pair: &mut Pair, [client_ch, server_ch]: [ConnectionHandle; 2]) -> [PathId; 2] {
	[
		pair.client_conn_mut(client_ch).data_path_id(),
		pair.server_conn_mut(server_ch).data_path_id(),
	]
}

/// How many times either end moved its data over `span` of both idling, their links carrying
/// datagrams up to `mtu` and path 1 opened as soon as the connection is, a backup when `backup`
fn moves_while_idle(mtu: usize, backup: bool, span: Duration) -> usize {
	let (mut pair, config) = pair(Some(2), Some(2));
	pair.latency = Duration::from_millis(20);
	pair.mtu = mtu;
	let (client_ch, server_ch) = pair.connect_with(config);
	pair.add_path(SECOND);
	let now = pair.time;
	let open = to_server(&pair, SECOND);
	let id = pair.client_conn_mut(client_ch).open_path(now, open).unwrap();
	if backup {
		pair.client_conn_mut(client_ch)
			.set_path_status(id, Status::Backup)
			.unwrap();
	}
	let handles = [client_ch, server_ch];
	let end = pair.time.saturating_add(span);
	let mut last = [PathId::ZERO; 2];
	let mut moves = 0;
	while pair.time < end {
		pair.drive_client();
		pair.drive_server();
		let now = data_paths(&mut pair, handles);
		moves += now.iter().zip(&last).filter(|(now, last)| now != last).count();
		last = now;
		let next = min_opt(pair.client.next_wakeup(), pair.server.next_wakeup()).unwrap_or(end);
		pair.time = next.max(pair.time.saturating_add(Duration::from_micros(100))).min(end);
	}
	assert!(!pair.client_conn_mut(client_ch).is_closed());
	assert!(!pair.server_conn_mut(server_ch).is_closed());
	moves
}

/// On a link below the size MTU discovery probes for, an idle end's probe is lost, and is all it
/// has in flight: the probe timeout that follows is not silence, so no data moves, past the
/// 600 s after which discovery probes again too
#[test]
fn lost_mtu_probes_move_no_data() {
	let _guard = subscribe();
	assert_eq!(moves_while_idle(DEFAULT_MTU, true, Duration::from_secs(20)), 0);
	for (mtu, backup) in [(1400, true), (1300, true), (1400, false)] {
		let moves = moves_while_idle(mtu, backup, Duration::from_secs(1_900));
		assert_eq!(moves, 0, "MTU {mtu}, path 1 a backup: {backup}");
	}
}

/// The end receiving a bulk transfer over a bufferbloated link hears the ACKs of its own packets
/// only behind the peer's data, which can come a probe timeout late: still hearing the peer once
/// they were due, it moves no data, whether path 1 is a backup or not
#[test]
fn acks_queued_behind_data_move_no_data() {
	let _guard = subscribe();
	for (rate, backup) in [
		(1_000_000, true),
		(1_000_000, false),
		(250_000, true),
		(4_000_000, false),
	] {
		let (mut pair, client_ch, server_ch) = connected(2, bloated(rate));
		let id = open_second(&mut pair, client_ch, server_ch);
		if backup {
			pair.client_conn_mut(client_ch)
				.set_path_status(id, Status::Backup)
				.unwrap();
			pair.drive();
		}
		let handles = [client_ch, server_ch];
		let mut last = data_paths(&mut pair, handles);
		assert_eq!(last, [PathId::ZERO; 2]);
		let mut moves = 0;
		transfer_from(&mut pair, handles, false, 2_000_000, |pair| {
			let now = data_paths(pair, handles);
			moves += now.iter().zip(&last).filter(|(now, last)| now != last).count();
			last = now;
		});
		assert_eq!(moves, 0, "{rate} B/s, path 1 a backup: {backup}");
	}
}

/// A path that falls back to the 4-tuple it left times its next probe timeout from what it sends
/// there, not from the challenge the 4-tuple it gave up got, which is no longer in flight
#[test]
fn falling_back_leaves_no_probe_timeout_behind() {
	let _guard = subscribe();
	let (mut pair, client_ch, server_ch) = connected(2, Link::default());
	open_second(&mut pair, client_ch, server_ch);
	carry_on(pair.client_conn_mut(client_ch), PathId::ZERO);
	pair.drive();
	let (real, server_addr) = (pair.client.addr, pair.server.addr);
	// Another IP, so path 0 there starts with no round trip measured and a probe timeout of about
	// a second, which the fall back comes well within
	let elsewhere = SocketAddr::new(Ipv6Addr::new(0xfd00, 0, 0, 0, 0, 0, 0, 9).into(), real.port());
	// A copy of the client's packet from elsewhere moves path 0 there, whose challenge goes
	// unanswered; the client's next packet from its own address brings it back
	for from in [elsewhere, real] {
		let now = pair.time;
		let packet = pair
			.client_conn_mut(client_ch)
			.forge_packet(now, SpaceId::Data, &[0x01]);
		pair.rules.received(now, from, server_addr, &packet);
		pair.server.receive_from(now, None, &packet, from);
		pair.drive_server();
		let server = pair.server_conn_mut(server_ch);
		assert_eq!(server.path_remote(PathId::ZERO), Some(from));
		assert_eq!(
			server.pto_count(PathId::ZERO),
			Some(0),
			"a probe timeout fired back on {from}"
		);
		assert!(server.loss_detection_at(PathId::ZERO).is_none_or(|at| at > now));
		pair.time = now.saturating_add(Duration::from_millis(200));
	}
	assert_eq!(pair.server_conn_mut(server_ch).data_path_id(), PathId::ZERO);
}

/// A port the peer rebinds to gets a probe timeout of its own for its challenge, not what was left
/// of the timeout of what the dead port lost
#[test]
fn rebinding_times_its_challenge_from_the_challenge() {
	let _guard = subscribe();
	let (mut pair, client_ch, server_ch) = connected(2, Link::default());
	open_second(&mut pair, client_ch, server_ch);
	carry_on(pair.client_conn_mut(client_ch), PathId::ZERO);
	pair.drive();
	// The client's NAT mapping dies, so what the server sends it next is lost
	pair.to_client.loss = 1.0;
	let s = pair
		.server_streams(server_ch)
		.open(Dir::Uni, Default::default())
		.unwrap();
	let mut send = pair.server_send(server_ch, s);
	assert!(send.try_write(&mut &[0xab; 1000][..]).is_ready());
	pair.drive_server();
	let due = pair.server_conn_mut(server_ch).loss_detection_at(PathId::ZERO).unwrap();
	// Just before that probe timeout, the client is heard from a new port
	pair.time = due.saturating_sub(Duration::from_millis(10));
	let now = pair.time;
	let (rebound, server_addr) = (
		SocketAddr::new(Ipv6Addr::LOCALHOST.into(), pair.next_port()),
		pair.server.addr,
	);
	let mut ping = vec![0x01];
	ping.resize(1000, 0);
	let packet = pair.client_conn_mut(client_ch).forge_packet(now, SpaceId::Data, &ping);
	pair.rules.received(now, rebound, server_addr, &packet);
	pair.server.receive_from(now, None, &packet, rebound);
	pair.drive_server();
	let server = pair.server_conn_mut(server_ch);
	assert_eq!(server.path_remote(PathId::ZERO), Some(rebound));
	let at = server.loss_detection_at(PathId::ZERO).unwrap();
	// At least the round trip the challenge's answer takes
	assert!(
		at >= now.saturating_add(2 * pair.latency),
		"the challenge got {:?}",
		at.saturating_duration_since(now)
	);
}

/// Keep-alive PINGs sent so often that the sent history forgets them before their ACKs return:
/// those ACKs still show the idle path answers, so at no loss no probe timeout fires and no data
/// moves
#[test]
fn acks_of_forgotten_keep_alives_keep_the_path_answering() {
	let _guard = subscribe();
	let (mut pair, config) = pair(Some(2), Some(2));
	// A 600 ms round trip on path 0, 20 ms on path 1
	pair.latency = Duration::from_millis(300);
	let (client_ch, server_ch) = pair.connect_with(config);
	pair.add_path(SECOND);
	pair.extra[0].latency = Duration::from_millis(10);
	open_second(&mut pair, client_ch, server_ch);
	carry_on(pair.client_conn_mut(client_ch), PathId::ZERO);
	pair.drive();
	// 32 tracked probes span 160 ms, well under the round trip
	let limits = Limits {
		ping_interval: Some(Duration::from_millis(5)),
		..Limits::default()
	};
	pair.client_conn_mut(client_ch).set_limits(limits).unwrap();
	let handles = [client_ch, server_ch];
	// Idle but for the keep-alives, as their ACKs are all the path hears
	let mut flow = Trickle::new(&mut pair, client_ch);
	let start = pair.time;
	let mut until = start;
	while until < start.saturating_add(Duration::from_secs(3)) {
		until = until.saturating_add(Duration::from_millis(200));
		flow.run(&mut pair, handles, until, 0, Duration::from_millis(200));
		let client = pair.client_conn_mut(client_ch);
		assert_eq!(client.pto_count(PathId::ZERO), Some(0), "at {:?}", pair.time - start);
		assert_eq!(client.data_path_id(), PathId::ZERO, "at {:?}", pair.time - start);
	}
}

/// RFC 10069 frames in a handshake packet after multipath was negotiated close the connection,
/// and count among the frames it received
#[test]
fn early_payload_counts_the_path_frames_it_receives() {
	let _guard = subscribe();
	let (mut pair, config) = pair(Some(2), Some(2));
	let client_ch = pair.begin_connect(config);
	pair.drive_client();
	pair.drive_server();
	let server_ch = *pair.server.connections.keys().next().unwrap();
	let now = pair.time;
	let mut frames = Vec::new();
	PathStatus {
		path: VarInt(0),
		sequence: VarInt(1),
		status: Status::Backup,
	}
	.encode(&mut frames);
	let packet = pair
		.server_conn_mut(server_ch)
		.forge_packet(now, SpaceId::Handshake, &frames);
	let server_addr = pair.server.addr;
	pair.client.receive_only(now, server_addr);
	assert!(pair.client_conn_mut(client_ch).is_many());
	pair.client.inbound.push_back((now, None, packet.as_slice().into()));
	pair.client.receive_only(now, server_addr);
	let client = pair.client_conn_mut(client_ch);
	assert_eq!(transport_error(client), Some(TransportErrorCode::PROTOCOL_VIOLATION));
	let (_, rx) = client.path_frame_stats().unwrap();
	assert_eq!(rx.path_status, 1);
}

/// A single failed send direction should move data to the answering path.
/// Only losing both send directions should make the connection stale.
#[test]
fn one_way_cut_across_paths() {
	let _guard = subscribe();
	let interval = Duration::from_secs(1);
	for active in [false, true] {
		for first in [true, false] {
			let (mut pair, client, server) = connected(2, Link::default());
			let second = open_second(&mut pair, client, server);
			pair.client_conn_mut(client)
				.set_limits(Limits {
					ping_interval: Some(interval),
					..Limits::default()
				})
				.unwrap();
			let mut flow = Trickle::new(&mut pair, client);
			let woken = Counter::new();
			assert!(pair.client_conn_mut(client).poll_stale(&woken, false).is_pending());
			let len = if active { 160 } else { 0 };
			let every = Duration::from_millis(20);
			if first {
				pair.to_server = super::keep_alive::collapsed();
			} else {
				pair.extra[0].to_server = super::keep_alive::collapsed();
			}
			let end = pair.time.saturating_add(5 * interval);
			flow.run(&mut pair, [client, server], end, len, every);
			assert_eq!(woken.wakes(), 0);
			assert_eq!(
				pair.client_conn_mut(client).data_path_id(),
				if first { second } else { PathId::ZERO }
			);
			pair.to_server = super::keep_alive::collapsed();
			pair.extra[0].to_server = super::keep_alive::collapsed();
			let end = pair.time.saturating_add(3 * interval);
			flow.run(&mut pair, [client, server], end, len, every);
			assert!(pair.client_conn_mut(client).is_stale(), "active={active} first={first}");
		}
	}
}

/// Push the client a small datagram every 10 ms until `until`, which it only acknowledges
fn receive_only(pair: &mut Pair, [client, server]: [ConnectionHandle; 2], until: Instant) {
	while pair.time < until {
		pair.server_datagrams(server)
			.send(Bytes::from_static(&[0; 160]), Default::default())
			.unwrap();
		pair.drive_server();
		pair.drive_client();
		while pair.client_datagrams(client).recv().is_some() {}
		pair.time = pair.time.saturating_add(Duration::from_millis(10));
	}
}

/// Data leaving a silent path with a PING unanswered, for one that only receives, leaves the
/// connection live: the new path is probed rather than judged on what the old one lost
#[test]
fn data_path_taking_over_only_receiving_is_probed() {
	let _guard = subscribe();
	let interval = Duration::from_secs(1);
	// Up to a round trip whose two probe timeouts take most of the time before the peer turns stale
	for latency in [20, 100, 150, 200] {
		for phase in (0..1_000).step_by(100) {
			let (mut pair, client, server) = connected(2, Link::default());
			let second = open_second(&mut pair, client, server);
			pair.latency = Duration::from_millis(latency);
			// Settle the RTT
			for _ in 0..20 {
				pair.client_conn_mut(client).ping();
				pair.drive();
			}
			pair.client_conn_mut(client)
				.set_limits(Limits {
					ping_interval: Some(interval),
					..Limits::default()
				})
				.unwrap();
			let end = pair.time.saturating_add(3 * interval + Duration::from_millis(phase));
			receive_only(&mut pair, [client, server], end);
			let woken = Counter::new();
			assert!(pair.client_conn_mut(client).poll_stale(&woken, false).is_pending());
			pair.to_server = super::keep_alive::collapsed();
			pair.client_conn_mut(client).ping();
			let end = pair.time.saturating_add(5 * interval);
			receive_only(&mut pair, [client, server], end);
			assert_eq!(pair.client_conn_mut(client).data_path_id(), second);
			assert_eq!(woken.wakes(), 0, "{latency} ms, phase {phase} ms");
		}
	}
}

/// Backups answering probes of their own don't put off the data path's, so a cut of the one path
/// that only receives is found within an interval and its probe timeouts
#[test]
fn answering_backups_do_not_hide_a_cut_data_path() {
	let _guard = subscribe();
	let interval = Duration::from_secs(1);
	let (mut pair, client, server) = connected(4, Link::default());
	pair.client_conn_mut(client)
		.set_limits(Limits {
			ping_interval: Some(interval),
			..Limits::default()
		})
		.unwrap();
	// Opened a third of an interval apart, and probed that far apart from then on.
	let mut backups = vec![open_second(&mut pair, client, server)];
	for local in [Local(2), Local(3)] {
		let end = pair.time.saturating_add(interval / 3);
		receive_only(&mut pair, [client, server], end);
		pair.add_path(local);
		let open = to_server(&pair, local);
		let now = pair.time;
		backups.push(pair.client_conn_mut(client).open_path(now, open).unwrap());
	}
	let end = pair.time.saturating_add(3 * interval);
	receive_only(&mut pair, [client, server], end);
	assert_eq!(pair.client_conn_mut(client).data_path_id(), PathId::ZERO);

	let woken = Counter::new();
	assert!(pair.client_conn_mut(client).poll_stale(&woken, false).is_pending());
	pair.to_server = super::keep_alive::collapsed();
	let end = pair.time.saturating_add(3 * interval);
	receive_only(&mut pair, [client, server], end);
	assert!(backups.contains(&pair.client_conn_mut(client).data_path_id()));
	assert_eq!(woken.wakes(), 0);
}
