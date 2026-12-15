use super::*;
use crate::Error;
use bytes::Bytes;
use kodecs_srt::caller::ConnectionReject;
use kodecs_srt::options::KeySize;
use std::time::Duration;

/// Dial `addr` with `stream_id` as the gateway's own client does.
async fn call(addr: SocketAddr, stream_id: &str, latency: Duration) -> Connection {
	crate::srt::call(addr, stream_id.parse().unwrap(), options(latency))
		.await
		.unwrap()
}

/// kodecs-srt's default sender buffer holds libsrt's 8192 packets, which a large keyframe
/// needs (see the burst test below).
#[test]
fn the_sender_buffer_holds_libsrts_window() {
	assert!(options(DEFAULT_LATENCY).sender.buffer_size.0 >= 8192 * SRT_PAYLOAD as u64);
}

/// A stream id is where encoders put their token, so rejecting one that names no resource
/// must not log it.
#[tokio::test]
#[tracing_test::traced_test]
async fn rejecting_a_stream_id_logs_no_credentials() {
	const SECRET: &str = "s3cr3t-tok3n";
	kio::clock::host_time(); // real SRT sockets
	let mut server = Server::bind("127.0.0.1:0".parse().unwrap(), Config::default())
		.await
		.unwrap();
	let addr = server.local_addr();
	let accept = tokio::spawn(async move { server.accept().await.is_some() });

	let stream_id = format!("#!::m=publish,jwt={SECRET}").parse().unwrap();
	let result = kio::clock::timeout(
		Duration::from_secs(10),
		crate::srt::call(addr, stream_id, options(DEFAULT_LATENCY)),
	)
	.await
	.expect("the caller never heard back");
	assert!(result.is_err(), "a stream id without a resource was accepted");
	accept.abort();

	assert!(logs_contain("rejecting SRT: no usable stream id"));
	assert!(!logs_contain(SECRET), "a credential reached the logs");
}

/// Regression: a 32-packet sender buffer, srt-tokio's and kodecs-srt 0.1's default, evicts unsent packets
/// once a burst overflows it, wedging the connection within the first few messages.
#[tokio::test]
async fn accepted_socket_sends_a_burst_larger_than_the_default_buffer() {
	kio::clock::host_time(); // real SRT sockets
	// TSBPD holds every payload for the negotiated latency before releasing it, so
	// ask for a short one: this asserts buffering, not delay.
	let mut server = Server::bind(
		"127.0.0.1:0".parse().unwrap(),
		Config {
			latency: Duration::from_millis(50),
		},
	)
	.await
	.unwrap();
	let addr = server.local_addr();
	let caller = tokio::spawn(call(addr, "#!::r=buffer-test,m=request", Duration::from_millis(50)));

	let request = server.accept().await.expect("an SRT request");
	let Request::Play(play) = request else {
		panic!("m=request must create a play request");
	};
	let mut sender = play.0.request.accept(None).await.unwrap().unwrap();
	let mut receiver = caller.await.unwrap();

	// Several times the 32-packet default, which stalls before the tenth message. Keep it
	// well under the ~1000 packets the sender paces out per second while its send buffer
	// ages: past that, SRT drops the tail of the burst as too late and never retransmits
	// it, which is a property of the burst size rather than of the buffer under test.
	const MESSAGES: usize = 128;
	for sequence in 0..MESSAGES {
		sender
			.send(kio::clock::now(), Bytes::copy_from_slice(&sequence.to_be_bytes()))
			.await
			.unwrap();
	}

	for sequence in 0..MESSAGES {
		let (_, payload) = kio::clock::timeout(Duration::from_secs(3), receiver.recv())
			.await
			.expect("SRT sender stalled after its small default buffer overflowed")
			.expect("SRT sender closed before the burst finished");
		assert_eq!(payload.as_ref(), sequence.to_be_bytes());
	}
}

/// An ingest's clock starts when the sender sent its first timestamp, not once TSBPD released
/// it a receive latency later.
#[tokio::test]
async fn an_ingest_clock_starts_at_the_send_time() {
	kio::clock::host_time(); // real SRT sockets
	const LATENCY: Duration = Duration::from_millis(300);
	const CLIP: &[u8] = include_bytes!("../../../moq-mux/src/container/ts/test_data/scte35/bbb5s.ts");
	let mut server = Server::bind("127.0.0.1:0".parse().unwrap(), Config { latency: LATENCY })
		.await
		.unwrap();
	let caller = tokio::spawn(call(server.local_addr(), "#!::r=live,m=publish", LATENCY));
	let Some(Request::Publish(publish)) = server.accept().await else {
		panic!("m=publish must create a publish request");
	};
	let (origin, driver) = origin::Producer::new(origin::Config::default());
	tokio::spawn(moq_net::clock::run(driver));
	let consumer = origin.consume();

	let send = async {
		use moq_mux::catalog::Stream as _;
		let mut sender = caller.await.unwrap();
		let sent = kio::clock::wall();
		for payload in CLIP.chunks(SRT_PAYLOAD) {
			sender
				.send(kio::clock::now(), Bytes::copy_from_slice(payload))
				.await
				.unwrap();
		}
		let broadcast = consumer
			.follow("live", None)
			.unwrap()
			.available()
			.await
			.unwrap()
			.unwrap();
		let mut catalog = moq_mux::catalog::Consumer::<moq_mux::container::ts::Ext>::new(
			&broadcast,
			moq_mux::catalog::CatalogFormat::Hang,
		)
		.await
		.unwrap();
		let snapshot = catalog.next().await.unwrap().expect("a catalog").value;
		(sent, snapshot.sync.clock.expect("a clock"))
	};
	let (sent, clock) = tokio::select! {
		result = publish.accept(Import::new(&origin, moq_net::Path::from_static("live"))) => panic!("the ingest ended: {result:?}"),
		read = kio::clock::timeout(Duration::from_secs(10), send) => read.expect("no catalog"),
	};

	// The import anchors on the clip's first PTS, in its first few payloads.
	let pts = CLIP
		.as_chunks::<188>()
		.0
		.iter()
		.find_map(|pkt| {
			// The payload, past any adaptation field, of a packet starting a PES.
			let start = match pkt[3] & 0x20 {
				0 => 4,
				_ => 5 + usize::from(pkt[4]),
			};
			let pes = pkt.get(start..).filter(|_| pkt[1] & 0x40 != 0)?;
			let b = pes.strip_prefix(&[0, 0, 1])?.get(6..11)?;
			Some(
				u64::from(b[0] >> 1 & 7) << 30
					| u64::from(b[1]) << 22
					| u64::from(b[2] >> 1) << 15
					| u64::from(b[3]) << 7
					| u64::from(b[4] >> 1),
			)
		})
		.expect("a PES");
	let placed = clock
		.wall_clock(moq_net::Timestamp::from_scale(pts, 90_000).unwrap())
		.unwrap();
	let gap = placed.checked_duration_since(sent).unwrap_or_default()
		+ sent.checked_duration_since(placed).unwrap_or_default();
	assert!(
		gap < LATENCY / 3,
		"placed {gap:?} from the send time, under a {LATENCY:?} latency"
	);
}

