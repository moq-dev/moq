//! A client that rebinds and then sends only small packets, as keep-alive PINGs, gives the
//! server a small anti-amplification budget at its new address, which the server's PATH_CHALLENGE
//! there has to fit in, on both routes

use std::{
	num::{NonZeroU8, NonZeroU64},
	sync::atomic::AtomicBool,
};

use super::*;
use crate::{Rate, connection::Stats, path::Id};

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

/// How a rebound client's address validates
#[derive(Clone, Copy, PartialEq)]
enum Validation {
	Answered,
	/// All the server first sends there is lost
	FirstLost,
	/// All the client sends once the server moved there is lost, its answers included
	Unanswered,
}

/// A server with a DATAGRAM of the largest size due every millisecond, and with `stream` some
/// STREAM data, to a client that rebinds: the server holds none of it back for repeats of its
/// PATH_CHALLENGE, but repeats that often enough to validate the path even if the first is lost
fn largest_datagrams_ride_out_validation(many: bool, mtu_discovery: bool, stream: bool, validation: Validation) {
	const EVERY: Duration = Duration::from_millis(1);
	let _guard = subscribe();
	let mut server = server_config();
	server.transport.mtu_discovery = mtu_discovery;
	let (mut pair, client_ch, server_ch) = connected(many, server);
	// Neither end's window holds anything back, so only the challenge can
	let open = Arc::new(Collapsed {
		held: Default::default(),
	});
	let now = pair.time;
	pair.client_conn_mut(client_ch).set_congestion(now, open.clone());
	pair.server_conn_mut(server_ch).set_congestion(now, open);
	let s = server_writes(&mut pair, server_ch, 100);
	let mut rebound = None;
	let mut moved = false;
	// When the server moved to the new address, with its counters then
	let mut migrated: Option<(Instant, Stats)> = None;
	let token = |pair: &mut Pair| pair.server_conn_mut(server_ch).path_challenge_token(Id::ZERO);
	let mut challenge = None;
	// The STREAM frames sent, and when the last was
	let mut streamed = (0, pair.time);
	// The PATH_CHALLENGEs sent, when the last was, and the longest wait for one
	let mut challenged = (0, pair.time, Duration::ZERO);
	for tick in 0..1000u128 {
		if tick == 50 {
			// Credit to send to the new address all along, with little to acknowledge later: a
			// packet of ACKs would carry the challenge too
			for _ in 0..500 {
				pair.client_datagrams(client_ch)
					.send(Bytes::from(vec![3; 1000]), Default::default())
					.unwrap();
			}
		}
		if tick == 50 + pair.latency.as_millis() {
			// As that arrives, which is from the new address
			rebound = Some(rebind(&mut pair));
		}
		let max = pair.server_datagrams(server_ch).max_size().unwrap();
		pair.server_datagrams(server_ch)
			.send(Bytes::from(vec![1; max]), Default::default())
			.unwrap();
		if stream {
			pair.server_send(server_ch, s).write(&mut &[2; 100][..]).unwrap();
		}

		let end = pair.time.saturating_add(EVERY);
		while pair.time < end {
			pair.drive_client();
			pair.server.drive(pair.time, pair.client.addr);
			if let Some(rebound) = rebound
				&& !moved && pair.server_conn_mut(server_ch).remote_address() == rebound
			{
				moved = true;
				match validation {
					Validation::Answered => {}
					Validation::FirstLost => pair.server.outbound.retain(|(packet, _)| packet.remote != rebound),
					Validation::Unanswered => pair.to_server.loss = 1.0,
				}
			}
			pair.drive_server();
			let next = min_opt(pair.client.next_wakeup(), pair.server.next_wakeup()).map_or(end, |next| next.min(end));
			pair.time = next.max(pair.time.saturating_add(Duration::from_micros(1)));
		}
		while pair.client_datagrams(client_ch).recv().is_some() {}
		while pair.server_datagrams(server_ch).recv().is_some() {}

		let now = pair.server_conn_mut(server_ch).stats();
		if now.frame_tx.stream > streamed.0 {
			streamed = (now.frame_tx.stream, pair.time);
		}
		let Some((at, first)) = migrated else {
			migrated = moved.then_some((pair.time, now));
			challenge = token(&mut pair);
			challenged = (now.frame_tx.path_challenge, pair.time, Duration::ZERO);
			continue;
		};
		let waited = pair.time - at;
		challenged.2 = challenged.2.max(pair.time - challenged.1);
		if now.frame_tx.path_challenge > challenged.0 {
			(challenged.0, challenged.1) = (now.frame_tx.path_challenge, pair.time);
		}
		if Some(pair.server_conn_mut(server_ch).remote_address()) != rebound {
			// It gave up, three probe timeouts after it began
			assert!(validation == Validation::Unanswered, "fell back after {waited:?}");
			let held = challenged.2;
			assert!(
				held <= waited / 3 + 2 * EVERY,
				"no PATH_CHALLENGE for {held:?} of {waited:?}"
			);
			return;
		}
		// One that a challenge displaces waits a tick at most
		let datagrams = now.frame_tx.datagram - first.frame_tx.datagram;
		assert!(
			u128::from(datagrams) + 1 >= waited.as_millis(),
			"{datagrams} DATAGRAMs in {waited:?}"
		);
		let held = pair.time - streamed.1;
		assert!(!stream || held < pair.latency, "no STREAM data for {held:?}");
		match token(&mut pair) {
			// Every datagram had room for a full-size one, whose answer needs no second
			Some(token) => assert_eq!(Some(token), challenge, "challenged anew after {waited:?}"),
			None => {
				assert!(validation != Validation::Unanswered, "validated unanswered");
				return;
			}
		}
	}
	panic!("the path neither validated nor fell back");
}

