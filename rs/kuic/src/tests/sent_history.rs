//! The packets a connection still tracks, as sent or as lost, stay within what its congestion
//! windows let out, whichever addresses the peer uses and whatever it acknowledges

use std::ops::Range;

use super::*;
use crate::range_set::ArrayRangeSet;

const CLIENT: Ipv4Addr = Ipv4Addr::new(192, 0, 2, 1);

/// A connected pair whose server sends no MTU probe and skips no packet number, either of which
/// would vary what it tracks
fn connected() -> (Pair, ConnectionHandle, ConnectionHandle) {
	connect(server_config())
}

/// [`connected`], with a server otherwise configured as `server`
fn connect(mut server: server::Config) -> (Pair, ConnectionHandle, ConnectionHandle) {
	server.transport.mtu_discovery = false;
	server.transport.deterministic_packet_numbers = true;
	let mut pair = Pair::new(Default::default(), server);
	pair.latency = Duration::from_millis(10);
	let mut client = client_config();
	client.transport.mtu_discovery = false;
	let (client_ch, server_ch) = pair.connect_with(client);
	pair.drive();
	(pair, client_ch, server_ch)
}

/// Deliver `payload` to the server from `from` as the client's next packet, which the client does
/// not track, and return what the server sends in answer
fn deliver(pair: &mut Pair, client_ch: ConnectionHandle, from: SocketAddr, payload: &[u8]) -> Vec<(Transmit, Bytes)> {
	let now = pair.time;
	let packet = pair
		.client_conn_mut(client_ch)
		.forge_packet(now, SpaceId::Data, payload);
	pair.server
		.inbound
		.push_back((now, Some(EcnCodepoint::Ect0), packet.as_slice().into()));
	pair.server.drive(now, from);
	pair.server.outbound.drain(..).collect()
}

/// Hand the client the datagrams of `sent` that went to `to`, which it answers once driven
fn receive(pair: &mut Pair, sent: Vec<(Transmit, Bytes)>, to: SocketAddr) {
	let now = pair.time;
	for (transmit, datagram) in sent {
		if transmit.remote == to {
			pair.client.inbound.push_back((now, transmit.ecn, datagram[..].into()));
		}
	}
	pair.client.receive_without_sending(now, pair.server.addr);
}

/// A PING padded so that the anti-amplification limit lets the server answer in full
fn ping() -> Vec<u8> {
	let mut ping = vec![0; 1100];
	ping[0] = 0x01;
	ping
}

/// Move the server to `to` and answer its challenge there, acknowledging nothing
fn validate(pair: &mut Pair, client_ch: ConnectionHandle, server_ch: ConnectionHandle, to: SocketAddr) {
	let sent = deliver(pair, client_ch, to, &ping());
	assert_eq!(pair.server_conn_mut(server_ch).remote_address(), to);
	assert!(pair.server_conn_mut(server_ch).has_prev_path());
	pair.client.capture_inbound_packets = true;
	pair.client.captured_packets.clear();
	receive(pair, sent, to);
	let token = mem::take(&mut pair.client.captured_packets)
		.into_iter()
		.flat_map(|packet| frame::Iter::new(packet.into(), false).unwrap())
		.find_map(|frame| match frame {
			Ok(Frame::PathChallenge(token)) => Some(token),
			_ => None,
		})
		.expect("the server challenged the address");
	let mut response = vec![0; 1100];
	response[0] = 0x1b;
	response[1..9].copy_from_slice(&token.to_be_bytes());
	deliver(pair, client_ch, to, &response);
	assert!(!pair.server_conn_mut(server_ch).has_prev_path());
}

fn address(hop: u16) -> SocketAddr {
	SocketAddr::new(CLIENT.into(), 1000 + hop)
}

/// Open a server stream and write `len` bytes on it, sending what the server may now
fn write(pair: &mut Pair, server_ch: ConnectionHandle, len: usize) -> StreamId {
	let s = pair
		.server_streams(server_ch)
		.open(Dir::Uni, Default::default())
		.unwrap();
	pair.server_send(server_ch, s).write(&mut &vec![0xab; len][..]).unwrap();
	let now = pair.time;
	pair.server.drive(now, pair.client.addr);
	s
}