/// A report counting `packets` data packets of `payload` SRT payload bytes each, the way
/// kodecs-srt does: IPv4, UDP, and SRT headers included, one of them NAKed.
fn report(packets: u64, payload: u64) -> SocketStatistics {
	let mut stats = SocketStatistics::default();
	stats.tx_all_packets = packets;
	stats.tx_all_bytes = packets * (payload + 44);
	stats.tx_data = packets;
	stats.tx_bytes = packets * (payload + 44);
	stats.tx_loss_data = 1;
	stats.rx_all_packets = 2 * packets;
	stats.rx_all_bytes = 2 * packets * (payload + 44);
	stats
}

/// Each report replaces the last, a count short of its own headers never underflows, and the
/// final report stays after the stream ends.
#[tokio::test]
async fn wire_counts_srt_packets_without_ip_and_udp() {
	let wire = Wire::new();
	let mut short = SocketStatistics::default();
	short.tx_all_bytes = 10;
	short.tx_all_packets = 1;
	let reports = [report(2, 1316), short];
	record(futures::stream::iter(reports), wire.clone(), MediaDirection::Send, drop).await;
	assert_eq!((wire.sent_bytes(), wire.received_bytes(), wire.lost_bytes()), (0, 0, 0));

	let reports = [report(2, 1316), report(3, 1316)];
	record(futures::stream::iter(reports), wire.clone(), MediaDirection::Send, drop).await;
	// 16 bytes of SRT header per packet, and nothing of IP or UDP.
	assert_eq!(wire.sent_bytes(), 3 * (1316 + 16));
	assert_eq!(wire.received_bytes(), 6 * (1316 + 16));
	// The NAKed packet weighs the mean data packet.
	assert_eq!(wire.lost_bytes(), 1316 + 16);
}

/// A packet the receiver NAKed counts as lost whether or not the sender sent it again: one
/// given up as too late to play is never retransmitted.
#[test]
fn lost_bytes_count_naked_packets_not_retransmissions() {
	let mut stats = report(10, 1316);
	stats.tx_loss_data = 4;
	stats.tx_retransmit_data = 1;
	stats.tx_dropped_data = 3;
	assert_eq!(lost_bytes(&stats), 4 * (1316 + 16));
	assert_eq!(lost_bytes(&SocketStatistics::default()), 0);
}

/// A report `secs` into a connection that has found `lost` gaps so far.
fn gaps_at(secs: u64, lost: u64) -> SocketStatistics {
	let mut stats = SocketStatistics::default();
	stats.elapsed_time = Duration::from_secs(secs);
	stats.rx_loss_data = lost;
	stats
}

/// A connection logs its health once an interval has passed since the last line, counting
/// since that line, and once more for what is left when it ends.
#[tokio::test]
async fn health_is_logged_per_interval_and_at_the_end() {
	let reports = [1, 5, 6, 9, 10, 11]
		.into_iter()
		.zip([1, 3, 4, 4, 7, 9])
		.map(|(secs, lost)| gaps_at(secs, lost));
	let mut lost = Vec::new();
	record(
		futures::stream::iter(reports),
		Wire::new(),
		MediaDirection::Receive,
		|health| lost.push(health.lost),
	)
	.await;
	assert_eq!(lost, [3, 4, 2]);
}

/// A play's connection counts at least the SRT packets of the payload it sent.
/// kodecs-srt's own data-only counters give the ground truth: payload plus a 16 byte SRT
/// header per packet, retransmits included, once the 28 byte IP and UDP estimate is gone.
#[tokio::test]
async fn wire_covers_the_payload_a_connection_carried() {
	kio::clock::host_time(); // real SRT sockets
	const MESSAGES: u64 = 64;
	const PAYLOAD: u64 = SRT_PAYLOAD as u64;
	let mut server = Server::bind(
		"127.0.0.1:0".parse().unwrap(),
		Config {
			latency: Duration::from_millis(50),
		},
	)
	.await
	.unwrap();
	let addr = server.local_addr();
	let caller = tokio::spawn(call(addr, "#!::r=wire-test,m=request", Duration::from_millis(50)));
	let Some(Request::Play(play)) = server.accept().await else {
		panic!("m=request must create a play request");
	};
	let mut sender = play.0.request.accept(None).await.unwrap().unwrap();
	let mut receiver = caller.await.unwrap();

	let (sent, received) = (Wire::new(), Wire::new());
	let tracking = [
		track(&sender, sent.clone(), MediaDirection::Send, "wire-test"),
		track(&receiver, received.clone(), MediaDirection::Receive, "wire-test"),
	];
	let mut sender_reports = sender.statistics();
	let mut receiver_reports = receiver.statistics();
	for _ in 0..MESSAGES {
		sender
			.send(kio::clock::now(), Bytes::from(vec![7; SRT_PAYLOAD]))
			.await
			.unwrap();
	}
	for _ in 0..MESSAGES {
		kio::clock::timeout(Duration::from_secs(3), receiver.recv())
			.await
			.expect("the receiver stalled")
			.expect("the sender closed early");
	}

	// Wait for a report that has seen every data packet. A tracker holds it, or a later one,
	// by the time its stream ends.
	let report = kio::clock::timeout(
		Duration::from_secs(10),
		sender_reports.wait_for(|stats| stats.tx_unique_data >= MESSAGES),
	)
	.await
	.expect("the sender never reported its data")
	.expect("the sender's connection ended")
	.clone();
	// A late ACK under load makes SRT retransmit even on loopback, and the data counters count
	// every copy, so each packet sent carries the payload and its SRT header.
	assert_eq!(report.tx_unique_data, MESSAGES);
	assert_eq!(
		srt_bytes(report.tx_bytes, report.tx_data),
		report.tx_data * (PAYLOAD + 16)
	);
	// The receiver counts the packets it got on its own.
	// A packet that fills a gap counts as retransmitted rather than unique.
	let report = kio::clock::timeout(
		Duration::from_secs(10),
		receiver_reports.wait_for(|stats| stats.rx_unique_data + stats.rx_retransmit_data >= MESSAGES),
	)
	.await
	.expect("the receiver never reported its data")
	.expect("the receiver's connection ended")
	.clone();
	assert_eq!(
		srt_bytes(report.rx_bytes, report.rx_data),
		report.rx_data * (PAYLOAD + 16)
	);

	drop((sender, receiver));
	for task in tracking {
		task.await.unwrap();
	}
	assert!(
		sent.sent_bytes() >= MESSAGES * (PAYLOAD + 16),
		"sent {} for {MESSAGES} packets of {PAYLOAD} bytes",
		sent.sent_bytes()
	);
	assert!(received.received_bytes() >= MESSAGES * (PAYLOAD + 16));
	// The receiver answers with control packets alone.
	assert!(sent.received_bytes() < sent.sent_bytes());
}