/// [`largest_datagrams_ride_out_validation`] at the smallest path MTU, where a full DATAGRAM leaves
/// less than a challenge must fill, and at a larger one
fn largest_datagrams_ride_out(many: bool, validation: Validation) {
	for mtu_discovery in [false, true] {
		for stream in [false, true] {
			largest_datagrams_ride_out_validation(many, mtu_discovery, stream, validation);
		}
	}
}

#[test]
fn rebinding_holds_no_datagram_for_a_repeated_challenge() {
	largest_datagrams_ride_out(false, Validation::Answered);
}

#[test]
fn rebinding_holds_no_datagram_for_a_repeated_challenge_many() {
	largest_datagrams_ride_out(true, Validation::Answered);
}

#[test]
fn rebinding_repeats_a_lost_challenge_among_datagrams() {
	largest_datagrams_ride_out(false, Validation::FirstLost);
}

#[test]
fn rebinding_repeats_a_lost_challenge_among_datagrams_many() {
	largest_datagrams_ride_out(true, Validation::FirstLost);
}

#[test]
fn rebinding_repeats_an_unanswered_challenge_among_datagrams() {
	largest_datagrams_ride_out(false, Validation::Unanswered);
}

#[test]
fn rebinding_repeats_an_unanswered_challenge_among_datagrams_many() {
	largest_datagrams_ride_out(true, Validation::Unanswered);
}

/// A server with DATAGRAMs of the largest size always due, to a client that rebinds and then sends
/// little: of the few packets the new address may be sent before it answers, more than the first
/// carry the challenge, so the path validates in one round trip though that one is lost
fn lost_challenge_with_little_credit(many: bool, mtu_discovery: bool) {
	let _guard = subscribe();
	let mut server = server_config();
	server.transport.mtu_discovery = mtu_discovery;
	let (mut pair, client_ch, server_ch) = connected(many, server);
	let open = Arc::new(Collapsed {
		held: Default::default(),
	});
	let now = pair.time;
	pair.server_conn_mut(server_ch).set_congestion(now, open);
	let mut lost = false;
	let mut rebound = None;
	let rebinds = 50 + pair.latency.as_millis();
	for tick in 0..=rebinds + 2 * pair.latency.as_millis() {
		if tick == 50 {
			pair.client_datagrams(client_ch)
				.send(Bytes::from(vec![3; 1100]), Default::default())
				.unwrap();
		}
		if tick == rebinds {
			rebound = Some(rebind(&mut pair));
		}
		let max = pair.server_datagrams(server_ch).max_size().unwrap();
		pair.server_datagrams(server_ch)
			.send(Bytes::from(vec![1; max]), Default::default())
			.unwrap();
		let end = pair.time.saturating_add(Duration::from_millis(1));
		while pair.time < end {
			pair.drive_client();
			pair.server.drive(pair.time, pair.client.addr);
			if let Some(rebound) = rebound
				&& !lost && let Some(first) = pair
				.server
				.outbound
				.iter()
				.position(|(packet, _)| packet.remote == rebound)
			{
				pair.server.outbound.remove(first);
				lost = true;
			}
			pair.drive_server();
			let next = min_opt(pair.client.next_wakeup(), pair.server.next_wakeup()).map_or(end, |next| next.min(end));
			pair.time = next.max(pair.time.saturating_add(Duration::from_micros(1)));
		}
		while pair.client_datagrams(client_ch).recv().is_some() {}
		while pair.server_datagrams(server_ch).recv().is_some() {}
		if lost && pair.server_conn_mut(server_ch).path_challenge_token(Id::ZERO).is_none() {
			assert_eq!(Some(pair.server_conn_mut(server_ch).remote_address()), rebound);
			return;
		}
	}
	panic!("the new address did not validate in one round trip");
}

