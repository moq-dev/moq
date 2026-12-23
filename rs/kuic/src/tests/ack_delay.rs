//! The local `max_ack_delay`: what each side advertises and waits, the ACK it rides at the front
//! of a full STREAM packet once half of it has passed, and what each delay costs in packets and
//! tail-loss recovery over seeded, bufferbloated paths
//!
//! The sweeps log their measurements at `info`; run them with `--nocapture` to compare delays.

use std::collections::HashMap;

use super::*;
use crate::frame::Frame;

/// The RFC 9000 default every peer assumed before this side advertised its own
const RFC_DELAY: Duration = Duration::from_millis(25);
/// The default this side advertises
const DEFAULT_DELAY: Duration = Duration::from_millis(50);

/// A transport delaying its ACKs by `delay`, numbering packets without gaps so a lone PING never
/// arrives out of order
fn transport(delay: Duration) -> transport::Config {
	transport::Config {
		max_ack_delay: delay,
		deterministic_packet_numbers: true,
		..transport::Config::default()
	}
}

/// A pair whose endpoints both delay their ACKs by `delay`, `latency` apart
fn pair(delay: Duration, latency: Duration) -> (Pair, client::Config) {
	let mut server = server_config();
	server.transport = transport(delay);
	let mut pair = Pair::new(Default::default(), server);
	pair.latency = latency;
	let mut client = client_config();
	client.transport = transport(delay);
	(pair, client)
}

/// Whether a decrypted packet carries nothing but acknowledgements
fn ack_only(payload: &[u8]) -> bool {
	frame::Iter::new(Bytes::copy_from_slice(payload), false)
		.unwrap()
		.all(|frame| matches!(frame.unwrap(), Frame::Ack(_) | Frame::PathAck(_) | Frame::Padding))
}

#[test]
fn default_is_fifty_ms() {
	assert_eq!(transport::Config::default().max_ack_delay, DEFAULT_DELAY);
}

/// Each side advertises its delay in whole milliseconds and holds a lone packet's ACK exactly
/// that long, whether or not the peer asks for ACK_FREQUENCY
#[test]
fn lone_packet_waits_the_advertised_delay() {
	let _guard = subscribe();
	for adaptive in [false, true] {
		for (configured, advertised) in [
			(Duration::from_millis(1), 1),
			(Duration::from_micros(1_999), 1),
			(RFC_DELAY, 25),
			(Duration::from_millis(30), 30),
			(DEFAULT_DELAY, 50),
			(Duration::from_millis(200), 200),
		] {
			let (mut pair, client) = pair(configured, Duration::ZERO);
			let (client_ch, server_ch) = match adaptive {
				true => pair.connect_with(client),
				false => pair.connect_without_ack_frequency(client),
			};
			pair.drive();
			let label = format!("{configured:?}, adaptive {adaptive}");
			assert_eq!(
				pair.client_conn_mut(client_ch).peer_max_ack_delay(),
				VarInt(advertised),
				"{label}"
			);
			assert_eq!(
				pair.server_conn_mut(server_ch).peer_max_ack_delay(),
				VarInt(advertised),
				"{label}"
			);

			let acks = pair.client_conn_mut(client_ch).stats().frame_rx.acks;
			let start = pair.time;
			pair.client_conn_mut(client_ch).ping();
			pair.drive_client();
			pair.drive_server();
			pair.drive_client();
			assert_eq!(pair.client_conn_mut(client_ch).stats().frame_rx.acks, acks, "{label}");
			pair.drive();
			assert_eq!(
				pair.client_conn_mut(client_ch).stats().frame_rx.acks,
				acks + 1,
				"{label}"
			);
			assert_eq!(pair.time - start, Duration::from_millis(advertised), "{label}");
		}
	}
}