/// A play's two ends at `latency`, its sender's packets crossing a shaper that holds them to
/// `rate`, with the server that accepted it.
async fn shaped_play(
	latency: Duration,
	rate: moq_shaper::Rate,
) -> (Server, Connection, Connection, moq_shaper::Shaper) {
	let mut server = Server::bind("127.0.0.1:0".parse().unwrap(), Config { latency })
		.await
		.unwrap();
	let shaper = moq_shaper::Shaper::bind(moq_shaper::Config {
		bind: "127.0.0.1:0".parse().unwrap(),
		target: server.local_addr(),
		seed: 1,
		up: moq_shaper::Profile::default(),
		down: moq_shaper::Profile {
			rate: Some(rate),
			..Default::default()
		},
	})
	.await
	.unwrap();
	let caller = tokio::spawn(call(shaper.addr(), "#!::r=health,m=request", latency));
	let Some(Request::Play(play)) = server.accept().await else {
		panic!("m=request must create a play request");
	};
	let sender = play.0.request.accept(None).await.unwrap().unwrap();
	(server, sender, caller.await.unwrap(), shaper)
}

/// Send `messages` packets at once into the shaper's queue, and wait for it to overflow.
async fn overflow(sender: &mut Connection, shaper: &moq_shaper::Shaper, messages: usize) {
	let burst = shaper.burst(moq_shaper::ingress::Direction::Down).unwrap();
	for _ in 0..messages {
		sender
			.send(kio::clock::now(), Bytes::from(vec![7; SRT_PAYLOAD]))
			.await
			.unwrap();
	}
	kio::clock::timeout(Duration::from_secs(10), burst.completed())
		.await
		.expect("the shaper's queue never filled")
		.unwrap();
	assert!(shaper.stats().down.overflowed > 0, "the shaper dropped nothing");
}

/// The first report from `reports` that `ready` accepts, as `direction`'s health so far.
async fn health_once(
	direction: MediaDirection,
	mut reports: watch::Receiver<SocketStatistics>,
	ready: impl FnMut(&SocketStatistics) -> bool,
) -> Health {
	let report = kio::clock::timeout(Duration::from_secs(10), reports.wait_for(ready))
		.await
		.expect("no report got there")
		.expect("the connection ended first")
		.clone();
	Health::between(direction, &SocketStatistics::default(), &report)
}

/// With a latency long enough to repair an overflowed queue, both ends count the losses and
/// retransmissions, the sender's wire counts the bytes it lost, and its health line names the
/// feed.
#[tokio::test]
#[tracing_test::traced_test]
async fn a_long_latency_repairs_what_a_full_queue_dropped() {
	kio::clock::host_time(); // real SRT sockets
	const MESSAGES: usize = 200;
	let rate = moq_shaper::Rate {
		bits_per_second: 20_000_000,
		burst: 16_000,
		queue: Duration::from_millis(10),
	};
	let (_server, mut sender, mut receiver, shaper) = shaped_play(Duration::from_secs(1), rate).await;
	let wire = Wire::new();
	let tracking = track(&sender, wire.clone(), MediaDirection::Send, "health");
	overflow(&mut sender, &shaper, MESSAGES).await;
	for _ in 0..MESSAGES {
		kio::clock::timeout(Duration::from_secs(3), receiver.recv())
			.await
			.expect("the receiver stalled")
			.expect("the sender closed early");
	}

	let received = health_once(MediaDirection::Receive, receiver.statistics(), |stats| {
		stats.rx_unique_data + stats.rx_retransmit_data >= MESSAGES as u64
	})
	.await;
	assert!(received.lost > 0 && received.retransmitted > 0, "{received:?}");
	assert!(received.rtt.is_some(), "the receiver measured no round trip");
	let sent = health_once(MediaDirection::Send, sender.statistics(), |stats| {
		stats.tx_retransmit_data > 0
	})
	.await;
	assert!(sent.lost > 0 && sent.rtt.is_some(), "{sent:?}");

	drop((sender, receiver));
	tracking.await.unwrap();
	assert!(wire.lost_bytes() > 0 && wire.lost_bytes() < wire.sent_bytes());
	assert!(logs_contain("path=health"), "the health line names no feed");
	assert!(logs_contain("SRT link health"));
}

/// A short latency behind a link far slower than the media cannot repair what the queue
/// dropped in time, so the receiver gives packets up as too late to play.
#[tokio::test]
async fn a_short_latency_behind_a_slow_link_gives_packets_up() {
	kio::clock::host_time(); // real SRT sockets
	let rate = moq_shaper::Rate {
		bits_per_second: 1_000_000,
		burst: 4_000,
		queue: Duration::from_millis(10),
	};
	let (_server, mut sender, mut receiver, shaper) = shaped_play(LATENCY, rate).await;
	let reports = receiver.statistics();
	// A receiver counts what it gives up only as it plays out.
	let playout = tokio::spawn(async move { while receiver.recv().await.is_some() {} });
	overflow(&mut sender, &shaper, 200).await;

	let received = health_once(MediaDirection::Receive, reports, |stats| stats.rx_dropped_data > 0).await;
	assert!(received.too_late > 0 && received.lost > 0, "{received:?}");
	playout.abort();
}

/// One muxer frame of `payload` bytes at `micros` of media time.
fn frame(micros: u64, payload: &[u8]) -> Frame {
	Frame::new(
		moq_net::Timestamp::from_micros(micros).unwrap(),
		Bytes::copy_from_slice(payload),
	)
}