#[test]
fn rebinding_with_little_credit_survives_a_lost_challenge() {
	for mtu_discovery in [false, true] {
		lost_challenge_with_little_credit(false, mtu_discovery);
	}
}

#[test]
fn rebinding_with_little_credit_survives_a_lost_challenge_many() {
	for mtu_discovery in [false, true] {
		lost_challenge_with_little_credit(true, mtu_discovery);
	}
}

/// Hand the server a packet of the client's with `payload`, sent from `from`, returning what the
/// server sends
fn hears(pair: &mut Pair, client_ch: ConnectionHandle, from: SocketAddr, payload: &[u8]) -> Vec<(Transmit, Bytes)> {
	pair.time = pair.time.saturating_add(Duration::from_millis(1));
	let now = pair.time;
	let packet = pair
		.client_conn_mut(client_ch)
		.forge_packet(now, SpaceId::Data, payload);
	pair.server.inbound.push_back((now, None, packet.as_slice().into()));
	pair.server.drive(now, from);
	pair.server.outbound.drain(..).collect()
}

/// The PATH_RESPONSE to `token`
fn response(token: u64) -> Vec<u8> {
	let mut response = vec![0x1b];
	response.extend_from_slice(&token.to_be_bytes());
	response
}

/// The tokens of the challenges in the datagrams of `sent` that went to `to`
fn challenges(pair: &mut Pair, sent: &[(Transmit, Bytes)], to: SocketAddr) -> Vec<u64> {
	let now = pair.time;
	pair.client.capture_inbound_packets = true;
	pair.client.captured_packets.clear();
	for (transmit, datagram) in sent.iter().filter(|(transmit, _)| transmit.remote == to) {
		pair.client.inbound.push_back((now, transmit.ecn, datagram[..].into()));
	}
	pair.client.receive_without_sending(now, pair.server.addr);
	pair.client.capture_inbound_packets = false;
	mem::take(&mut pair.client.captured_packets)
		.into_iter()
		.flat_map(|packet| frame::Iter::new(packet.into(), false).unwrap())
		.filter_map(|frame| match frame {
			Ok(Frame::PathChallenge(token)) => Some(token),
			_ => None,
		})
		.collect()
}

/// How a server gets back to the address it last validated, whose full-size challenge was open
/// when the client's next address took over
#[derive(Clone, Copy, Debug, PartialEq)]
enum Back {
	/// The next address never answers
	TimesOut,
	/// The next address never answers, though the validated one answers the probe there
	Probed,
	/// The client is heard at the validated address again
	Returns,
}