/// Grow the server's window and lose a flight that fills it, returning its packets and the window
fn fill_window(pair: &mut Pair, client_ch: ConnectionHandle, server_ch: ConnectionHandle) -> (Range<u64>, u64) {
	let s = write(pair, server_ch, 200_000);
	pair.drive();
	read(pair, client_ch, s);
	let server = pair.server_conn_mut(server_ch);
	let first = server.packet_numbers(SpaceId::Data).0;
	let window = server.in_flight_and_window().1;
	write(pair, server_ch, window as usize);
	for _ in 0..20 {
		pair.time = pair.time.saturating_add(Duration::from_millis(1));
		let now = pair.time;
		pair.server.drive(now, pair.client.addr);
	}
	pair.server.outbound.clear();
	let end = pair.server_conn_mut(server_ch).packet_numbers(SpaceId::Data).0;
	assert!(end - first > 40, "a flight of {}", end - first);
	(first..end, window)
}

/// Everything the client can read of server stream `s`
fn read(pair: &mut Pair, client_ch: ConnectionHandle, s: StreamId) -> usize {
	assert_eq!(pair.client_streams(client_ch).accept(Dir::Uni), Some(s));
	let mut recv = pair.client_recv(client_ch, s);
	let mut chunks = recv.test_reader();
	let mut read = 0;
	while let Poll::Ready(Ok(Some(chunk))) = chunks.try_next(usize::MAX) {
		read += chunk.len();
	}
	read
}

const LEN: usize = 5000;

/// A server moved from one unvalidated address to the next tracks what it sent to the latest and to
/// the address it validated, whose data in flight arrives once the server is back there
#[test]
fn moving_on_forgets_the_unvalidated_address() {
	let _guard = subscribe();
	let (mut pair, client_ch, server_ch) = connected();
	let client = pair.client.addr;
	let s = write(&mut pair, server_ch, LEN);
	pair.server.outbound.clear();
	let before = pair.server_conn_mut(server_ch).tracked_packets().0;
	assert!(before >= LEN / 1200);

	let tracked: Vec<_> = (0..64)
		.map(|hop| {
			deliver(&mut pair, client_ch, address(hop), &ping());
			let server = pair.server_conn_mut(server_ch);
			assert_eq!(server.remote_address(), address(hop));
			assert!(server.has_prev_path());
			server.tracked_packets().0
		})
		.collect();
	assert!(tracked[0] > before, "the challenge is tracked");
	assert_eq!(tracked, [tracked[0]; 64]);

	// Back on the address it validated, it tracks what it sent there alone
	let now = pair.time;
	let packet = pair
		.client_conn_mut(client_ch)
		.forge_packet(now, SpaceId::Data, &[0x01]);
	pair.server.inbound.push_back((now, None, packet.as_slice().into()));
	pair.server.receive_only(now, client);
	let server = pair.server_conn_mut(server_ch);
	assert_eq!(server.remote_address(), client);
	assert!(!server.has_prev_path());
	assert_eq!(server.tracked_packets().0, before);

	pair.drive();
	assert_eq!(read(&mut pair, client_ch, s), LEN);
}

/// A server that validates one address after another tracks what it sent to the latest two, and
/// data it sent to the first arrives at the last
#[test]
fn validating_an_address_forgets_all_but_the_last_two() {
	let _guard = subscribe();
	let (mut pair, client_ch, server_ch) = connected();
	let s = write(&mut pair, server_ch, LEN);
	pair.server.outbound.clear();

	let tracked: Vec<_> = (0..32)
		.map(|hop| {
			validate(&mut pair, client_ch, server_ch, address(hop));
			pair.server_conn_mut(server_ch).tracked_packets().0
		})
		.collect();
	let most = tracked[..4].iter().max().unwrap();
	assert!(tracked.iter().all(|sent| sent <= most), "{tracked:?}");

	pair.client.addr = address(31);
	pair.client_conn_mut(client_ch).ping();
	pair.drive();
	assert_eq!(pair.server_conn_mut(server_ch).remote_address(), address(31));
	assert_eq!(read(&mut pair, client_ch, s), LEN);
}

/// What is in flight when the client's new address validates is left to its ACKs: a flight that
/// arrives goes out once, and one that does not goes out again
#[test]
fn a_validated_address_change_resends_only_losses() {
	let _guard = subscribe();
	for delivered in [true, false] {
		let (mut pair, client_ch, server_ch) = connected();
		let s = write(&mut pair, server_ch, LEN);
		let flight: Vec<_> = pair.server.outbound.drain(..).collect();
		assert!(flight.len() > 3, "{}", flight.len());

		if delivered {
			let client = pair.client.addr;
			receive(&mut pair, flight, client);
		}
		// Its ACK is still to come
		pair.client.addr = address(0);
		validate(&mut pair, client_ch, server_ch, address(0));
		let sent = pair.server_conn_mut(server_ch).stats().frame_tx.stream;
		pair.client_conn_mut(client_ch).ping();
		pair.drive();

		assert_eq!(read(&mut pair, client_ch, s), LEN);
		let stats = pair.server_conn_mut(server_ch).stats();
		assert_eq!(stats.frame_tx.stream == sent, delivered);
		assert_eq!(stats.path.lost_packets == 0, delivered);
	}
}