/// A client sending full packets acknowledges the server's lone PING at the front of the first
/// one it sends once half its delay has passed, which decodes to the ACK and then the STREAM data
/// filling the rest, rather than in a packet of its own once the delay runs out
#[test]
fn ack_rides_ahead_of_full_stream_packets() {
	let _guard = subscribe();
	let latency = Duration::from_millis(10);
	let (mut pair, client) = pair(DEFAULT_DELAY, latency);
	let (client_ch, server_ch) = pair.connect_with(client);
	pair.drive();
	let s = pair
		.client_streams(client_ch)
		.open(Dir::Uni, Default::default())
		.unwrap();
	pair.client_send(client_ch, s).write(&mut &[0; 500_000][..]).unwrap();

	pair.server_conn_mut(server_ch).ping();
	let pinged = pair.time;
	pair.server.capture_inbound_packets = true;
	// Each packet the client sent, with when it arrived
	let mut sent = Vec::new();
	let acks = pair.server_conn_mut(server_ch).stats().frame_rx.acks;
	drive_until(&mut pair, |pair| {
		let at = pair.time;
		sent.extend(pair.server.captured_packets.drain(..).map(|packet| (at, packet)));
		pair.server_conn_mut(server_ch).stats().frame_rx.acks > acks
	});

	let full = sent.iter().map(|(_, packet)| packet.len()).max().unwrap();
	let decode = |packet: &[u8]| -> Vec<Frame> {
		frame::Iter::new(Bytes::copy_from_slice(packet), false)
			.unwrap()
			.map(Result::unwrap)
			.collect()
	};
	let mut acked = sent
		.iter()
		.map(|(at, packet)| (at, packet, decode(packet)))
		.filter(|(_, _, frames)| frames.iter().any(|frame| matches!(frame, Frame::Ack(_))));
	let (at, packet, frames) = acked.next().unwrap();
	assert!(acked.next().is_none(), "the PING was acknowledged twice");
	assert!(matches!(frames[0], Frame::Ack(_)), "{frames:?}");
	assert!(
		frames[1..].iter().all(|frame| matches!(frame, Frame::Stream(_))),
		"{frames:?}"
	);
	assert!(frames.len() > 1, "{frames:?}");
	assert_eq!(packet.len(), full, "the ACK shrank the packet");
	// The PING arrived a latency after it left, and the ACK a latency after the client sent it
	let held = (*at - pinged).saturating_sub(2 * latency);
	assert!(
		DEFAULT_DELAY / 2 <= held && held < DEFAULT_DELAY,
		"the ACK left {held:?} after the PING arrived"
	);
}

/// A client sending DATAGRAMs too large to share a packet with an ACK never sends its ACK of the
/// server's PINGs in a packet of only that ACK and a PING, which elicits an ACK of its own
#[test]
fn ack_never_displaces_a_full_datagram() {
	let _guard = subscribe();
	let (mut pair, client) = pair(DEFAULT_DELAY, LATENCY);
	let (client_ch, server_ch) = pair.connect_with(client);
	pair.drive();
	pair.to_server.bottleneck = Some(Bottleneck::new(RATE, BUFFER, false));
	pair.server.capture_inbound_packets = true;
	let max = pair.client_datagrams(client_ch).max_size().unwrap();
	let start = pair.time;
	let acks = pair.server_conn_mut(server_ch).stats().frame_rx.acks;
	// One PING per ACK delay and more, so each waits for half the delay or the timer, never the
	// Ack-Eliciting Threshold
	let gap = DEFAULT_DELAY + LATENCY;
	let mut pinged = start;
	let mut pings = 0;
	let (mut packets, mut ack_ping) = (0, 0);
	drive_until(&mut pair, |pair| {
		for packet in pair.server.captured_packets.drain(..) {
			let frames: Vec<Frame> = frame::Iter::new(Bytes::from(packet), false)
				.unwrap()
				.map(Result::unwrap)
				.collect();
			let only = |frame: &Frame| matches!(frame, Frame::Ack(_) | Frame::Ping | Frame::Padding);
			if frames.iter().all(only) && frames.iter().any(|frame| matches!(frame, Frame::Ping)) {
				ack_ping += 1;
			}
			packets += 1;
		}
		while pair.client_datagrams(client_ch).send_buffer_space() >= max {
			pair.client_datagrams(client_ch)
				.send(Bytes::from(vec![0; max]), Default::default())
				.unwrap();
		}
		if pair.time >= pinged.saturating_add(gap) {
			pair.server_conn_mut(server_ch).ping();
			pinged = pair.time;
			pings += 1;
		}
		// Send what was just queued, so the next wakeup counts it
		pair.drive_client();
		pair.drive_server();
		pair.time >= start.saturating_add(Duration::from_secs(2))
	});
	let acked = pair.server_conn_mut(server_ch).stats().frame_rx.acks - acks;
	info!(packets, pings, acked, ack_ping, "datagrams");
	// The full queue drops some of the ACKs
	assert!(pings >= 10 && acked >= pings / 2, "{acked} ACKs of {pings} PINGs");
	assert_eq!(ack_ping, 0, "of {packets} packets");
}