/// A client's address that only a short challenge validated is the last validated one once the
/// client moves on, so the server goes back to it (RFC 9000 section 9.3.2) and sends the full-size
/// challenge it still owes. The path is live again once that is `answered`, or once it times out,
/// which leaves the path at the minimum MTU.
fn resumes_full_size_challenge(many: bool, back: Back, answered: bool) {
	let (mut pair, client_ch, server_ch) = connected(many, server_config());
	pair.drive();
	let mtu = pair.server_conn_mut(server_ch).path_mtu();
	assert!(mtu > INITIAL_MTU);
	let validated = rebind(&mut pair);
	let next = SocketAddr::new(Ipv6Addr::LOCALHOST.into(), pair.next_port());

	// A bare PING affords only a short challenge
	hears(&mut pair, client_ch, validated, &[0x01]);
	let short = pair.server_conn_mut(server_ch).path_challenge_token(Id::ZERO).unwrap();
	hears(&mut pair, client_ch, validated, &response(short));
	let full = pair.server_conn_mut(server_ch).path_challenge_token(Id::ZERO).unwrap();
	assert_ne!(full, short, "validated at full size at once");
	let s = server_writes(&mut pair, server_ch, 5000);
	let now = pair.time;
	pair.server.drive(now, validated);
	pair.server.outbound.clear();

	// A challenge the server has yet to answer as the client moves on
	let now = pair.time;
	let challenge = pair
		.client_conn_mut(client_ch)
		.forge_packet(now, SpaceId::Data, &[0x1a, 1, 2, 3, 4, 5, 6, 7, 8]);
	pair.server.inbound.push_back((now, None, challenge.as_slice().into()));
	pair.server.receive_only(now, validated);
	let responses = pair.server_conn_mut(server_ch).stats().frame_tx.path_response;

	let sent = hears(&mut pair, client_ch, next, &[0x01]);
	let server = pair.server_conn_mut(server_ch);
	assert_eq!(server.remote_address(), next);
	assert_eq!(server.stats().frame_tx.path_response, responses + 1);
	if back == Back::Probed {
		let probes = challenges(&mut pair, &sent, validated);
		assert_eq!(probes.len(), 1);
		hears(&mut pair, client_ch, validated, &response(probes[0]));
		assert_eq!(pair.server_conn_mut(server_ch).remote_address(), next);
	}

	let sent = match back {
		Back::Returns => hears(&mut pair, client_ch, validated, &[0x01]),
		Back::TimesOut | Back::Probed => {
			let deadline = pair.time.saturating_add(Duration::from_secs(5));
			loop {
				assert!(pair.time < deadline, "never fell back");
				pair.time = pair.server.next_wakeup().unwrap().max(pair.time);
				let now = pair.time;
				pair.server.drive(now, next);
				let sent: Vec<_> = pair.server.outbound.drain(..).collect();
				if pair.server_conn_mut(server_ch).remote_address() != next {
					break sent;
				}
			}
		}
	};
	let server = pair.server_conn_mut(server_ch);
	assert_eq!(server.remote_address(), validated, "{back:?}");
	assert!(!server.has_prev_path());
	assert_eq!(server.path_state(Id::ZERO), Some(path::State::Validating));
	let resumed = server.path_challenge_token(Id::ZERO).expect("the check resumed");
	assert_ne!(resumed, full);
	let sent: Vec<_> = sent
		.into_iter()
		.filter(|(transmit, _)| transmit.remote == validated)
		.collect();
	assert!(sent[0].1.len() >= usize::from(INITIAL_MTU), "a short challenge");
	assert_eq!(challenges(&mut pair, &sent[..1], validated), [resumed]);

	if answered {
		hears(&mut pair, client_ch, validated, &response(resumed));
	} else {
		let deadline = pair.time.saturating_add(Duration::from_secs(5));
		while pair.server_conn_mut(server_ch).path_challenge_token(Id::ZERO).is_some() {
			assert!(pair.time < deadline, "the check never timed out");
			pair.time = pair.server.next_wakeup().unwrap().max(pair.time);
			let now = pair.time;
			pair.server.drive(now, validated);
			pair.server.outbound.clear();
		}
	}
	let server = pair.server_conn_mut(server_ch);
	assert_eq!(server.remote_address(), validated);
	assert_eq!(server.path_challenge_token(Id::ZERO), None);
	assert_eq!(server.path_state(Id::ZERO), Some(path::State::Live));
	assert_eq!(server.path_mtu(), if answered { mtu } else { INITIAL_MTU });

	// What was in flight across the moves still arrives, and nothing stays charged to the path
	pair.drive();
	assert_eq!(client_reads(&mut pair, client_ch, s), 5000);
	pair.drive();
	let server = pair.server_conn_mut(server_ch);
	assert_eq!(server.remote_address(), validated);
	assert_eq!(server.in_flight_and_window().0, 0);
	assert_matches!(server.error(), None);
}

#[test]
fn falling_back_resumes_the_full_size_challenge() {
	let _guard = subscribe();
	for many in [false, true] {
		for back in [Back::TimesOut, Back::Probed, Back::Returns] {
			for answered in [true, false] {
				resumes_full_size_challenge(many, back, answered);
			}
		}
	}
}