/// A packet of ACKs alone is declared lost like any other, but leaves nothing to undo
#[test]
fn a_lost_ack_only_packet_leaves_no_record() {
	let _guard = subscribe();
	let (mut pair, client_ch, server_ch) = connected();
	let client = pair.client.addr;
	for _ in 0..200 {
		// An IMMEDIATE_ACK after the PING draws an ACK alone
		deliver(&mut pair, client_ch, client, &[0x01, 0x1f]);
	}
	acknowledge_largest(&mut pair, client_ch, server_ch);
	let server = pair.server_conn_mut(server_ch);
	assert!(server.stats().path.lost_packets > 100, "{:?}", server.stats().path);
	assert_eq!(server.tracked_packets().1, 0);
}

/// Acknowledge only the server's latest packet
fn acknowledge_largest(pair: &mut Pair, client_ch: ConnectionHandle, server_ch: ConnectionHandle) {
	let largest = pair.server_conn_mut(server_ch).packet_numbers(SpaceId::Data).0 - 1;
	acknowledge(pair, client_ch, largest..largest + 1, None);
}

fn acknowledge(pair: &mut Pair, client_ch: ConnectionHandle, packets: Range<u64>, ecn: Option<frame::EcnCounts>) {
	let mut ranges = ArrayRangeSet::new();
	ranges.insert(packets);
	let mut ack = Vec::new();
	frame::Ack::encode(0, &ranges, ecn.as_ref(), false, &mut ack);
	let client = pair.client.addr;
	deliver(pair, client_ch, client, &ack);
}

/// The records of lost packets stay within the congestion window at any round-trip time, here one of
/// several seconds
#[test]
fn lost_records_stay_within_the_window() {
	let _guard = subscribe();
	let (mut pair, client_ch, server_ch) = connected();
	let client = pair.client.addr;
	let challenge = |i: u64| {
		let mut challenge = vec![0x1a];
		challenge.extend(i.to_be_bytes());
		challenge
	};

	let first = pair.server_conn_mut(server_ch).packet_numbers(SpaceId::Data).0;
	for i in 0..8 {
		deliver(&mut pair, client_ch, client, &challenge(i));
	}
	let last = pair.server_conn_mut(server_ch).packet_numbers(SpaceId::Data).0;
	for _ in 0..20 {
		pair.time = pair.time.saturating_add(Duration::from_secs(1));
		deliver(&mut pair, client_ch, client, &[0x01]);
	}
	for packet in first..last {
		acknowledge(&mut pair, client_ch, packet..packet + 1, None);
	}
	assert!(pair.server_conn_mut(server_ch).rtt() > Duration::from_secs(5));

	let mut most = 0;
	for round in 0..500 {
		for i in 0..6 {
			deliver(&mut pair, client_ch, client, &challenge(100 + 6 * round + i));
		}
		deliver(&mut pair, client_ch, client, &[0x01, 0x1f]);
		acknowledge_largest(&mut pair, client_ch, server_ch);
		pair.time = pair.time.saturating_add(Duration::from_millis(1));
		let server = pair.server_conn_mut(server_ch);
		let window = server.in_flight_and_window().1;
		let (sent, lost) = server.tracked_packets();
		most = most.max(lost);
		// The smallest packet that counts in flight here is over 30 bytes, and one round's losses
		// come on top
		assert!(
			lost as u64 <= window / 30 + 6,
			"{lost} lost, {sent} sent, {window} window"
		);
	}
	let lost = pair.server_conn_mut(server_ch).stats().path.lost_packets;
	assert!(lost > 4 * most as u64, "{lost} lost, {most} recorded");
}