/// Full DATAGRAMs leave the peer's ACK-only packets pending until its PING needs an ACK.
#[test]
fn ping_ack_covers_deferred_lazy_ack() {
	// Keep the ACK-only phase shorter than half the server's probe interval. A bundled
	// liveness PING would solicit the very ACK this test defers until the explicit PING.
	const COUNT: usize = 256;
	let (mut client, mut server) = (client_config(), server_config());
	// One no shorter than the idle timeout would be replaced by a shorter one.
	(client.transport.idle_timeout, server.transport.idle_timeout) = (None, None);
	server.transport.limits.ping_interval = Some(4 * COUNT as u32 * DEFAULT_DELAY);
	let mut pair = Pair::new(Default::default(), server);
	let (client_ch, server_ch) = pair.connect_without_ack_frequency(client);
	pair.drive();
	pair.server.capture_inbound_packets = true;
	let acks = pair.client_conn_mut(client_ch).stats().frame_rx.acks;
	// Cross the lazy threshold and let skipped packet numbers grow the ACK across ranges.
	for _ in 0..COUNT {
		let max = pair.client_datagrams(client_ch).max_size().unwrap();
		pair.client_datagrams(client_ch)
			.send(Bytes::from(vec![0; max]), Default::default())
			.unwrap();
		pair.drive();
	}
	assert_eq!(
		pair.client_conn_mut(client_ch).stats().frame_rx.acks - acks,
		COUNT as u64
	);
	assert_eq!(pair.server.captured_packets.len(), COUNT);
	pair.server.captured_packets.clear();

	pair.server_conn_mut(server_ch).ping();
	pair.drive();
	assert_eq!(pair.server.captured_packets.len(), 1);
	let packet = pair.server.captured_packets.pop().unwrap();
	let mut frames = frame::Iter::new(Bytes::from(packet), false).unwrap();
	let Frame::Ack(ack) = frames.next().unwrap().unwrap() else {
		panic!("expected an ACK of the PING");
	};
	assert!(ack.iter().map(Iterator::count).sum::<usize>() > COUNT);
}

/// Video at 2 Mbit/s and 30 fps, a stream per frame
const FPS: u64 = 30;
const FRAME: usize = 250_000 / FPS as usize;
/// The bottleneck each direction runs through, 3 Mbit/s with four bandwidth-delay products of
/// queue at a 40 ms RTT
const RATE: u64 = 375_000;
const BUFFER: u32 = 60_000;
const LATENCY: Duration = Duration::from_millis(20);

/// What a side sends
#[derive(Debug, Clone, Copy)]
enum Workload {
	/// 10 s of video from the client, and from the server too, half a frame later, when
	/// `bidirectional`
	Video { bidirectional: bool },
	/// A megabyte each way on one stream, as fast as the path allows, so every packet but a
	/// stream's last fills its MTU
	Bulk,
}

/// What a run cost
#[derive(Debug, Default)]
struct Packets {
	/// Datagrams each side sent, client first
	datagrams: [u64; 2],
	/// Of those, the packets that carried only acknowledgements
	ack_only: [u64; 2],
	/// Each direction's 99th percentile delay from a stream's write to its last byte read
	p99: [Duration; 2],
}

/// One direction's streams
#[derive(Default)]
struct Direction {
	/// When each stream was written, and how long it is
	written: HashMap<StreamId, (Instant, usize)>,
	backlog: Vec<(StreamId, Vec<u8>)>,
	read: HashMap<StreamId, usize>,
	delays: Vec<Duration>,
}