/// A reordered (B-frame) timestamp arrives on the same generation, so it must be
/// clamped to the first packet rather than re-anchored: treating every backwards
/// step as a rewind would drag the whole stream onto the reorder's instant.
#[test]
fn a_reorder_is_not_a_rewind() {
	let start = Instant::ZERO.saturating_add(Duration::from_secs(1));
	let mut egress = Egress::default();

	let first = egress.push(&frame(1_400_000, &[1; SRT_PAYLOAD]), 0, start);
	let edge = egress.push(
		&frame(1_483_000, &[2; SRT_PAYLOAD]),
		0,
		start.saturating_add(Duration::from_millis(1)),
	);
	let reorder = egress.push(
		&frame(1_442_000, &[3; SRT_PAYLOAD]),
		0,
		start.saturating_add(Duration::from_millis(2)),
	);

	assert_eq!(first[0].0, start, "the first payload anchors the connection");
	assert_eq!(
		edge[0].0,
		start.saturating_add(Duration::from_millis(1)),
		"the live edge re-anchors"
	);
	assert_eq!(reorder[0].0, first[0].0, "the reorder is clamped, not re-anchored");
}

/// The 33-bit PTS wrap lives in the TS packets the muxer writes, not in the media
/// timestamps it stamps its frames with, so it never bumps the generation counter
/// and pacing runs straight through it.
#[test]
fn the_33_bit_wrap_is_not_a_rewind() {
	// 2^33 ticks of the 90 kHz TS clock, in microseconds: where a PTS wraps.
	const WRAP: u64 = (1u64 << 33) * 100 / 9;
	let start = moq_net::clock::Instant::now();
	let mut egress = Egress::default();

	let before = egress.push(&frame(WRAP - 25_000, &[1; SRT_PAYLOAD]), 0, start);
	let after = egress.push(
		&frame(WRAP + 25_000, &[2; SRT_PAYLOAD]),
		0,
		start.saturating_add(Duration::from_millis(50)),
	);

	assert_eq!(before[0].0, start);
	assert_eq!(
		after[0].0,
		start.saturating_add(Duration::from_millis(50)),
		"the wrap paces like any other 50ms step"
	);
}

/// Regression for the SRT half of #2833: a new program clock can start earlier than the
/// old one (a switch to another publisher identity starts its timeline over), so an
/// egress that keeps its old anchor maps the whole new span into the past, where the
/// first-packet floor collapses it onto one instant. The receiver then sees the program
/// stop until the media climbs back to where it left off, then the accumulated backlog
/// arrive at once.
#[test]
fn a_new_clock_re_anchors_the_pacing() {
	const SLOT: Duration = Duration::from_millis(25);
	let start = moq_net::clock::Instant::now();
	let mut egress = Egress::default();

	// Ten minutes into the program, on the muxer's 25ms grid.
	let first = egress.push(&frame(600_000_000, &[1; SRT_PAYLOAD]), 0, start);
	let second = egress.push(&frame(600_025_000, &[1; SRT_PAYLOAD]), 0, start.saturating_add(SLOT));
	assert_eq!(first[0].0, start, "the first payload anchors the connection");
	assert_eq!(second[0].0, start.saturating_add(SLOT));

	// The program switches to an identity whose timeline starts at zero.
	let mut now = start.saturating_add(2 * SLOT);
	let switched = egress.push(&frame(0, &[2; SRT_PAYLOAD]), 1, now);
	assert_eq!(switched[0].0, now, "the new generation becomes the live edge");

	// The grid slots that follow pace off the new anchor. Against the old one every
	// one of them is ten minutes in the past and clamps to `start`, so the receiver
	// gets the next ten minutes of program under a single timestamp.
	for slot in 1..=8u64 {
		now = now.saturating_add(SLOT);
		let chunks = egress.push(&frame(slot * 25_000, &[3; SRT_PAYLOAD]), 1, now);
		assert_eq!(chunks[0].0, now, "slot {slot} paces off the new anchor");
	}
}

/// Each run leaves with its own timestamp, even when shorter than an SRT payload.
#[test]
fn short_runs_leave_immediately_with_their_own_timestamp() {
	const SLOT: Duration = Duration::from_millis(25);
	let start = moq_net::clock::Instant::now();
	let mut egress = Egress::default();

	let clock = egress.push(&frame(600_000_000, &[1; 188]), 0, start);
	assert_eq!(clock, [(start, Bytes::from_static(&[1; 188]))]);

	let next = start.saturating_add(SLOT);
	let catch_up = egress.push(&frame(600_025_000, &[2; SRT_PAYLOAD + 188]), 0, next);
	assert_eq!(
		catch_up,
		[
			(next, Bytes::from_static(&[2; SRT_PAYLOAD])),
			(next, Bytes::from_static(&[2; 188]))
		]
	);

	let switched = egress.push(&frame(0, &[3; 188]), 1, next);
	assert_eq!(switched, [(next, Bytes::from_static(&[3; 188]))]);
}