/// A flight that later packets overtook, and that several ACKs find lost, is no congestion once it
/// all arrives: its first loss cuts the window, but its records outlive the cut
#[test]
fn a_late_flight_undoes_the_cut_its_losses_made() {
	let _guard = subscribe();
	let mut server = server_config();
	// It cuts its window at the first loss, where BBR3 weighs a round's
	server.transport.congestion = Arc::new(congestion::cubic::Config::default());
	let (mut pair, client_ch, server_ch) = connect(server);
	let (flight, window) = fill_window(&mut pair, client_ch, server_ch);
	let before = pair.server_conn_mut(server_ch).stats().path;

	for packet in flight.end - 4..flight.end {
		acknowledge(&mut pair, client_ch, packet..packet + 1, None);
	}
	let server = pair.server_conn_mut(server_ch);
	let cut = server.in_flight_and_window().1;
	assert!(cut < window, "{cut} of {window}");
	let lost = server.stats().path.lost_packets - before.lost_packets;
	assert!(lost * 1200 > cut, "{lost} packets fit in {cut}");

	acknowledge(&mut pair, client_ch, flight, None);
	let server = pair.server_conn_mut(server_ch);
	assert_eq!(
		server.stats().path.spurious_congestion_events,
		before.spurious_congestion_events + 1
	);
	assert!(server.in_flight_and_window().1 >= window);
}

/// The marks of packets sent to an address the client left are not its new one's congestion, even
/// once a smaller window there forgot that they were lost
#[test]
fn a_forgotten_losses_mark_is_no_congestion() {
	let _guard = subscribe();
	let (mut pair, client_ch, server_ch) = connected();
	let (flight, _) = fill_window(&mut pair, client_ch, server_ch);
	validate(&mut pair, client_ch, server_ch, address(0));
	pair.client.addr = address(0);
	let mut counts = pair.client_conn_mut(client_ch).ecn_counters(SpaceId::Data);

	// Its next two ACKs find the flight lost, then forget most of it
	let acknowledge_next = |pair: &mut Pair, counts: &mut frame::EcnCounts| {
		for _ in 0..4 {
			deliver(pair, client_ch, address(0), &[0x01, 0x1f]);
		}
		counts.ect0 += 1;
		let next = pair.server_conn_mut(server_ch).packet_numbers(SpaceId::Data).0;
		acknowledge(pair, client_ch, next - 1..next, Some(*counts));
	};
	acknowledge_next(&mut pair, &mut counts);
	let recorded = pair.server_conn_mut(server_ch).tracked_packets().1;
	acknowledge_next(&mut pair, &mut counts);
	let kept = pair.server_conn_mut(server_ch).tracked_packets().1;
	assert!(kept + 10 < recorded, "{kept} of {recorded}");

	let before = pair.server_conn_mut(server_ch).stats().path.congestion_events;
	counts.ce += 10;
	acknowledge(&mut pair, client_ch, flight.start..flight.start + 10, Some(counts));
	acknowledge_next(&mut pair, &mut counts);
	let events = |pair: &mut Pair| pair.server_conn_mut(server_ch).stats().path.congestion_events;
	assert_eq!(events(&mut pair), before);

	// The next packet's mark is the new address's
	counts.ce += 1;
	counts.ect0 -= 1;
	acknowledge_next(&mut pair, &mut counts);
	assert_eq!(events(&mut pair), before + 1);
	assert!(pair.server_conn_mut(server_ch).using_ecn());
}

/// A mark on a packet sent to an address the server gave up is not its validated path's congestion,
/// but the next mark is
#[test]
fn a_forgotten_packets_mark_is_no_congestion() {
	let _guard = subscribe();
	let (mut pair, client_ch, server_ch) = connected();
	let client = pair.client.addr;
	let mut away = deliver(&mut pair, client_ch, address(0), &ping());
	for (transmit, _) in away.iter_mut().filter(|(transmit, _)| transmit.remote == address(0)) {
		assert_eq!(transmit.ecn, Some(EcnCodepoint::Ect0));
		transmit.ecn = Some(EcnCodepoint::Ce);
	}
	// It reaches the client, whose ACK of it comes once the server is back
	receive(&mut pair, away, address(0));
	assert_eq!(pair.client_conn_mut(client_ch).ecn_counters(SpaceId::Data).ce, 1);
	let back = deliver(&mut pair, client_ch, client, &[0x01]);
	receive(&mut pair, back, client);
	assert_eq!(pair.server_conn_mut(server_ch).remote_address(), client);
	assert!(!pair.server_conn_mut(server_ch).has_prev_path());

	let events = |pair: &mut Pair| pair.server_conn_mut(server_ch).stats().path.congestion_events;
	let before = events(&mut pair);
	pair.server_conn_mut(server_ch).ping();
	pair.drive();
	assert_eq!(events(&mut pair), before);

	pair.congestion_experienced = true;
	pair.server_conn_mut(server_ch).ping();
	pair.drive_server();
	pair.congestion_experienced = false;
	pair.drive();
	assert_eq!(events(&mut pair), before + 1);
	assert!(pair.server_conn_mut(server_ch).using_ecn());
}