/// Runs `workload` over a bufferbloated path, both ends delaying their ACKs by `delay`
fn run(seed: u64, delay: Duration, workload: Workload) -> Packets {
	entropy::reseed(seed);
	let (mut pair, client) = pair(delay, LATENCY);
	// Isolate the advertised delay on the one-way path. An adaptive sender
	// changes when flow-control frames come back, hiding the piggyback opportunity.
	let (client_ch, server_ch) = match workload {
		Workload::Video { bidirectional: false } => pair.connect_without_ack_frequency(client),
		_ => pair.connect_with(client),
	};
	pair.drive();
	pair.to_server.bottleneck = Some(Bottleneck::new(RATE, BUFFER, false));
	pair.to_client.bottleneck = Some(Bottleneck::new(RATE, BUFFER, false));
	pair.client.capture_inbound_packets = true;
	pair.server.capture_inbound_packets = true;
	let before = [
		pair.client_conn_mut(client_ch).stats().udp_tx.datagrams,
		pair.server_conn_mut(server_ch).stats().udp_tx.datagrams,
	];
	let mut packets = Packets::default();
	let start = pair.time;
	let end = start.saturating_add(Duration::from_secs(10));
	let drain = end.saturating_add(Duration::from_secs(1));
	// Frame `n` of `side`, the server's half a frame after the client's
	let frame_at = |side: usize, n: u64| {
		start.saturating_add(Duration::from_nanos((2 * n + side as u64) * 1_000_000_000 / (2 * FPS)))
	};
	// The next frame each side writes, if it writes video
	let (senders, mut frames) = match workload {
		Workload::Video { bidirectional } => (1 + bidirectional as usize, [Some(0), bidirectional.then_some(0)]),
		// Each side writes its one stream up front
		Workload::Bulk => (2, [None; 2]),
	};
	let mut sides = [Direction::default(), Direction::default()];
	if let Workload::Bulk = workload {
		for (side, direction) in sides.iter_mut().enumerate() {
			let mut streams = match side {
				0 => pair.client_streams(client_ch),
				_ => pair.server_streams(server_ch),
			};
			let id = streams.open(Dir::Uni, Default::default()).unwrap();
			direction.written.insert(id, (start, 1_000_000));
			direction.backlog.push((id, vec![0; 1_000_000]));
		}
	}

	loop {
		let now = pair.time;
		for (side, direction) in sides.iter_mut().enumerate() {
			while let Some(n) = frames[side]
				&& frame_at(side, n) <= now
			{
				// The last frame is due before the end
				frames[side] = (frame_at(side, n + 1) < end).then_some(n + 1);
				let mut streams = match side {
					0 => pair.client_streams(client_ch),
					_ => pair.server_streams(server_ch),
				};
				let id = streams.open(Dir::Uni, Default::default()).expect("stream limit");
				direction.written.insert(id, (now, FRAME));
				direction.backlog.push((id, vec![0; FRAME]));
			}
		}
		for (side, direction) in sides.iter_mut().enumerate() {
			direction.backlog.retain_mut(|(id, data)| {
				let mut stream = match side {
					0 => pair.client_send(client_ch, *id),
					_ => pair.server_send(server_ch, *id),
				};
				while !data.is_empty() {
					match stream.try_write(&mut &data[..]) {
						Poll::Ready(Ok(n)) => drop(data.drain(..n)),
						Poll::Pending => return true,
						Poll::Ready(Err(e)) => panic!("write: {e}"),
					}
				}
				stream.finish().unwrap();
				false
			});
		}

		pair.drive_client();
		pair.drive_server();
		for (side, received) in [
			(1, &mut pair.client.captured_packets),
			(0, &mut pair.server.captured_packets),
		] {
			packets.ack_only[side] += received.drain(..).filter(|packet| ack_only(packet)).count() as u64;
		}

		// Each side reads what the other wrote
		for (side, direction) in sides.iter_mut().enumerate() {
			let conn = match side {
				0 => pair.server_conn_mut(server_ch),
				_ => pair.client_conn_mut(client_ch),
			};
			while let Some(id) = conn.streams().accept(Dir::Uni) {
				direction.read.insert(id, 0);
			}
			direction.read.retain(|&id, bytes| {
				let mut stream = conn.recv_stream(id);
				let mut chunks = stream.test_reader();
				loop {
					match chunks.try_next(usize::MAX) {
						Poll::Ready(Ok(Some(chunk))) => *bytes += chunk.len(),
						Poll::Ready(Ok(None)) => break,
						Poll::Pending => return true,
						Poll::Ready(Err(e)) => panic!("read: {e}"),
					}
				}
				let (at, len) = direction.written[&id];
				assert_eq!(*bytes, len);
				direction.delays.push(now - at);
				false
			});
		}

		let done = match workload {
			Workload::Video { .. } => now >= drain,
			Workload::Bulk => sides.iter().all(|direction| direction.delays.len() == 1),
		};
		if done {
			break;
		}
		let next = [
			pair.client.next_wakeup(),
			pair.server.next_wakeup(),
			frames[0].map(|n| frame_at(0, n)),
			frames[1].map(|n| frame_at(1, n)),
			Some(drain),
		];
		pair.time = pair.time.max(next.into_iter().flatten().min().unwrap());
	}

	for (side, direction) in sides.iter_mut().enumerate().take(senders) {
		assert_eq!(direction.delays.len(), direction.written.len(), "streams never arrived");
		direction.delays.sort();
		packets.p99[side] = direction.delays[direction.delays.len() * 99 / 100];
	}
	packets.datagrams = [
		pair.client_conn_mut(client_ch).stats().udp_tx.datagrams - before[0],
		pair.server_conn_mut(server_ch).stats().udp_tx.datagrams - before[1],
	];
	info!(?delay, ?workload, seed, ?packets, "packets");
	packets
}