/// End to end over a real SRT receiver: a publisher that declares a marker after
/// ten minutes must keep the program flowing, with the new generation stamped at
/// the wall clock it was muxed at rather than back at the connection's first packet.
///
/// The receiver's TSBPD releases each message at the origin instant the sender
/// stamped, so what it observes is exactly the pacing decision under test: with a
/// stale anchor the new generation carries the first packet's timestamp, which is
/// already a latency in the past by the time it is sent, so it is released at once
/// (or dropped as too late) instead of on the media clock.
#[tokio::test]
async fn a_publisher_marker_keeps_an_srt_receiver_playing() {
	use moq_mux::catalog::hang::Wire as MuxContainer;
	use moq_mux::container::{Producer, ts};
	use moq_net::Timestamp;

	kio::clock::host_time(); // real SRT sockets

	// Short enough to keep the test quick, long enough that the release instants
	// either side of the marker are separated by more than clock noise.
	const LATENCY: Duration = Duration::from_millis(300);
	// Ten minutes in, the span from the evidence on #2833.
	const OFFSET: u64 = 600_000_000;

	let (origin, driver) = moq_net::origin::Producer::new(moq_net::origin::Config::default());
	tokio::spawn(moq_net::clock::run(driver));
	let route = origin
		.route("marker", moq_net::origin::RouteOptions::default())
		.unwrap();
	let broadcast = route.broadcast();
	let mut catalog = moq_mux::catalog::Producer::new(
		&mut broadcast.clone(),
		moq_mux::catalog::Config::default().with_catalog(moq_mux::catalog::hang::Catalog::<ts::Ext>::default()),
	)
	.unwrap();
	let track = broadcast
		.create_track(
			broadcast.unique_name(".aac"),
			hang::container::track_info(hang::catalog::PRIORITY.audio),
		)
		.unwrap();
	{
		let mut guard = catalog.modify(None).unwrap();
		let mut config = hang::catalog::AudioConfig::new(hang::catalog::AAC { profile: 2 }, 48_000, 2);
		config.description = Some(Bytes::from_static(&[0x11, 0x90]));
		config.container = hang::catalog::Container::Legacy;
		guard.audio.renditions.insert(track.name().to_string(), config);
	}
	let mut producer = Producer::new(track, MuxContainer::legacy(moq_mux::container::Kind::Audio));

	// 100ms audio frames in one-second groups.
	fn write(producer: &mut Producer<MuxContainer>, count: u64, offset: u64) {
		for i in 0..count {
			producer
				.write(
					Frame::new(
						Timestamp::from_micros(offset + i * 100_000).unwrap(),
						Bytes::from_iter((0..180u16).map(|b| (b ^ i as u16) as u8)),
					)
					.with_keyframe(i % 10 == 0),
				)
				.unwrap();
			if i % 10 == 9 {
				producer.cut(None).unwrap();
			}
		}
	}

	let mut server = Server::bind("127.0.0.1:0".parse().unwrap(), Config { latency: LATENCY })
		.await
		.unwrap();
	let addr = server.local_addr();
	let caller = tokio::spawn(call(addr, "#!::r=marker,m=request", LATENCY));

	let Request::Play(play) = server.accept().await.expect("an SRT request") else {
		panic!("m=request must create a play request");
	};
	let consumer = origin.consume();
	let egress = tokio::spawn(async move {
		play.accept(Export::new(&consumer, moq_net::Path::from_static("marker")))
			.await
	});
	let mut receiver = caller.await.unwrap();

	// Three seconds of program, then wait until the receiver is actually playing it
	// so the marker lands a real wall-clock distance after the first packet.
	write(&mut producer, 30, OFFSET);
	let mut received = Vec::new();
	let first = kio::clock::timeout(Duration::from_secs(10), receiver.recv())
		.await
		.expect("the first payload never arrived")
		.expect("the SRT egress closed early");
	received.push(first);

	// The publisher declares a break and continues forward, with half a second written at
	// once: a longer burst would leave the marker's group stale before the egress reads it.
	producer.discontinuity().unwrap();
	write(&mut producer, 5, OFFSET + 3_000_000);

	// Drain until the muxer flags the break, which it does exactly once, on the new
	// generation's leading clock packet.
	let boundary = loop {
		let payload = kio::clock::timeout(Duration::from_secs(10), receiver.recv())
			.await
			.expect("the resumed generation never arrived")
			.expect("the SRT egress closed before the marker");
		received.push(payload);
		if let Some(index) = received.iter().position(|(_, payload)| flags_a_break(payload)) {
			break index;
		}
	};

	assert!(boundary > 0, "the break cannot be in the connection's first payload");
	assert!(
		received[boundary].0 > received[0].0.saturating_add(Duration::from_millis(100)),
		"the new generation must be stamped at the wall clock it was muxed at, \
		 not back at the first packet ({:?} after it)",
		received[boundary].0.saturating_duration_since(received[0].0),
	);
	assert!(
		received[boundary].0 > received[boundary - 1].0,
		"the new generation starts its own payload rather than joining the old tail's",
	);

	drop(receiver);
	egress.abort();
}

/// One publisher identity of `live`: an announced broadcast under its own identity with one
/// Legacy AAC track, for the egress tests.
struct Identity {
	_route: moq_net::origin::Route,
	catalog: moq_mux::catalog::Producer<moq_mux::container::ts::Ext>,
	audio: moq_mux::container::Producer<moq_mux::catalog::hang::Wire>,
}

impl Identity {
	fn publish(origin: &moq_net::origin::Producer, track: &str) -> Self {
		let route = origin.route("live", moq_net::origin::RouteOptions::default()).unwrap();
		let mut catalog = moq_mux::catalog::Producer::new(
			&mut route.broadcast().clone(),
			moq_mux::catalog::Config::default()
				.with_catalog(moq_mux::catalog::hang::Catalog::<moq_mux::container::ts::Ext>::default()),
		)
		.unwrap();
		let audio = route
			.broadcast()
			.create_track(track, hang::container::track_info(hang::catalog::PRIORITY.audio))
			.unwrap();
		let mut config = hang::catalog::AudioConfig::new(hang::catalog::AAC { profile: 2 }, 48_000, 2);
		config.description = Some(Bytes::from_static(&[0x11, 0x90]));
		config.container = hang::catalog::Container::Legacy;
		catalog
			.modify(None)
			.unwrap()
			.audio
			.renditions
			.insert(track.to_string(), config);
		let audio = moq_mux::container::Producer::new(
			audio,
			moq_mux::catalog::hang::Wire::legacy(moq_mux::container::Kind::Audio),
		);
		Self {
			_route: route,
			catalog,
			audio,
		}
	}

	/// Write `count` 100ms frames from `offset` microseconds, in one-second groups.
	fn write(&mut self, count: u64, offset: u64) {
		for i in 0..count {
			self.audio
				.write(
					Frame::new(
						moq_net::Timestamp::from_micros(offset + i * 100_000).unwrap(),
						bytes::Bytes::from_iter((0..180u16).map(|b| (b ^ i as u16) as u8)),
					)
					.with_keyframe(i % 10 == 0),
				)
				.unwrap();
			if i % 10 == 9 {
				self.audio.cut(None).unwrap();
			}
		}
	}

	/// End the broadcast cleanly.
	fn finish(mut self) {
		let _finished = self.audio.finish().unwrap();
		self.catalog.finish().unwrap();
	}
}

/// The caller's larger receive buffer also sets the muxer's delay before SRT sends.
#[tokio::test]
async fn export_uses_the_negotiated_send_latency() {
	const REQUESTED: Duration = Duration::from_secs(2);
	let mut server = loopback().await;
	let caller = tokio::spawn(call(server.local_addr(), "#!::r=live,m=request", REQUESTED));
	let Some(Request::Play(play)) = server.accept().await else {
		panic!("expected a play request");
	};
	let (origin, driver) = origin::Producer::new(origin::Config::default());
	tokio::spawn(moq_net::clock::run(driver));
	let mut source = Identity::publish(&origin, "audio");
	let consumer = origin.consume();
	let receive = async {
		let mut receiver = caller.await.unwrap();
		assert_eq!(receiver.settings().recv_tsbpd_latency, REQUESTED);
		let start = kio::clock::now();
		source.write(1, 0);
		// The SRT timestamp excludes the receiver's own TSBPD wait.
		let (sent, _) = receiver.recv().await.expect("egress closed before sending");
		let delay = sent.saturating_duration_since(start);
		assert!(delay >= REQUESTED, "first payload sent after {delay:?}");
	};
	tokio::select! {
		result = play.accept(Export::new(&consumer, moq_net::Path::from_static("live"))) => panic!("egress ended: {result:?}"),
		() = receive => {}
	}
}

