//! A client that rebinds and then sends only small packets, as keep-alive PINGs, gives the
//! server a small anti-amplification budget at its new address, which the server's PATH_CHALLENGE
//! there has to fit in, on both routes

use std::{
	num::{NonZeroU8, NonZeroU64},
	sync::atomic::AtomicBool,
};

use super::*;
use crate::Rate;

/// A pacer collapsed while `held` is set, releasing nothing for an hour, under a window that
/// never fills
#[derive(Clone)]
struct Collapsed {
	held: Arc<AtomicBool>,
}

impl Controller for Collapsed {
	fn on_sent(&mut self, _sent: congestion::Sent, _packet: &mut congestion::Packet) {}

	fn on_ack(&mut self, _ack: congestion::Ack<'_>, _delivery: &mut congestion::Delivery) {}

	fn on_loss(&mut self, _loss: congestion::Loss<'_>, _delivery: &congestion::Delivery) {}

	fn on_ce(&mut self, _ce: congestion::Ce) {}

	fn on_mtu_update(&mut self, _new_mtu: u16) {}

	fn window(&self) -> u64 {
		u64::MAX / 2
	}

	fn pace(&mut self, now: Instant, _bytes: u64) -> Option<Instant> {
		self.held
			.load(Ordering::Relaxed)
			.then(|| now.saturating_add(Duration::from_secs(3600)))
	}

	fn metrics(&self) -> Metrics {
		Metrics::new(self.window())
	}

	fn clone_box(&self) -> Box<dyn Controller> {
		Box::new(self.clone())
	}
}

impl Factory for Collapsed {
	fn build(self: Arc<Self>, _init: congestion::Init) -> Box<dyn Controller> {
		Box::new((*self).clone())
	}
}

/// A pair whose server takes `server`, connected over one path or, with `many`, having
/// negotiated multipath
fn connected(many: bool, server: server::Config) -> (Pair, ConnectionHandle, ConnectionHandle) {
	let mut server = server;
	let mut client = client_config();
	if many {
		server.transport.max_paths = NonZeroU8::new(2);
		client.transport.max_paths = NonZeroU8::new(2);
	} else {
		one_path(&mut server.transport);
		one_path(&mut client.transport);
	}
	let mut pair = Pair::new(Default::default(), server);
	pair.latency = Duration::from_millis(20);
	let (client_ch, server_ch) = pair.connect_with(client);
	assert_eq!(pair.client_conn_mut(client_ch).is_many(), many);
	(pair, client_ch, server_ch)
}

/// Open a server stream and write `len` bytes on it, which the client accepts
fn server_writes(pair: &mut Pair, server_ch: ConnectionHandle, len: usize) -> StreamId {
	let s = pair
		.server_streams(server_ch)
		.open(Dir::Uni, Default::default())
		.unwrap();
	pair.server_send(server_ch, s).write(&mut &vec![0xab; len][..]).unwrap();
	s
}

/// Move the client to a fresh port, returning it
fn rebind(pair: &mut Pair) -> SocketAddr {
	pair.client.addr = SocketAddr::new(Ipv6Addr::LOCALHOST.into(), pair.next_port());
	pair.client.addr
}

/// Have the client PING every 100 ms for `span` and send nothing else, stepping both ends through
/// their timers
fn ping_for(pair: &mut Pair, client_ch: ConnectionHandle, server_ch: ConnectionHandle, span: Duration) {
	let before = pair.server_conn_mut(server_ch).stats().frame_rx.path_response;
	let end = pair.time.saturating_add(span);
	let mut ping = pair.time;
	while pair.time < end {
		if pair.time >= ping {
			pair.client_conn_mut(client_ch).ping();
			ping = pair.time.saturating_add(Duration::from_millis(100));
		}
		pair.drive_client();
		pair.drive_server();
		// A later PING can mask a fallback by migrating the server right back.
		let rebound = pair.client.addr;
		let server = pair.server_conn_mut(server_ch);
		if server.stats().frame_rx.path_response > before {
			assert_eq!(server.remote_address(), rebound);
		}
		let next = min_opt(pair.client.next_wakeup(), pair.server.next_wakeup()).map_or(ping, |next| next.min(ping));
		pair.time = next.max(pair.time.saturating_add(Duration::from_micros(1))).min(end);
	}
}

/// Everything the client can read of server stream `s`
fn client_reads(pair: &mut Pair, client_ch: ConnectionHandle, s: StreamId) -> usize {
	assert_eq!(pair.client_streams(client_ch).accept(Dir::Uni), Some(s));
	let mut recv = pair.client_recv(client_ch, s);
	let mut chunks = recv.test_reader();
	let mut read = 0;
	while let Poll::Ready(Ok(Some(chunk))) = chunks.try_next(usize::MAX) {
		read += chunk.len();
	}
	read
}

/// The PINGs of a rebound client are all the server hears at its new address, while the server's
/// pacer holds everything back: the PATH_CHALLENGE that validates the address skips the pacer, so
/// the server validates it rather than timing out and falling back to the address the client
/// left, and once the pacer recovers its data reaches the client there
fn validates_past_a_collapsed_pacer(many: bool) {
	let _guard = subscribe();
	let held = Arc::new(AtomicBool::new(false));
	let mut server = server_config();
	server.transport.congestion = Arc::new(Collapsed { held: held.clone() });
	let (mut pair, client_ch, server_ch) = connected(many, server);
	held.store(true, Ordering::Relaxed);
	const LEN: usize = 4000;
	let s = server_writes(&mut pair, server_ch, LEN);
	let answered = |pair: &mut Pair| pair.client_conn_mut(client_ch).stats().frame_tx.path_response;
	let before = answered(&mut pair);

	// Long past the 3 PTOs validation takes before it gives up
	let rebound = rebind(&mut pair);
	ping_for(&mut pair, client_ch, server_ch, Duration::from_secs(3));
	assert!(
		answered(&mut pair) > before,
		"no PATH_CHALLENGE reached the rebound client"
	);
	assert_eq!(pair.server_conn_mut(server_ch).remote_address(), rebound);

	held.store(false, Ordering::Relaxed);
	ping_for(&mut pair, client_ch, server_ch, Duration::from_secs(1));
	assert_eq!(pair.server_conn_mut(server_ch).remote_address(), rebound);
	assert_eq!(client_reads(&mut pair, client_ch, s), LEN);
}

#[test]
fn rebinding_validates_past_a_collapsed_pacer() {
	validates_past_a_collapsed_pacer(false);
}

#[test]
fn rebinding_validates_past_a_collapsed_pacer_many() {
	validates_past_a_collapsed_pacer(true);
}

/// While the send rate cap holds a rebound client's PATH_CHALLENGE, no packet of ACKs alone goes
/// there to spend the budget the client's PINGs gave: the first packet the client hears at its
/// new address carries the challenge, and the server's data reaches it there. A cap this slow
/// still holds the full-size challenge that follows a short validation past its timeout, so the
/// server must keep the validated address even when that timer fires.
fn holds_acks_for_a_capped_challenge(many: bool) {
	let _guard = subscribe();
	// The handshake alone overdraws a cap this low, which then holds the server's sends for
	// seconds
	const RATE: u64 = 200;
	const LEN: usize = 600;
	let mut server = server_config();
	// A port change inherits the old MTU. Keep discovery from raising it after the timeout.
	server.transport.initial_mtu = 1300;
	server.transport.mtu_discovery = false;
	let min_mtu = server.transport.min_mtu;
	server.transport.limits.send_rate = Some(Rate::BytesPerSecond(NonZeroU64::new(RATE).unwrap()));
	let (mut pair, client_ch, server_ch) = connected(many, server);
	let s = server_writes(&mut pair, server_ch, LEN);

	assert!(pair.server_conn_mut(server_ch).current_mtu() > min_mtu);
	pair.client.capture_inbound_packets = true;
	pair.client.captured_packets.clear();
	rebind(&mut pair);
	ping_for(&mut pair, client_ch, server_ch, Duration::from_secs(60));
	assert_eq!(pair.server_conn_mut(server_ch).current_mtu(), min_mtu);
	let first = pair
		.client
		.captured_packets
		.first()
		.expect("the rebound client heard nothing");
	let challenge = frame::Iter::new(Bytes::copy_from_slice(first), false)
		.unwrap()
		.any(|frame| matches!(frame, Ok(Frame::PathChallenge(_))));
	assert!(
		challenge,
		"an ACK alone reached the rebound client before its PATH_CHALLENGE"
	);
	assert_eq!(client_reads(&mut pair, client_ch, s), LEN);
}

#[test]
fn rebinding_holds_acks_for_a_capped_challenge() {
	holds_acks_for_a_capped_challenge(false);
}

#[test]
fn rebinding_holds_acks_for_a_capped_challenge_many() {
	holds_acks_for_a_capped_challenge(true);
}

/// A rebound client keeps its IP, so the server's path to its new port keeps the RTT sample the
/// old one gave (RFC 9000 section 9.4): with every PATH_CHALLENGE there lost, the server falls
/// back within three of that path's probe timeouts, not three of RFC 9002's 999 ms initial ones
fn known_rtt_falls_back_quickly(many: bool) {
	let _guard = subscribe();
	let (mut pair, client_ch, server_ch) = connected(many, server_config());
	let old = pair.client.addr;
	let rebound = rebind(&mut pair);
	pair.client_conn_mut(client_ch).ping();
	let mut migrated = None;
	let fell_back = loop {
		pair.drive_client();
		pair.server.drive(pair.time, pair.client.addr);
		pair.server.outbound.retain(|(packet, _)| packet.remote != rebound);
		pair.drive_server();
		match pair.server_conn_mut(server_ch).remote_address() {
			addr if addr == rebound => {
				migrated.get_or_insert(pair.time);
			}
			addr if addr == old && migrated.is_some() => break pair.time,
			_ => {}
		}
		let next = min_opt(pair.client.next_wakeup(), pair.server.next_wakeup()).expect("nothing scheduled");
		pair.time = pair.time.max(next);
	};
	let waited = fell_back.saturating_duration_since(migrated.unwrap());
	// The pair's 40 ms RTT gives a probe timeout far below RFC 9002's 999 ms
	assert!(waited < Duration::from_secs(1), "waited {waited:?} to fall back");
}

#[test]
fn rebinding_with_a_known_rtt_falls_back_quickly() {
	known_rtt_falls_back_quickly(false);
}

#[test]
fn rebinding_with_a_known_rtt_falls_back_quickly_many() {
	known_rtt_falls_back_quickly(true);
}