/// Video one way: the receiver has nothing to ride on, so its ACKs go alone at whatever pace the
/// default Ack-Eliciting Threshold sets. The sender
/// acknowledges the receiver's flow-control frames, and at 50 ms every such ACK waits for the
/// next frame, 33 ms on, rather than going alone when 25 ms runs out first.
#[test]
fn unidirectional_video_packets() {
	let _guard = subscribe();
	let video = Workload::Video { bidirectional: false };
	let rfc = run(1, RFC_DELAY, video);
	let default = run(1, DEFAULT_DELAY, video);
	assert!(default.ack_only[0] < rfc.ack_only[0], "{default:?} against {rfc:?}");
	assert!(default.ack_only[1] <= rfc.ack_only[1], "{default:?} against {rfc:?}");
	assert!(default.p99[0] <= rfc.p99[0], "{default:?} against {rfc:?}");
}

/// Video both ways, half a frame apart, and a megabyte each way as fast as the path allows: the
/// longer delay sends no more ACKs alone, and delivers no later
#[test]
fn bidirectional_packets() {
	let _guard = subscribe();
	for workload in [Workload::Video { bidirectional: true }, Workload::Bulk] {
		let rfc = run(1, RFC_DELAY, workload);
		let default = run(1, DEFAULT_DELAY, workload);
		for side in 0..2 {
			assert!(
				default.ack_only[side] <= rfc.ack_only[side],
				"{workload:?} side {side}: {default:?} against {rfc:?}"
			);
		}
	}
}

/// How long the last packet of a write takes to reach the server when the path drops it, and the
/// first probe flight too when `probe_lost`, with the server delaying its ACKs by `delay`
fn lost_tail(delay: Duration, probe_lost: bool) -> Duration {
	let (mut pair, client) = pair(delay, LATENCY);
	let (client_ch, server_ch) = pair.connect_with(client);
	pair.drive();
	// A settled RTT, as a media connection has by its first isolated loss
	for _ in 0..10 {
		pair.time = pair.time.saturating_add(Duration::from_millis(100));
		pair.client_conn_mut(client_ch).ping();
		pair.drive();
	}
	let s = pair
		.client_streams(client_ch)
		.open(Dir::Uni, Default::default())
		.unwrap();
	pair.client_send(client_ch, s).write(&mut &[0; 1_000][..]).unwrap();
	let start = pair.time;
	pair.to_server.loss = 1.0;
	let mut lost = 1 + probe_lost as u64;
	let mut sent = client_probes(&mut pair, client_ch);
	let mut read = 0;
	drive_until(&mut pair, |pair| {
		let probes = client_probes(pair, client_ch);
		if probes > sent && lost > 0 {
			lost -= 1;
			if lost == 0 {
				pair.to_server.loss = 0.0;
			}
		}
		sent = probes;
		let conn = pair.server_conn_mut(server_ch);
		if conn.streams().accept(Dir::Uni).is_some() || read > 0 {
			let mut stream = conn.recv_stream(s);
			let mut chunks = stream.test_reader();
			while let Poll::Ready(Ok(Some(chunk))) = chunks.try_next(usize::MAX) {
				read += chunk.len();
			}
		}
		read == 1_000
	});
	let recovered = pair.time - start;
	info!(?delay, probe_lost, ?recovered, "lost tail");
	recovered
}

/// An isolated lost tail waits out the client's probe timeout, which carries the server's
/// advertised delay: the 50 ms default costs 25 ms more than RFC 9000's 25 ms, and twice that
/// again when the first probe flight is lost too, since the backed-off timeout doubles it
#[test]
fn lost_tail_recovery() {
	let _guard = subscribe();
	let extra = DEFAULT_DELAY - RFC_DELAY;
	for (probe_lost, backoff) in [(false, 1), (true, 3)] {
		let rfc = lost_tail(RFC_DELAY, probe_lost);
		let default = lost_tail(DEFAULT_DELAY, probe_lost);
		assert_eq!(default - rfc, extra * backoff, "{default:?} against {rfc:?}");
	}
}