/// Accept one `m=request` caller for `live` with `follow` and `stitch`, returning the
/// receiving socket and the egress task.
async fn egress(
	origin: &moq_net::origin::Producer,
	follow: Duration,
	stitch: bool,
) -> (Connection, tokio::task::JoinHandle<Result<()>>) {
	kio::clock::host_time(); // real SRT sockets
	const LATENCY: Duration = Duration::from_millis(300);
	let mut server = Server::bind("127.0.0.1:0".parse().unwrap(), Config { latency: LATENCY })
		.await
		.unwrap();
	let addr = server.local_addr();
	let caller = tokio::spawn(call(addr, "#!::r=live,m=request", LATENCY));
	let Request::Play(play) = server.accept().await.expect("an SRT request") else {
		panic!("m=request must create a play request");
	};
	let consumer = origin.consume();
	let task = tokio::spawn(async move {
		let _server = server;
		play.accept(Export {
			subscriber: &consumer,
			broadcast: moq_net::Path::from_static("live"),
			follow,
			stitch,
			wire: Wire::new(),
			passphrase: None,
		})
		.await
	});
	(caller.await.unwrap(), task)
}

/// The `version_number` of each PAT section a payload starts.
fn pat_versions(payload: &[u8]) -> Vec<u8> {
	payload
		.as_chunks::<188>()
		.0
		.iter()
		.filter(|p| (u16::from(p[1] & 0x1f) << 8 | u16::from(p[2])) == 0 && p[1] & 0x40 != 0)
		.map(|p| {
			let start = 4 + if p[3] & 0x20 != 0 { 1 + usize::from(p[4]) } else { 0 };
			let section = start + 1 + usize::from(p[start]);
			(p[section + 5] >> 1) & 0x1f
		})
		.collect()
}

/// With stitch, another identity replacing the broadcast switches the program on the same
/// SRT connection: the caller keeps receiving, now under a new PAT version.
#[tokio::test]
async fn a_stitched_replacement_keeps_the_srt_connection() {
	kio::clock::host_time(); // real sockets
	let (origin, driver) = moq_net::origin::Producer::new(moq_net::origin::Config::default());
	tokio::spawn(moq_net::clock::run(driver));
	let mut old = Identity::publish(&origin, "old.aac");
	let (mut receiver, egress) = egress(&origin, Duration::from_secs(10), true).await;

	old.write(30, 600_000_000);
	let first = kio::clock::timeout(Duration::from_secs(10), receiver.recv())
		.await
		.expect("the first payload never arrived")
		.expect("the SRT egress closed early");
	assert_eq!(pat_versions(&first.1), [0], "the old program opens the connection");

	// The replacement starts its own timeline over while the old identity stays up.
	let mut new = Identity::publish(&origin, "new.aac");
	new.write(30, 0);
	kio::clock::timeout(Duration::from_secs(10), async {
		loop {
			let (_, payload) = receiver.recv().await.expect("the SRT egress closed at the switch");
			if pat_versions(&payload).contains(&1) {
				break;
			}
		}
	})
	.await
	.expect("the switched program never arrived");

	drop((old, new, receiver));
	egress.abort();
}

/// An end that nothing replaces closes the SRT stream once the follow runs out, so a
/// finished broadcast never leaves a caller connected indefinitely.
#[tokio::test]
async fn an_unreplaced_end_closes_the_srt_stream_once_the_follow_ends() {
	kio::clock::host_time(); // real sockets
	const FOLLOW: Duration = Duration::from_secs(1);
	let (origin, driver) = moq_net::origin::Producer::new(moq_net::origin::Config::default());
	tokio::spawn(moq_net::clock::run(driver));
	let mut live = Identity::publish(&origin, "a.aac");
	let (mut receiver, egress) = egress(&origin, FOLLOW, false).await;

	live.write(5, 0);
	kio::clock::timeout(Duration::from_secs(10), receiver.recv())
		.await
		.expect("the first payload never arrived")
		.expect("the SRT egress closed early");
	let ended = kio::clock::now();
	live.finish();

	kio::clock::timeout(Duration::from_secs(10), async {
		while receiver.recv().await.is_some() {}
	})
	.await
	.expect("the SRT stream stayed open past the follow");
	assert!(ended.elapsed() >= FOLLOW, "closed after only {:?}", ended.elapsed());
	egress.await.unwrap().unwrap();
}

/// A caller hanging up while the egress follows ends it then, rather than holding the
/// task and its socket until the follow runs out.
#[tokio::test]
async fn a_caller_hanging_up_during_the_follow_ends_the_egress() {
	kio::clock::host_time(); // real sockets
	let (origin, driver) = moq_net::origin::Producer::new(moq_net::origin::Config::default());
	tokio::spawn(moq_net::clock::run(driver));
	let mut live = Identity::publish(&origin, "a.aac");
	let (mut receiver, egress) = egress(&origin, Duration::from_secs(600), false).await;

	live.write(5, 0);
	kio::clock::timeout(Duration::from_secs(10), receiver.recv())
		.await
		.expect("the first payload never arrived")
		.expect("the SRT egress closed early");
	live.finish();
	// Take everything the broadcast sent, so the egress is following when the caller goes.
	while let Ok(Some(_)) = kio::clock::timeout(Duration::from_secs(2), receiver.recv()).await {}
	drop(receiver);

	kio::clock::timeout(Duration::from_secs(10), egress)
		.await
		.expect("the egress outlived its caller")
		.unwrap()
		.unwrap();
}

/// Whether a payload carries a TS packet whose adaptation field sets
/// `discontinuity_indicator`: the muxer flags the new generation's leading clock
/// packet with it and nothing else.
fn flags_a_break(payload: &[u8]) -> bool {
	payload
		.as_chunks::<188>()
		.0
		.iter()
		.any(|packet| packet[3] & 0x20 != 0 && packet[4] > 0 && packet[5] & 0x80 != 0)
}

fn parse(s: &str) -> Option<(String, ConnectionMode)> {
	parse_stream_id(Some(s))
}

#[test]
fn standard_resource_form() {
	let (resource, mode) = parse("#!::r=live/cam0,m=publish").unwrap();
	assert_eq!(resource, "live/cam0");
	assert_eq!(mode, ConnectionMode::Publish);
}

#[test]
fn request_mode_is_egress() {
	let (resource, mode) = parse("#!::r=live/cam0,m=request").unwrap();
	assert_eq!(resource, "live/cam0");
	assert_eq!(mode, ConnectionMode::Request);
}

#[test]
fn absent_mode_defaults_to_publish() {
	// Both a bare stream id and an `r=`-only ACL ingest by default.
	assert_eq!(parse("app/key").unwrap().1, ConnectionMode::Publish);
	assert_eq!(parse("#!::r=cam0").unwrap().1, ConnectionMode::Publish);
}

#[test]
fn raw_stream_id() {
	let (resource, mode) = parse("app/key").unwrap();
	assert_eq!(resource, "app/key");
	assert_eq!(mode, ConnectionMode::Publish);
}

#[test]
fn missing_or_empty_is_rejected() {
	assert!(parse_stream_id(None).is_none());
	assert!(parse("").is_none());
	assert!(parse("#!::").is_none());
}

const PASSPHRASE: &str = "correct horse battery";

/// TSBPD holds every payload for the negotiated latency, so a short one keeps these quick.
const LATENCY: Duration = Duration::from_millis(50);

async fn loopback() -> Server {
	kio::clock::host_time(); // real SRT sockets
	Server::bind("127.0.0.1:0".parse().unwrap(), Config { latency: LATENCY })
		.await
		.unwrap()
}

/// A caller's options, encrypting with `passphrase` and advertising `key_size`.
fn encrypted(passphrase: &str, key_size: KeySize) -> SocketOptions {
	let mut caller = options(LATENCY);
	caller.encryption.key_size = key_size;
	caller.encryption.passphrase = Some(passphrase.to_string().try_into().unwrap());
	caller
}

/// Both directions a caller asks for in its stream id's `m=`.
const MODES: [&str; 2] = ["publish", "request"];

/// Dial `server` with `caller` asking for `mode` while it handshakes the request with
/// `passphrase`, handing back the listener's connection and the caller's.
async fn handshake(
	server: &mut Server,
	mode: &str,
	passphrase: Option<&str>,
	mut caller: SocketOptions,
) -> (Result<Connection>, std::io::Result<Connection>) {
	// The caller keys the direction it carries media in, as `Client` does.
	caller.encryption.direction = match mode {
		"publish" => MediaDirection::Send,
		_ => MediaDirection::Receive,
	};
	let addr = server.local_addr();
	let passphrase = passphrase.map(|text| text.parse::<Passphrase>().unwrap());
	let stream_id = format!("#!::r=encrypted,m={mode}");
	let handshakes = async {
		tokio::join!(
			async {
				match server.accept().await {
					Some(Request::Publish(publish)) => publish.handshake(passphrase.as_ref()).await.map(|p| p.socket),
					Some(Request::Play(play)) => play.handshake(passphrase.as_ref()).await.map(|p| p.socket),
					None => panic!("the listener stopped"),
				}
			},
			crate::srt::call(addr, stream_id.parse().unwrap(), caller),
		)
	};
	kio::clock::timeout(Duration::from_secs(10), handshakes)
		.await
		.expect("the SRT handshake hung")
}

/// The reason a refused caller saw.
fn refusal(caller: std::io::Result<Connection>) -> RejectReason {
	let err = match caller {
		Ok(_) => panic!("a refused SRT caller connected"),
		Err(err) => err,
	};
	assert_eq!(err.kind(), std::io::ErrorKind::ConnectionRefused, "{err}");
	match err.get_ref().and_then(|err| err.downcast_ref::<ConnectionReject>()) {
		Some(ConnectionReject::Rejected(reason)) => *reason,
		other => panic!("not a rejection: {other:?}"),
	}
}

/// Why the handshake refused a caller it was told to accept.
fn refused(accepted: Result<Connection>) -> Refused {
	match accepted {
		Ok(_) => panic!("a refused SRT caller was accepted"),
		Err(Error::Refused(refused)) => refused,
		Err(err) => panic!("not a handshake refusal: {err}"),
	}
}

/// A caller with the passphrase connects, and what it receives was decrypted with it,
/// whether it advertises its key size or leaves it to the listener as libsrt does by default.
#[tokio::test]
async fn a_passphrase_encrypts_the_connection() {
	let mut server = loopback().await;
	for key_size in [KeySize::Unspecified, KeySize::AES128, KeySize::AES256] {
		let caller = encrypted(PASSPHRASE, key_size);
		let (sender, receiver) = handshake(&mut server, "request", Some(PASSPHRASE), caller).await;
		let (mut sender, mut receiver) = (sender.unwrap(), receiver.unwrap());
		sender
			.send(kio::clock::now(), Bytes::from_static(b"plaintext"))
			.await
			.unwrap();
		let (_, payload) = kio::clock::timeout(Duration::from_secs(3), receiver.recv())
			.await
			.expect("the encrypted payload never arrived")
			.expect("the connection closed");
		assert_eq!(payload.as_ref(), b"plaintext", "key size {key_size:?}");
	}
}

/// A publish handshake with the passphrase hands back the connection with no media read: what
/// the caller sent the moment it connected is still the first payload waiting on it.
#[tokio::test]
async fn a_publish_handshake_reads_no_media() {
	let mut server = loopback().await;
	let addr = server.local_addr();
	let passphrase = PASSPHRASE.parse::<Passphrase>().unwrap();
	let mut caller = encrypted(PASSPHRASE, KeySize::Unspecified);
	caller.encryption.direction = MediaDirection::Send;
	let handshakes = async {
		tokio::join!(
			async {
				let Some(Request::Publish(publish)) = server.accept().await else {
					panic!("m=publish must create a publish request");
				};
				publish.handshake(Some(&passphrase)).await
			},
			async {
				let stream_id = "#!::r=encrypted,m=publish".parse().unwrap();
				let mut caller = crate::srt::call(addr, stream_id, caller).await.unwrap();
				for payload in [&b"first"[..], b"second"] {
					caller
						.send(kio::clock::now(), Bytes::from_static(payload))
						.await
						.unwrap();
				}
				caller
			},
		)
	};
	let (published, _caller) = kio::clock::timeout(Duration::from_secs(10), handshakes)
		.await
		.expect("the SRT handshake hung");
	let mut published = published.expect("the handshake refused the passphrase");
	let (_, payload) = kio::clock::timeout(Duration::from_secs(3), published.socket.recv())
		.await
		.expect("the payload never arrived")
		.expect("the connection closed");
	assert_eq!(payload.as_ref(), b"first");
}

/// A caller without the passphrase is refused in the handshake, in either direction.
#[tokio::test]
async fn a_caller_without_the_passphrase_is_refused() {
	let mut server = loopback().await;
	for mode in MODES {
		let (accepted, caller) = handshake(&mut server, mode, Some(PASSPHRASE), options(LATENCY)).await;
		assert_eq!(refused(accepted), Refused::Unencrypted, "m={mode}");
		assert_eq!(refusal(caller), RejectReason::Core(CoreRejectReason::Unsecure));
	}
}

/// A caller with another passphrase is refused in the handshake, in either direction.
#[tokio::test]
async fn a_wrong_passphrase_is_refused() {
	let mut server = loopback().await;
	for mode in MODES {
		let caller = encrypted("the wrong passphrase", KeySize::Unspecified);
		let (accepted, caller) = handshake(&mut server, mode, Some(PASSPHRASE), caller).await;
		assert_eq!(refused(accepted), Refused::Passphrase, "m={mode}");
		assert_eq!(refusal(caller), RejectReason::Core(CoreRejectReason::BadSecret));
	}
}

/// A caller that sends keys to a listener accepting it without a passphrase is refused, as
/// libsrt refuses it, and the listener keeps serving the next caller. srt-protocol panicked
/// here, taking every connection on the listener down, including for a caller advertising
/// no key size (libsrt without `pbkeylen`).
#[tokio::test]
async fn an_encrypted_caller_is_refused_and_the_listener_keeps_serving() {
	let mut server = loopback().await;
	for key_size in [KeySize::Unspecified, KeySize::AES128] {
		let caller = encrypted(PASSPHRASE, key_size);
		let (accepted, caller) = handshake(&mut server, "request", None, caller).await;
		assert_eq!(refused(accepted), Refused::Encrypted, "key size {key_size:?}");
		assert_eq!(refusal(caller), RejectReason::Core(CoreRejectReason::Unsecure));
	}

	let (accepted, caller) = handshake(&mut server, "request", None, options(LATENCY)).await;
	accepted.expect("the listener stopped serving");
	caller.expect("a plaintext caller connects");
}

/// A caller asking for a feature the listener lacks, in a handshake extension srt-protocol
/// panicked parsing, is refused with libsrt's reason before access control, and the listener
/// keeps serving the next caller.
#[tokio::test]
async fn an_unsupported_extension_is_refused_and_the_listener_keeps_serving() {
	use kodecs_srt::caller::{ConclusionStep, Connect, InductionStep};
	use kodecs_srt::packet::Packet;
	use kodecs_srt::settings::ConnInitSettings;

	/// Send `datagram` to `to` and parse the listener's answer.
	async fn exchange(socket: &tokio::net::UdpSocket, to: SocketAddr, datagram: &[u8]) -> Packet {
		socket.send_to(datagram, to).await.unwrap();
		let mut buffer = vec![0; 1500];
		let (size, _) = kio::clock::timeout(Duration::from_secs(3), socket.recv_from(&mut buffer))
			.await
			.expect("the listener never answered")
			.unwrap();
		Packet::parse(&mut &buffer[..size], false).unwrap()
	}

	let mut server = loopback().await;
	let addr = server.local_addr();
	let now = kodecs_srt::Instant::ZERO;
	// Each extension block as libsrt sends it: the `file` congestion controller (type 6, one
	// little-endian word), a packet filter (7), and a group (8).
	let cases: [(u16, &[u8; 4], CoreRejectReason); 3] = [
		(6, b"elif", CoreRejectReason::Congestion),
		(7, b"cef\0", CoreRejectReason::Filter),
		(8, &[0; 4], CoreRejectReason::Group),
	];
	for (extension, body, expected) in cases {
		// The listener remembers two callers per address for minutes after they end.
		let socket = tokio::net::UdpSocket::bind("127.0.0.1:0").await.unwrap();
		let settings = ConnInitSettings::try_from(options(LATENCY)).unwrap();
		let stream_id = "#!::r=feature,m=publish".parse().unwrap();
		let connect = Connect::new(
			addr,
			socket.local_addr().unwrap().ip(),
			settings,
			Some(stream_id),
			&mut rand::rng(),
		);
		let (connect, (induction, _)) = connect.start();
		let mut datagram = Vec::new();
		induction.serialize(&mut datagram);
		let answer = exchange(&socket, addr, &datagram).await;
		let InductionStep::Concluding(connect, (conclusion, _)) = connect.handle_packet(Ok((answer, addr)), now) else {
			panic!("the caller sent no conclusion");
		};
		datagram.clear();
		conclusion.serialize(&mut datagram);
		datagram.extend_from_slice(&extension.to_be_bytes());
		datagram.extend_from_slice(&1u16.to_be_bytes()); // one word
		datagram.extend_from_slice(body);
		let answer = exchange(&socket, addr, &datagram).await;
		match connect.handle_packet(Ok((answer, addr)), now) {
			ConclusionStep::Rejected(ConnectionReject::Rejected(reason)) => {
				assert_eq!(reason, RejectReason::Core(expected), "extension {extension}")
			}
			other => panic!("extension {extension} was not refused: {other:?}"),
		}
	}

	let (accepted, caller) = handshake(&mut server, "publish", None, options(LATENCY)).await;
	accepted.expect("the listener stopped serving");
	caller.expect("a plain caller connects");
}

#[tokio::test]
async fn accept_libsrt() {
	use crate::libsrt::{cases, receive, sender};
	let mut server = loopback().await;
	for (options, local, rejection) in cases("passphrase=shared-secret&pbkeylen=32") {
		let mut peer = sender(server.local_addr(), "caller", options).await;
		let Some(Request::Publish(publish)) = kio::clock::timeout(Duration::from_secs(5), server.accept())
			.await
			.unwrap()
		else {
			panic!("expected a publish")
		};
		let result = publish.handshake(local.as_ref()).await.map(|p| p.socket);
		if let Some(reason) = rejection {
			assert_eq!(refused(result), reason);
			assert!(!peer.wait().await.unwrap().success());
		} else {
			receive(result.unwrap()).await;
			peer.kill().await.unwrap();
		}
	}
}
