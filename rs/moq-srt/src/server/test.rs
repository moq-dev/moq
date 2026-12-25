use super::*;
use crate::Error;
use crate::srt::{SHARED_PAYLOAD, SRT_PAYLOAD};
use bytes::Bytes;
use kio::clock::sim;
use kodecs_srt::{Dial, KeySize, Reason};
use std::time::Duration;

#[cfg(all(
	target_os = "linux",
	any(
		target_arch = "x86_64",
		target_arch = "aarch64",
		target_arch = "riscv64",
		target_arch = "loongarch64",
		target_arch = "powerpc64"
	)
))]
mod uring;

/// Dial `addr` with `stream_id` as the gateway's own client does.
async fn call(addr: SocketAddr, stream_id: &str, latency: Duration) -> Connection {
	try_call(dial(addr, Some(stream_id), None), latency).await.unwrap()
}

/// Make the call `dial` describes over real sockets, which may be refused.
async fn try_call(dial: Dial, latency: Duration) -> std::io::Result<Connection> {
	crate::srt::call(&crate::srt::Network::Host, dial, options(latency).unwrap()).await
}

/// A call to `remote`.
fn dial(remote: SocketAddr, stream_id: Option<&str>, encryption: Option<kodecs_srt::Encryption>) -> Dial {
	Dial {
		remote,
		local: None,
		stream_id: stream_id.map(|id| id.parse().unwrap()),
		encryption,
	}
}

/// kodecs-srt's default sender buffer holds libsrt's 8192 packets, which a large keyframe
/// needs (see the burst test below).
#[test]
fn the_sender_buffer_holds_libsrts_window() {
	const FULL_PAYLOAD: usize = 1456; // of libsrt's 1500-byte MSS
	let options = options(DEFAULT_LATENCY).unwrap();
	assert_eq!(options.clone().with_buffer(8192 * FULL_PAYLOAD), Ok(options));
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

	let stream_id = format!("#!::m=publish,jwt={SECRET}");
	let result = kio::clock::timeout(
		Duration::from_secs(10),
		try_call(dial(addr, Some(&stream_id), None), DEFAULT_LATENCY),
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
			..Config::default()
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
	let mut server = Server::bind(
		"127.0.0.1:0".parse().unwrap(),
		Config {
			latency: LATENCY,
			..Config::default()
		},
	)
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

/// A fired stop ends a live publish cleanly without the linger: its catalog finishes where it
/// got to, and the ingest returns at once while the caller is still connected.
#[tokio::test]
async fn a_stop_finishes_the_ingest_without_lingering() {
	kio::clock::host_time(); // real SRT sockets
	const LATENCY: Duration = Duration::from_millis(300);
	const CLIP: &[u8] = include_bytes!("../../../moq-mux/src/container/ts/test_data/scte35/bbb5s.ts");
	let mut server = Server::bind(
		"127.0.0.1:0".parse().unwrap(),
		Config {
			latency: LATENCY,
			..Config::default()
		},
	)
	.await
	.unwrap();
	let caller = tokio::spawn(call(server.local_addr(), "#!::r=live,m=publish", LATENCY));
	let Some(Request::Publish(publish)) = server.accept().await else {
		panic!("m=publish must create a publish request");
	};
	let (origin, driver) = origin::Producer::new(origin::Config::default());
	tokio::spawn(moq_net::clock::run(driver));
	let consumer = origin.consume();
	let mut import = Import::new(&origin, moq_net::Path::from_static("live"));
	import.ingest.linger = Duration::from_secs(3600);
	let stop = import.ingest.stop.clone();
	let mut ingest = std::pin::pin!(publish.accept(import));

	let listed = async {
		let mut sender = caller.await.unwrap();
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
		let mut catalog = broadcast
			.track(hang::Catalog::DEFAULT_NAME)
			.unwrap()
			.subscribe(None)
			.await
			.unwrap();
		assert!(catalog.recv_group().await.unwrap().is_some(), "a catalog");
		(sender, catalog)
	};
	let (sender, mut catalog) = tokio::select! {
		result = &mut ingest => panic!("the ingest ended: {result:?}"),
		listed = kio::clock::timeout(Duration::from_secs(10), listed) => listed.expect("no catalog"),
	};

	stop.stop();
	kio::clock::timeout(Duration::from_secs(10), ingest)
		.await
		.expect("the stop waited through the linger")
		.unwrap();
	while catalog.recv_group().await.expect("finished cleanly").is_some() {}
	drop(sender);
}

/// A report counting `packets` packets of `payload` SRT payload bytes each, the way
/// kodecs-srt does: IPv4, UDP, and SRT headers included.
fn report(packets: u64, payload: u64) -> SocketStatistics {
	let mut stats = SocketStatistics::default();
	stats.tx_all_packets = packets;
	stats.tx_all_bytes = packets * (payload + 44);
	stats.rx_all_packets = 2 * packets;
	stats.rx_all_bytes = 2 * packets * (payload + 44);
	stats
}

/// The link health of a connection no test here reads the log of.
fn health(media: MediaDirection) -> Health {
	let peer = "127.0.0.1:9000".parse().unwrap();
	Health::new(peer, moq_net::Path::from_static("live"), media, DEFAULT_LATENCY)
}

/// Each report replaces the last, a count short of its own headers never underflows, and the
/// final report stays after the stream ends.
#[tokio::test]
async fn wire_counts_srt_packets_without_ip_and_udp() {
	let wire = Wire::new();
	let mut short = SocketStatistics::default();
	short.tx_all_bytes = 10;
	short.tx_all_packets = 1;
	record(
		futures::stream::iter([report(2, 1316), short]),
		wire.clone(),
		health(MediaDirection::Send),
		None,
	)
	.await;
	assert_eq!((wire.sent_bytes(), wire.received_bytes()), (0, 0));

	let mut last = report(3, 1316);
	last.tx_retransmit_data = 1;
	last.tx_retransmit_bytes = 1316 + 44;
	record(
		futures::stream::iter([report(2, 1316), last]),
		wire.clone(),
		health(MediaDirection::Send),
		None,
	)
	.await;
	// 16 bytes of SRT header per packet, and nothing of IP or UDP.
	assert_eq!(wire.sent_bytes(), 3 * (1316 + 16));
	assert_eq!(wire.received_bytes(), 6 * (1316 + 16));
	assert_eq!(wire.lost_bytes(), 1316 + 16);
}

/// A serve that ends before its connection's last report still returns only once that report
/// is on the wire counters, so an embedder dropping its stats guard right after counts it.
#[tokio::test]
async fn settled_waits_for_the_last_report() {
	let (reporter, statistics) = watch::channel(SocketStatistics::default());
	let wire = Wire::new();
	// The connection reports after the serve has already ended, then closes.
	tokio::spawn(async move {
		tokio::task::yield_now().await;
		reporter.send_replace(report(3, 1316));
	});
	assert_eq!(
		settled(statistics, wire.clone(), health(MediaDirection::Send), None, async {
			7
		})
		.await,
		7
	);
	assert_eq!(wire.sent_bytes(), 3 * (1316 + 16));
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
			..Config::default()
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
		tokio::spawn(record(
			reports(sender.statistics()),
			sent.clone(),
			health(MediaDirection::Send),
			None,
		)),
		tokio::spawn(record(
			reports(receiver.statistics()),
			received.clone(),
			health(MediaDirection::Receive),
			None,
		)),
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

/// One muxer frame of `payload` bytes at `micros` of media time.
fn frame(micros: u64, payload: &[u8]) -> Frame {
	Frame::new(
		moq_net::Timestamp::from_micros(micros).unwrap(),
		Bytes::copy_from_slice(payload),
	)
}

/// At 25 ppm slow, twelve hours of release time cover 1.08 s less PCR time.
/// A timestamp that far behind would already have expired at the sender.
#[test]
fn passthrough_stamps_the_release_even_when_pcr_drifts() {
	let mut egress = Egress::new(true, SRT_PAYLOAD);
	let start = Instant::ZERO;
	egress.push(&frame(0, &[1; SRT_PAYLOAD]), 0, start);
	let released = start.saturating_add(Duration::from_secs(43_200));
	let chunks = egress.push(&frame(43_198_920_000, &[2; SRT_PAYLOAD]), 0, released);
	assert_eq!(chunks[0].0, released);
}

/// The sender's too-late drop window at 500 ms latency: 125% of it, floored at a
/// second (kodecs-srt's `SendBuffer`). [`a_send_past_the_drop_window_expires`] checks it.
const SENDER_DROP_WINDOW: Duration = Duration::from_secs(1);

/// Push one run per second of a clock `ppm` slow of the wall clock for `hours`, and
/// return the most any run was stamped behind its send.
fn slow_clock_lag(ppm: u64, hours: u64) -> Duration {
	let start = Instant::ZERO;
	let mut egress = Egress::new(false, SRT_PAYLOAD);
	let mut worst = Duration::ZERO;
	for second in 0..hours * 3_600 {
		let now = start.saturating_add(Duration::from_secs(second));
		let micros = second * 1_000_000 - second * ppm;
		let chunks = egress.push(&frame(micros, &[1; 188]), 0, now);
		worst = worst.max(now.saturating_duration_since(chunks[0].0));
	}
	worst
}

/// At 25 ppm slow, a fixed anchor stamps the run twelve hours in 1.08 s in the past,
/// past the sender's drop window. Following the drift keeps every run within a step.
#[test]
fn semantic_stamps_follow_a_slow_publisher_clock() {
	let worst = slow_clock_lag(25, 12);
	assert!(worst < Duration::from_millis(1), "stamped {worst:?} behind the send");
}

/// Following the drift moves the whole anchor, so a reordered run keeps its distance
/// from the edge across a shift.
#[test]
fn following_keeps_reorder_spacing() {
	const STEP: u64 = 40;
	let start = Instant::ZERO.saturating_add(Duration::from_secs(1));
	let mut egress = Egress::new(false, SRT_PAYLOAD);
	egress.push(&frame(0, &[1; 188]), 0, start);

	// Every run arrives 5 ms late. The first window opened on the anchoring run, so the
	// second is the one that takes the 5 ms.
	let last = 3 * DRIFT_WINDOW.as_millis() as u64;
	let mut now = start;
	let mut edge = start;
	for ms in (STEP..=last).step_by(STEP as usize) {
		now = start.saturating_add(Duration::from_millis(ms + 5));
		edge = egress.push(&frame(ms * 1_000, &[1; 188]), 0, now)[0].0;
	}
	assert_eq!(edge, now, "the shift took the 5 ms");

	let reorder = egress.push(
		&frame((last - STEP) * 1_000, &[2; 188]),
		0,
		now.saturating_add(Duration::from_millis(10)),
	);
	assert_eq!(
		reorder[0].0,
		now.saturating_sub(Duration::from_millis(STEP)),
		"the reorder stays a step behind the edge"
	);
}

/// A stall shorter than the window lands its backlog late, but punctual runs resume
/// within the window, so the stamps keep their media instants.
#[test]
fn a_stall_does_not_move_the_stamps() {
	let start = Instant::ZERO.saturating_add(Duration::from_secs(1));
	let mut egress = Egress::new(false, SRT_PAYLOAD);
	egress.push(&frame(0, &[1; 188]), 0, start);

	let resumed = start.saturating_add(Duration::from_secs(2));
	for ms in (40..2_000u64).step_by(40) {
		let backlog = egress.push(&frame(ms * 1_000, &[1; 188]), 0, resumed);
		assert_eq!(
			backlog[0].0,
			start.saturating_add(Duration::from_millis(ms)),
			"backlog run {ms} ms keeps its media instant"
		);
	}
	for ms in (2_000..=12_000u64).step_by(40) {
		let now = start.saturating_add(Duration::from_millis(ms));
		assert_eq!(egress.push(&frame(ms * 1_000, &[1; 188]), 0, now)[0].0, now);
	}
}

/// Publish `length` of one-second frames from a media clock 25 ppm slow of the wall clock
/// (the most the export's release clock follows is 30) through the real semantic export,
/// on a paused clock. Returns how far a fixed zero-lead anchor and the egress each stamped
/// a run behind its send.
///
/// The release clock steers onto the source's arrivals, the wall clock, while the runs
/// carry the source's media clock, so a fixed anchor falls behind ever faster until the clock
/// settles: 8 ms at 40 minutes, 18 ms at an hour, 66 ms at two, then about 30 ms every quarter
/// hour. Twelve hours carry it past [`SENDER_DROP_WINDOW`] (asserted once by hand: minutes in
/// a debug build, too slow for every run).
async fn slow_export_lag(length: Duration) -> (Duration, Duration) {
	const PPM: u64 = 25;
	const FRAME: u64 = 1_000;
	let (origin, driver) = origin::Producer::new(origin::Config::default());
	tokio::spawn(moq_net::clock::run(driver));
	let mut source = Identity::publish(&origin, "audio");
	let consumer = origin.consume();
	let options = crate::ts::Options {
		latency: DEFAULT_LATENCY,
		..Default::default()
	};

	let start = kio::clock::now();
	let publish = tokio::spawn(async move {
		for i in 0..length.as_millis() as u64 / FRAME {
			kio::clock::sleep_until(start.saturating_add(Duration::from_millis(i * FRAME))).await;
			let micros = i * FRAME * 1_000 - i * FRAME * PPM / 1_000;
			source
				.audio
				.write(
					Frame::new(
						moq_net::Timestamp::from_micros(micros).unwrap(),
						Bytes::from_iter((0..180u16).map(|b| (b ^ i as u16) as u8)),
					)
					.with_keyframe(i % 10 == 0),
				)
				.unwrap();
			if i % 10 == 9 {
				source.audio.cut(None).unwrap();
			}
		}
		source.finish();
	});

	let mut subscriber = crate::ts::Subscriber::new(&consumer, "live", options)
		.await
		.unwrap()
		.expect("the broadcast is served");
	let mut fixed = moq_mux::Pacer::default();
	let mut egress = Egress::new(false, SRT_PAYLOAD);
	let (mut fixed_lag, mut followed_lag) = (Duration::ZERO, Duration::ZERO);
	while let Some(run) = subscriber.next().await.unwrap() {
		let now = kio::clock::now();
		fixed_lag = fixed_lag.max(now.saturating_duration_since(fixed.pace(run.timestamp, now)));
		let stamped = egress.push(&run, subscriber.discontinuity(), now)[0].0;
		followed_lag = followed_lag.max(now.saturating_duration_since(stamped));
	}
	publish.await.unwrap();
	(fixed_lag, followed_lag)
}

/// Forty minutes of a slow publisher through the semantic export: a fixed anchor is already
/// several times the egress's bound behind and growing, while the egress keeps within a step.
/// The paused clock replays the same lag every run, so a longer one only costs CPU.
#[tokio::test(start_paused = true)]
async fn semantic_export_follows_a_slow_publisher_clock() {
	let (fixed, followed) = slow_export_lag(Duration::from_secs(40 * 60)).await;
	assert!(
		fixed > Duration::from_millis(6),
		"a fixed anchor fell only {fixed:?} behind"
	);
	assert!(
		followed < Duration::from_millis(2),
		"stamped {followed:?} behind the send"
	);
}

/// Over a real connection at the default latency, kodecs-srt's sender expires a
/// payload stamped past [`SENDER_DROP_WINDOW`] before sending it, and delivers one
/// stamped at its send.
#[tokio::test]
async fn a_send_past_the_drop_window_expires() {
	const EXPIRED: u64 = 32;
	kio::clock::host_time(); // real SRT sockets
	let mut server = Server::bind("127.0.0.1:0".parse().unwrap(), Config::default())
		.await
		.unwrap();
	let caller = tokio::spawn(call(server.local_addr(), "#!::r=live,m=request", DEFAULT_LATENCY));
	let Some(Request::Play(play)) = server.accept().await else {
		panic!("expected a play request");
	};
	let socket = play.0.accept(None, MediaDirection::Send).await.unwrap();
	let mut receiver = caller.await.unwrap();
	let mut stats = socket.statistics();
	let (sender, _closed) = socket.into_egress();

	// The 1.08 s twelve hours of 25 ppm leave a fixed anchor behind. Several, since the
	// sender may probe with the first before it checks for expiry.
	// SRT stamps count from the socket's start, so let it get further ago than the lag.
	kio::clock::sleep(Duration::from_millis(1_200)).await;
	let expired = Instant::now().saturating_sub(SENDER_DROP_WINDOW + Duration::from_millis(80));
	for _ in 0..EXPIRED {
		sender
			.send((expired, Bytes::from_static(&[1; SRT_PAYLOAD])))
			.await
			.unwrap();
	}
	kio::clock::timeout(Duration::from_secs(5), async {
		while stats.borrow_and_update().tx_dropped_data == 0 {
			stats.changed().await.expect("connection closed before a drop");
		}
	})
	.await
	.expect("the sender kept a payload past its drop window");

	sender
		.send((Instant::now(), Bytes::from_static(&[2; SRT_PAYLOAD])))
		.await
		.unwrap();
	let (_, payload) = kio::clock::timeout(Duration::from_secs(5), receiver.recv())
		.await
		.expect("the punctual payload never arrived")
		.expect("the connection closed");
	assert_eq!(payload, Bytes::from_static(&[2; SRT_PAYLOAD]));
	assert!(stats.borrow().tx_dropped_data <= EXPIRED);
}

/// A reordered (B-frame) timestamp arrives on the same generation, so it must be
/// clamped to the first packet rather than re-anchored: treating every backwards
/// step as a rewind would drag the whole stream onto the reorder's instant.
#[test]
fn a_reorder_is_not_a_rewind() {
	let start = Instant::ZERO.saturating_add(Duration::from_secs(1));
	let mut egress = Egress::new(false, SRT_PAYLOAD);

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
	let mut egress = Egress::new(false, SRT_PAYLOAD);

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
	let mut egress = Egress::new(false, SRT_PAYLOAD);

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
	let mut egress = Egress::new(false, SRT_PAYLOAD);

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

/// Check the origins handed to SRT on a paused clock. A stalled muxer can flag a
/// skipped PCR interval with the same bit as a publisher marker, even while the
/// old generation is still playing.
#[tokio::test(start_paused = true)]
async fn a_publisher_marker_keeps_an_srt_receiver_playing() {
	const LATENCY: Duration = Duration::from_millis(300);
	const OFFSET: u64 = 600_000_000; // Ten minutes into the program.

	let (origin, driver) = origin::Producer::new(origin::Config::default());
	tokio::spawn(moq_net::clock::run(driver));
	let mut source = Identity::publish(&origin, "audio");
	let consumer = origin.consume();
	let export = Export::new(&consumer, moq_net::Path::from_static("live"));
	let (tx, mut rx) = tokio::sync::mpsc::channel(1);
	let delivery = forward(
		export,
		Join::Any,
		LATENCY,
		SRT_PAYLOAD,
		Credit::default(),
		tx,
		std::future::pending(),
	);

	let receive = async {
		source.write(30, OFFSET);
		let (first, payload) = rx.recv().await.unwrap();
		assert!(!flags_a_break(&payload));
		let mut previous = first;
		// Drain on schedule until the first payload would have played out.
		while previous < first.saturating_add(LATENCY) {
			let (at, payload) = rx.recv().await.unwrap();
			assert!(!flags_a_break(&payload));
			previous = at;
		}

		source.audio.discontinuity().unwrap();
		source.write(5, OFFSET + 3_000_000);
		loop {
			let (at, payload) = rx.recv().await.unwrap();
			if flags_a_break(&payload) {
				assert_eq!(at, Instant::now(), "the marker must re-anchor at mux time");
				assert!(
					at > first.saturating_add(LATENCY),
					"the first payload must have played out"
				);
				assert!(at > previous, "the new generation must start after the old tail");
				break;
			}
			previous = at;
		}
	};
	tokio::select! {
		result = delivery => panic!("egress ended before the marker: {result:?}"),
		result = kio::clock::timeout(Duration::from_secs(10), receive) => result.expect("marker never arrived"),
	}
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

	/// Publish a frame every 100ms from `offset` microseconds until `receiver` gets a payload,
	/// returning when it was sent, the payload, and the next frame's offset. A listener play
	/// joins only once it sees new groups arrive.
	async fn play(&mut self, receiver: &mut Connection, mut offset: u64) -> (Instant, Bytes, u64) {
		let publish = async {
			loop {
				self.write(1, offset);
				offset += 100_000;
				kio::clock::sleep(Duration::from_millis(100)).await;
			}
		};
		let received = tokio::select! {
			() = publish => unreachable!(),
			received = kio::clock::timeout(Duration::from_secs(10), receiver.recv()) => received,
		};
		let (sent, payload) = received
			.expect("the first payload never arrived")
			.expect("the SRT egress closed early");
		(sent, payload, offset)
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
		assert_eq!(receiver.negotiated().latency(), REQUESTED);
		let start = kio::clock::now();
		// The SRT timestamp excludes the receiver's own TSBPD wait.
		let (sent, ..) = source.play(&mut receiver, 0).await;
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
#[expect(deprecated, reason = "exercise the 0.22 compatibility field")]
async fn egress(
	origin: &moq_net::origin::Producer,
	follow: Duration,
	stitch: bool,
) -> (Connection, tokio::task::JoinHandle<Result<()>>) {
	kio::clock::host_time(); // real SRT sockets
	const LATENCY: Duration = Duration::from_millis(300);
	let mut server = Server::bind(
		"127.0.0.1:0".parse().unwrap(),
		Config {
			latency: LATENCY,
			..Config::default()
		},
	)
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
			passthrough: false,
			wire: Wire::new(),
			passphrase: None,
			encryption: None,
			rate: None,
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

	let (_, first, _) = old.play(&mut receiver, 600_000_000).await;
	assert_eq!(pat_versions(&first), [0], "the old program opens the connection");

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

	live.play(&mut receiver, 0).await;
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

	live.play(&mut receiver, 0).await;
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
/// `discontinuity_indicator`.
fn flags_a_break(payload: &[u8]) -> bool {
	payload
		.as_chunks::<188>()
		.0
		.iter()
		.any(|packet| packet[3] & 0x20 != 0 && packet[4] > 0 && packet[5] & 0x80 != 0)
}

fn parse(s: &str) -> Option<(String, ConnectionMode)> {
	parse_stream_id(Some(s), None)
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
	assert!(parse_stream_id(None, None).is_none());
	assert!(parse("").is_none());
	assert!(parse("#!::").is_none());
}

const PASSPHRASE: &str = "correct horse battery";

/// TSBPD holds every payload for the negotiated latency, so a short one keeps these quick.
const LATENCY: Duration = Duration::from_millis(50);

async fn loopback() -> Server {
	kio::clock::host_time(); // real SRT sockets
	Server::bind(
		"127.0.0.1:0".parse().unwrap(),
		Config {
			latency: LATENCY,
			..Config::default()
		},
	)
	.await
	.unwrap()
}

/// A caller's encryption with `passphrase`, advertising `key_size`.
fn encrypted(passphrase: &str, key_size: KeySize) -> kodecs_srt::Encryption {
	kodecs_srt::Encryption {
		direction: MediaDirection::Receive,
		key_size,
		passphrase: passphrase.to_string().try_into().unwrap(),
	}
}

/// Both directions a caller asks for in its stream id's `m=`.
const MODES: [&str; 2] = ["publish", "request"];

/// Dial `server` with `caller` asking for `mode` while it handshakes the request with
/// `passphrase`, handing back the listener's connection and the caller's.
async fn handshake(
	server: &mut Server,
	mode: &str,
	passphrase: Option<&str>,
	caller: impl Into<Option<kodecs_srt::Encryption>>,
) -> (Result<Connection>, std::io::Result<Connection>) {
	let encryption = passphrase.map(|text| Encryption::new(text.parse::<Passphrase>().unwrap()));
	handshake_with(server, mode, encryption.as_ref(), caller).await
}

/// [`handshake`] with the listener's whole `encryption`, key size included.
async fn handshake_with(
	server: &mut Server,
	mode: &str,
	encryption: Option<&Encryption>,
	caller: impl Into<Option<kodecs_srt::Encryption>>,
) -> (Result<Connection>, std::io::Result<Connection>) {
	// The caller keys the direction it carries media in, as `Client` does.
	let caller = caller.into().map(|caller| kodecs_srt::Encryption {
		direction: match mode {
			"publish" => MediaDirection::Send,
			_ => MediaDirection::Receive,
		},
		..caller
	});
	let addr = server.local_addr();
	let stream_id = format!("#!::r=encrypted,m={mode}");
	let handshakes = async {
		tokio::join!(
			async {
				match server.accept().await {
					Some(Request::Publish(publish)) => publish.handshake_encryption(encryption).await.map(|p| p.socket),
					Some(Request::Play(play)) => play.handshake_encryption(encryption).await.map(|p| p.socket),
					None => panic!("the listener stopped"),
				}
			},
			try_call(dial(addr, Some(&stream_id), caller), LATENCY),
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
	match err.get_ref().and_then(|err| err.downcast_ref::<Reason>()) {
		Some(Reason::Refused(reason)) => *reason,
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
	caller.direction = MediaDirection::Send;
	let handshakes = async {
		tokio::join!(
			async {
				let Some(Request::Publish(publish)) = server.accept().await else {
					panic!("m=publish must create a publish request");
				};
				publish
					.handshake_encryption(Some(&Encryption::new(passphrase.clone())))
					.await
			},
			async {
				let dial = dial(addr, Some("#!::r=encrypted,m=publish"), Some(caller));
				let mut caller = try_call(dial, LATENCY).await.unwrap();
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
		let (accepted, caller) = handshake(&mut server, mode, Some(PASSPHRASE), None).await;
		assert_eq!(refused(accepted), Refused::Unencrypted, "m={mode}");
		assert_eq!(refusal(caller), RejectReason::Core(CoreRejectReason::Unsecure));
	}
}

#[tokio::test]
async fn published_serve_encryption_error_aborts_the_socket() {
	let mut server = loopback().await;
	let addr = server.local_addr();
	let (published, mut caller) = tokio::join!(
		async {
			let Some(Request::Publish(publish)) = server.accept().await else {
				panic!("m=publish must create a publish request");
			};
			publish.handshake_encryption(None).await
		},
		call(addr, "#!::r=live,m=publish", LATENCY),
	);
	let published = published.unwrap();
	let (origin, _driver) = origin::Producer::new(origin::Config::default());
	let mut import = Import::new(&origin, moq_net::Path::from_static("live"));
	import.encryption = Some(Encryption::new(PASSPHRASE.parse().unwrap()));
	assert!(matches!(published.serve(import).await, Err(Error::EncryptionOnServe)));
	assert!(
		kio::clock::timeout(Duration::from_secs(3), caller.recv())
			.await
			.expect("the aborted publish socket stayed open")
			.is_none()
	);
}

#[tokio::test]
async fn played_serve_encryption_error_aborts_the_socket() {
	let mut server = loopback().await;
	let addr = server.local_addr();
	let (played, mut caller) = tokio::join!(
		async {
			let Some(Request::Play(play)) = server.accept().await else {
				panic!("m=request must create a play request");
			};
			play.handshake_encryption(None).await
		},
		call(addr, "#!::r=live,m=request", LATENCY),
	);
	let played = played.unwrap();
	let (origin, _driver) = origin::Producer::new(origin::Config::default());
	let consumer = origin.consume();
	let mut export = Export::new(&consumer, moq_net::Path::from_static("live"));
	export.encryption = Some(Encryption::new(PASSPHRASE.parse().unwrap()));
	assert!(matches!(played.serve(export).await, Err(Error::EncryptionOnServe)));
	assert!(
		kio::clock::timeout(Duration::from_secs(3), caller.recv())
			.await
			.expect("the aborted play socket stayed open")
			.is_none()
	);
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

	let (accepted, caller) = handshake(&mut server, "request", None, None).await;
	accepted.expect("the listener stopped serving");
	caller.expect("a plaintext caller connects");
}

/// A listener's key size is the shortest it accepts, in either direction: a caller with a
/// shorter key is refused in the handshake, and one with that key or a longer one connects.
#[tokio::test]
async fn a_listener_enforces_its_minimum_key_size() {
	use crate::KeySize::*;
	let mut server = loopback().await;
	for (minimum, accepted) in [
		(Aes128, &[KeySize::AES128, KeySize::AES192, KeySize::AES256][..]),
		(Aes192, &[KeySize::AES192, KeySize::AES256]),
		(Aes256, &[KeySize::AES256]),
	] {
		let mut encryption = Encryption::new(PASSPHRASE.parse().unwrap());
		encryption.key_size = minimum;
		for key_size in [KeySize::AES128, KeySize::AES192, KeySize::AES256] {
			for mode in MODES {
				let case = format!("{key_size:?} calling a {minimum:?} listener, m={mode}");
				let caller = encrypted(PASSPHRASE, key_size);
				let (listener, caller) = handshake_with(&mut server, mode, Some(&encryption), caller).await;
				if accepted.contains(&key_size) {
					assert!(listener.is_ok() && caller.is_ok(), "{case}");
				} else {
					assert_eq!(refused(listener), Refused::Unencrypted, "{case}");
					assert_eq!(
						refusal(caller),
						RejectReason::Core(CoreRejectReason::Unsecure),
						"{case}"
					);
				}
			}
		}
	}
}

/// The key size of an [`Import`] or [`Export`] is enforced by `accept`, before any session runs.
#[tokio::test]
async fn accept_enforces_the_minimum_key_size() {
	let mut server = loopback().await;
	let addr = server.local_addr();
	let (origin, _driver) = origin::Producer::new(origin::Config::default());
	let consumer = origin.consume();
	let mut encryption = Encryption::new(PASSPHRASE.parse().unwrap());
	encryption.key_size = crate::KeySize::Aes256;

	for (mode, direction) in MODES.into_iter().zip([MediaDirection::Send, MediaDirection::Receive]) {
		let mut caller = encrypted(PASSPHRASE, KeySize::AES192);
		caller.direction = direction;
		let stream_id = format!("#!::r=live,m={mode}");
		let accept = async {
			match server.accept().await.expect("a request") {
				Request::Publish(publish) => {
					let mut import = Import::new(&origin, moq_net::Path::from_static("live"));
					import.encryption = Some(encryption.clone());
					publish.accept(import).await
				}
				Request::Play(play) => {
					let mut export = Export::new(&consumer, moq_net::Path::from_static("live"));
					export.encryption = Some(encryption.clone());
					play.accept(export).await
				}
			}
		};
		let call = try_call(dial(addr, Some(&stream_id), Some(caller)), LATENCY);
		let (accepted, caller) = kio::clock::timeout(Duration::from_secs(10), async { tokio::join!(accept, call) })
			.await
			.expect("a refused caller was served");
		assert!(
			matches!(accepted, Err(Error::Refused(Refused::Unencrypted))),
			"m={mode}: {accepted:?}"
		);
		assert_eq!(refusal(caller), RejectReason::Core(CoreRejectReason::Unsecure));
	}
}

/// A caller asking for a feature the listener lacks, in a handshake extension srt-protocol
/// panicked parsing, is refused with libsrt's reason before access control, and the listener
/// keeps serving the next caller.
#[tokio::test]
async fn an_unsupported_extension_is_refused_and_the_listener_keeps_serving() {
	/// Send the `caller`'s next datagram, with `extension` added, and hand it the listener's answer.
	async fn exchange(socket: &tokio::net::UdpSocket, caller: &mut kodecs_srt::Connection, extension: &[u8]) {
		let now = kodecs_srt::Instant::ZERO;
		let mut datagram = Vec::new();
		let transmit = caller
			.poll_transmit(now, 0, 1, &mut datagram)
			.expect("a handshake packet");
		datagram.extend_from_slice(extension);
		socket.send_to(&datagram, transmit.remote).await.unwrap();
		let mut buffer = vec![0; 1500];
		let (size, from) = kio::clock::timeout(Duration::from_secs(3), socket.recv_from(&mut buffer))
			.await
			.expect("the listener never answered")
			.unwrap();
		caller.handle(now, kodecs_srt::Received::new(from, None, &buffer[..size]));
	}

	let mut server = loopback().await;
	let addr = server.local_addr();
	// Each extension block as libsrt sends it: the `file` congestion controller (type 6, one
	// little-endian word), a packet filter (7), and a group (8).
	let cases: [(u16, &[u8; 4], CoreRejectReason); 3] = [
		(6, b"elif", CoreRejectReason::Congestion),
		(7, b"cef\0", CoreRejectReason::Filter),
		(8, &[0; 4], CoreRejectReason::Group),
	];
	for (extension, body, expected) in cases {
		// Each caller from its own port: the listener remembers only two callers per address.
		let socket = tokio::net::UdpSocket::bind("127.0.0.1:0").await.unwrap();
		let mut caller = kodecs_srt::Connection::dial(
			kodecs_srt::Instant::ZERO,
			dial(addr, Some("#!::r=feature,m=publish"), None),
			&options(LATENCY).unwrap(),
			&mut rand::rng(),
		);
		exchange(&socket, &mut caller, &[]).await;
		let mut block = extension.to_be_bytes().to_vec();
		block.extend_from_slice(&1u16.to_be_bytes()); // one word
		block.extend_from_slice(body);
		exchange(&socket, &mut caller, &block).await;
		assert_eq!(
			caller.poll_event(),
			Some(kodecs_srt::Event::Closed(Reason::Refused(RejectReason::Core(expected)))),
			"extension {extension}"
		);
	}

	let (accepted, caller) = handshake(&mut server, "publish", None, None).await;
	accepted.expect("the listener stopped serving");
	caller.expect("a plain caller connects");
}

#[test]
fn single_broadcast_defaults_preserve_explicit_modes() {
	for mode in [ConnectionMode::Request, ConnectionMode::Publish] {
		let default = Some(("live", mode));
		for id in [None, Some(""), Some("  ")] {
			assert_eq!(parse_stream_id(id, default), Some(("live".to_owned(), mode)));
		}
		assert_eq!(parse_stream_id(Some("camera"), default).unwrap().1, mode);
		assert_eq!(
			parse_stream_id(Some("#!::m=request"), default),
			Some(("live".to_owned(), ConnectionMode::Request))
		);
		assert_eq!(
			parse_stream_id(Some("#!::r=a,m=request"), default).unwrap().1,
			ConnectionMode::Request
		);
		assert_eq!(
			parse_stream_id(Some("#!::r=a,m=publish"), default).unwrap().1,
			ConnectionMode::Publish
		);
		assert!(parse_stream_id(Some("#!::"), default).is_none());
	}
}

async fn link(from: &origin::Producer, to: &origin::Producer) -> (moq_net::Session, moq_net::Session) {
	let (client, server) = moq_net::transport::memory::pair(Default::default());
	let publish = moq_net::Client::new().with_publisher(from.consume());
	let subscribe = moq_net::Server::new().with_subscriber(to.clone());
	tokio::join!(
		async {
			let (session, driver) = publish.connect(Instant::now(), client).await.unwrap();
			drop(sim::spawn(moq_net::clock::run(driver)));
			session
		},
		async {
			let (session, driver) = subscribe.accept(Instant::now(), server).await.unwrap();
			drop(sim::spawn(moq_net::clock::run(driver)));
			session
		}
	)
}

const CLIP: &[u8] = include_bytes!("../../../moq-mux/src/container/ts/test_data/bbb5s_cbr.ts");

/// Both callers omit their stream ID. The player joins at a group start and gets every packet
/// from there to the encoder's end, tail included.
#[test]
fn passthrough_over_srt_and_a_relay_is_verbatim() {
	sim::run_seeded(1, async {
		let network = kuic::sim::udp::Network::new(1);
		let host = |last: u8, port: u16| crate::sim::Host {
			network: network.clone(),
			bind: (std::net::Ipv4Addr::new(10, 0, 0, last), port).into(),
		};
		let caller = |last| crate::srt::Network::new(Some(host(last, 0)));
		let server = async |last| {
			let sim = host(last, 9000);
			let addr = sim.bind;
			let config = Config {
				latency: LATENCY,
				sim: Some(sim),
			};
			Server::bind(addr, config).await.unwrap()
		};
		let (mut input, mut output) = (server(1).await, server(2).await);
		let origin = |proxy| {
			let mut config = origin::Config::default();
			config.proxy = proxy;
			let (origin, driver) = origin::Producer::new(config);
			drop(sim::spawn(moq_net::clock::run(driver)));
			origin
		};
		let (source, relay, destination) = (origin(false), origin(true), origin(false));
		let _up = link(&source, &relay).await;
		let _down = link(&relay, &destination).await;
		let name = moq_net::Path::from_static("live");
		let (encoder, player) = (input.local_addr(), output.local_addr());
		let serve = async {
			let play = output.accept_play(&name).await.unwrap();
			assert_eq!(play.resource(), "live");
			assert_eq!(play.stream_id(), None);
			let consumer = destination.consume();
			let mut export = Export::new(&consumer, name.clone());
			export.passthrough = true;
			play.accept(export).await.unwrap();
		};
		let import = async {
			let publish = input.accept_publish(&name).await.unwrap();
			assert_eq!(publish.resource(), "live");
			assert_eq!(publish.stream_id(), None);
			let mut import = Import::new(&source, name.clone());
			import.mode = ImportMode::Passthrough;
			import.ingest.linger = Duration::from_secs(5);
			publish.accept(import).await.unwrap();
		};
		let bridge = async {
			let latency = Duration::from_millis(300);
			let mut player = crate::srt::call(&caller(3), dial(player, None, None), options(latency).unwrap())
				.await
				.unwrap();
			let mut encoder = crate::srt::call(&caller(4), dial(encoder, None, None), options(latency).unwrap())
				.await
				.unwrap();
			let mut clip = CLIP.to_vec();
			let last = clip.len() - 188;
			clip[last + 3] |= 0x80; // Scrambled payload.
			// The player joins while the encoder is live, this 400 kbit/s capture carrying 25 TS
			// packets per 94 ms.
			let encode = async {
				for run in clip.chunks(25 * 188) {
					for chunk in run.chunks(SRT_PAYLOAD) {
						let chunk = Bytes::copy_from_slice(chunk);
						encoder.send(Instant::now(), chunk).await.unwrap();
					}
					kio::clock::sleep(Duration::from_millis(94)).await;
				}
				drop(encoder);
			};
			let play = async {
				let mut received = Vec::new();
				while let Some((_, bytes)) = player.recv().await {
					assert!(bytes.len() <= SRT_PAYLOAD && bytes.len().is_multiple_of(188));
					received.extend_from_slice(&bytes);
				}
				received
			};
			let ((), received) = tokio::join!(encode, play);
			assert!(received.len() > clip.len() / 4, "only {} bytes", received.len());
			assert!(clip.ends_with(&received), "the packets changed");
		};
		kio::clock::timeout(Duration::from_secs(10), async {
			tokio::select! {
				() = import => panic!("ingest withdrew before playback ended"),
				_ = async { tokio::join!(serve, bridge) } => {}
			}
		})
		.await
		.expect("SRT loopback stalled");
	});
}

/// While a finished ingest lingers, a listener play of it stays connected without a payload, and
/// hanging up ends it cleanly, while a dial-out still pushes what finished.
#[test]
fn a_finished_ingest_plays_only_over_a_dial_out() {
	const LINGER: Duration = Duration::from_secs(30);
	sim::run_seeded(1, async {
		let network = kuic::sim::udp::Network::new(1);
		let host = |last: u8, port: u16| crate::sim::Host {
			network: network.clone(),
			bind: (std::net::Ipv4Addr::new(10, 0, 0, last), port).into(),
		};
		let config = |sim| Config {
			latency: DEFAULT_LATENCY,
			sim: Some(sim),
		};
		let (source, driver) = origin::Producer::new(origin::Config::default());
		drop(sim::spawn(moq_net::clock::run(driver)));
		let name = moq_net::Path::from_static("live");
		let mut publisher =
			crate::ts::Publisher::new(&source, "live", Default::default(), ImportMode::Passthrough).unwrap();
		let clip = &CLIP[..48 * 188]; // One group.
		publisher.feed(Bytes::from_static(clip), None).unwrap();
		drop(sim::spawn(publisher.finish(LINGER).unwrap().wait()));
		let consumer = source.consume();
		let mut export = Export::new(&consumer, name.clone());
		export.passthrough = true;

		// Dial out to a listener.
		let listening = host(1, 9000);
		let addr = listening.bind;
		let mut remote = Server::bind(addr, config(listening)).await.unwrap();
		let client = crate::Client::new(addr, "live", config(host(2, 0))).unwrap();
		let receive = async {
			let publish = remote.accept_publish(&name).await.unwrap();
			let mut socket = publish.0.request.accept(None).await.unwrap().unwrap();
			let mut received = Vec::new();
			while let Some((_, payload)) = socket.recv().await {
				received.extend_from_slice(&payload);
			}
			received
		};
		let (pushed, received) =
			kio::clock::timeout(LINGER / 2, async { tokio::join!(client.publish(export), receive) })
				.await
				.expect("the dial-out never ended");
		pushed.unwrap();
		assert_eq!(received, &clip[3 * 188..]);

		// Play it from a listener, past the linger.
		let listening = host(3, 9000);
		let addr = listening.bind;
		let mut output = Server::bind(addr, config(listening)).await.unwrap();
		let serve = async {
			let play = output.accept_play(&name).await.unwrap();
			let mut export = Export::new(&consumer, name.clone());
			export.passthrough = true;
			play.accept(export).await
		};
		let play = async {
			let network = crate::srt::Network::new(Some(host(4, 0)));
			let mut player = crate::srt::call(&network, dial(addr, None, None), options(DEFAULT_LATENCY).unwrap())
				.await
				.unwrap();
			let waited = kio::clock::timeout(LINGER * 2, player.recv()).await;
			assert!(waited.is_err(), "the player got {waited:?}");
		};
		let (served, ()) = kio::clock::timeout(LINGER * 3, async { tokio::join!(serve, play) })
			.await
			.expect("the play outlived its caller");
		served.unwrap();
	});
}

/// Once a payload has filled the queue, the next one must be cancellable even if
/// the connection task never takes another payload.
#[tokio::test(start_paused = true)]
async fn a_disconnect_interrupts_a_blocked_send() {
	let (origin, driver) = origin::Producer::new(origin::Config::default());
	tokio::spawn(moq_net::clock::run(driver));
	let mut publisher =
		crate::ts::Publisher::new(&origin, "live", Default::default(), crate::ts::ImportMode::Passthrough).unwrap();
	publisher.feed(Bytes::from_static(&CLIP[..48 * 188]), None).unwrap();
	let consumer = origin.consume();
	let mut export = Export::new(&consumer, moq_net::Path::from_static("live"));
	export.passthrough = true;
	let (tx, mut rx) = tokio::sync::mpsc::channel(1);
	let (close, closed) = tokio::sync::oneshot::channel();
	let delivery = forward(
		export,
		Join::Any,
		Duration::from_millis(300),
		SRT_PAYLOAD,
		Credit::default(),
		tx,
		async { closed.await.unwrap() },
	);
	tokio::pin!(delivery);
	tokio::select! {
		result = &mut delivery => panic!("egress ended: {result:?}"),
		first = kio::clock::timeout(Duration::from_secs(1), rx.recv()) => assert!(first.unwrap().is_some()),
	}
	assert!(
		kio::clock::timeout(Duration::from_secs(1), &mut delivery)
			.await
			.is_err()
	);
	assert_eq!(rx.len(), 1);
	close.send(()).unwrap();
	assert!(matches!(futures::poll!(delivery), std::task::Poll::Ready(Ok(()))));
}

/// A returning encoder rewinds its PCR. The first packet on the new clock goes out immediately.
#[tokio::test(start_paused = true)]
async fn passthrough_reanchors_at_the_pcr_break() {
	let (origin, driver) = origin::Producer::new(origin::Config::default());
	tokio::spawn(moq_net::clock::run(driver));
	let mut publisher =
		crate::ts::Publisher::new(&origin, "live", Default::default(), crate::ts::ImportMode::Passthrough).unwrap();
	let clip = Bytes::from_static(&CLIP[..48 * 188]);
	publisher.feed(clip.clone(), None).unwrap();
	let consumer = origin.consume();
	// The existing backlog shortens the wait for the first run by the same amount
	// at both latencies. Neither should be floored at the semantic muxer's second.
	let first_run = async |latency| {
		let options = crate::ts::Options {
			passthrough: true,
			latency,
			..Default::default()
		};
		let mut subscriber = crate::ts::Subscriber::new(&consumer, "live", options)
			.await
			.unwrap()
			.unwrap();
		let first = subscriber.next().await.unwrap().unwrap();
		(Instant::now(), first, subscriber)
	};
	let (fast, (at, first, mut subscriber)) = tokio::join!(
		first_run(Duration::from_millis(200)),
		first_run(Duration::from_millis(300))
	);
	assert_eq!(at.saturating_duration_since(fast.0), Duration::from_millis(100));
	let mut egress = Egress::new(true, SRT_PAYLOAD);
	let initial = subscriber.discontinuity();
	egress.push(&first, initial, Instant::now());
	publisher.feed(clip.clone(), None).unwrap();
	let _finished = publisher.finish(Duration::from_secs(5)).unwrap();
	let mut generations = vec![initial];
	let mut received = first.payload.to_vec();
	while let Some(frame) = subscriber.next().await.unwrap() {
		let generation = subscriber.discontinuity();
		let now = Instant::now();
		let chunks = egress.push(&frame, generation, now);
		if generations.last() != Some(&generation) {
			assert_eq!(received.len(), clip.len());
			assert_eq!(chunks[0].0, now);
			generations.push(generation);
		}
		received.extend_from_slice(&frame.payload);
	}
	assert_eq!(generations.len(), 2);
	assert_eq!(received, [&clip[3 * 188..], &clip].concat());
}

/// The encoder pauses without a PCR break. Its first resumed run must get a fresh
/// SRT timestamp or the sender will discard the whole rest of the stream as late.
#[tokio::test(start_paused = true)]
async fn passthrough_reanchors_after_an_encoder_pause() {
	let (origin, driver) = origin::Producer::new(origin::Config::default());
	tokio::spawn(moq_net::clock::run(driver));
	let mut publisher =
		crate::ts::Publisher::new(&origin, "live", Default::default(), crate::ts::ImportMode::Passthrough).unwrap();
	let publish = async move {
		// This 400 kbit/s capture carries 25 TS packets per 94 ms.
		for (i, chunk) in CLIP[..800 * 188].chunks(25 * 188).enumerate() {
			if i == 12 {
				kio::clock::sleep(Duration::from_secs(2)).await;
			}
			publisher.feed(Bytes::from_static(chunk), None).unwrap();
			kio::clock::sleep(Duration::from_millis(94)).await;
		}
		publisher.finish(Duration::from_secs(5)).unwrap()
	};
	let read = async {
		let consumer = origin.consume();
		let options = crate::ts::Options {
			passthrough: true,
			latency: DEFAULT_LATENCY,
			..Default::default()
		};
		let mut subscriber = crate::ts::Subscriber::new(&consumer, "live", options)
			.await
			.unwrap()
			.unwrap();
		let mut egress = Egress::new(true, SRT_PAYLOAD);
		let mut last = None;
		let mut resumed = false;
		while let Some(frame) = subscriber.next().await.unwrap() {
			let now = Instant::now();
			let chunks = egress.push(&frame, subscriber.discontinuity(), now);
			if let Some(previous) = last.replace(now)
				&& now.duration_since(previous) > Duration::from_secs(1)
			{
				assert_eq!(chunks[0].0, now, "stale by {:?}", now.duration_since(chunks[0].0));
				resumed = true;
			}
		}
		assert!(resumed);
	};
	let (_finished, ()) = tokio::join!(publish, read);
}

#[tokio::test(start_paused = true)]
#[expect(deprecated, reason = "exercise the 0.22 compatibility field")]
async fn passthrough_rejects_program_selection_before_dialing() {
	let (origin, _driver) = origin::Producer::new(origin::Config::default());
	let mut import = Import::new(&origin, moq_net::Path::from_static("live"));
	import.mode = ImportMode::Passthrough;
	import.program = Some(Program::All);
	let client = crate::Client::new("127.0.0.1:0".parse().unwrap(), "live", Config::default()).unwrap();
	assert!(matches!(client.pull(import).await, Err(Error::ProgramModeConflict)));
}

/// A refused caller cannot change the listener's direction for the next handshake.
#[tokio::test]
async fn single_broadcast_accepts_an_empty_id_after_a_wrong_direction() {
	let mut server = loopback().await;
	let addr = server.local_addr();
	let name = moq_net::Path::from_static("live");
	let accept = async {
		let publish = server.accept_publish(&name).await.unwrap();
		assert_eq!(publish.resource(), "live");
		let _published = publish.handshake_encryption(None).await.unwrap();
		let play = server.accept_play(&name).await.unwrap();
		assert_eq!(play.resource(), "live");
		play.handshake_encryption(None).await.unwrap()
	};
	let dial = async {
		for mode in ["request", "publish"] {
			let id = format!("#!::r=live,m={mode}");
			let refused = try_call(dial(addr, Some(&id), None), LATENCY).await;
			assert_eq!(refusal(refused), Reject::Forbidden.reason());
			let _connected = call(addr, "", LATENCY).await;
		}
	};
	kio::clock::timeout(Duration::from_secs(10), async { tokio::join!(accept, dial) })
		.await
		.unwrap();
}

#[tokio::test]
async fn accept_libsrt() {
	accept_libsrt_on(loopback().await).await;
}

/// FFmpeg's libsrt caller connects, or is refused, through a QUIC listener's demuxed port as
/// through a bound one.
#[tokio::test]
async fn accept_libsrt_on_the_quic_port() {
	accept_libsrt_on(shared_port().await.0).await;
}

async fn accept_libsrt_on(mut server: Server) {
	use crate::libsrt::{cases, receive, sender};
	for (options, local, rejection) in cases("passphrase=shared-secret&pbkeylen=32") {
		let mut peer = sender(server.local_addr(), "caller", options).await;
		let Some(Request::Publish(publish)) = kio::clock::timeout(Duration::from_secs(5), server.accept())
			.await
			.unwrap()
		else {
			panic!("expected a publish")
		};
		let encryption = local.map(Encryption::new);
		let result = publish
			.handshake_encryption(encryption.as_ref())
			.await
			.map(|p| p.socket);
		if let Some(reason) = rejection {
			assert_eq!(refused(result), reason);
			assert!(!peer.wait().await.unwrap().success());
		} else {
			receive(result.unwrap()).await;
			peer.kill().await.unwrap();
		}
	}
}

/// An AES-256 listener refuses libsrt callers with shorter keys, and serves one with AES-256.
#[tokio::test]
async fn accept_libsrt_minimum_key_size() {
	use crate::libsrt::{receive, sender};
	let mut server = loopback().await;
	let mut encryption = Encryption::new("shared-secret".parse().unwrap());
	encryption.key_size = crate::KeySize::Aes256;
	for (pbkeylen, accepted) in [(16, false), (24, false), (32, true)] {
		let options = format!("passphrase=shared-secret&pbkeylen={pbkeylen}");
		let mut peer = sender(server.local_addr(), "caller", &options).await;
		let Some(Request::Publish(publish)) = kio::clock::timeout(Duration::from_secs(5), server.accept())
			.await
			.unwrap()
		else {
			panic!("expected a publish")
		};
		let result = publish.handshake_encryption(Some(&encryption)).await.map(|p| p.socket);
		if accepted {
			receive(result.unwrap()).await;
			peer.kill().await.unwrap();
		} else {
			assert_eq!(refused(result), Refused::Unencrypted, "pbkeylen={pbkeylen}");
			assert!(!peer.wait().await.unwrap().success(), "pbkeylen={pbkeylen}");
		}
	}
}

/// A publish accepted with `configure` applied to its import, ingesting on its own task; the
/// caller sending it, through a relay that hides the server's shutdown from it when `deaf`; and
/// the session's wire counters.
async fn publishing(
	configure: impl FnOnce(&mut Import<'_>) + Send + 'static,
	deaf: bool,
) -> (tokio::task::JoinHandle<Result<()>>, Connection, Wire) {
	let mut server = loopback().await;
	let mut addr = server.local_addr();
	if deaf {
		addr = deaf_relay(addr).await;
	}
	let (origin, driver) = origin::Producer::new(origin::Config::default());
	tokio::spawn(moq_net::clock::run(driver));
	let wire = Wire::new();
	let counted = wire.clone();
	let ingest = tokio::spawn(async move {
		let Some(Request::Publish(publish)) = server.accept().await else {
			panic!("m=publish must create a publish request");
		};
		let mut import = Import::new(&origin, moq_net::Path::from_static("live"));
		import.ingest.linger = Duration::ZERO;
		import.wire = counted;
		configure(&mut import);
		// Admitted first, so an import that fails fails after the handshake.
		publish.handshake_encryption(None).await?.serve(import).await
	});
	(ingest, call(addr, "#!::r=live,m=publish", LATENCY).await, wire)
}

/// A publish accepted under `cap`, ingesting on its own task, and the caller sending it.
async fn capped_publish(cap: moq_net::bandwidth::Cap) -> (tokio::task::JoinHandle<Result<()>>, Connection) {
	let (ingest, caller, _) = publishing(
		move |import| import.rate = Some(moq_net::bandwidth::Limit::new(cap)),
		false,
	)
	.await;
	(ingest, caller)
}

/// A UDP relay to `server` that passes everything but the server's SRT shutdown, so the caller
/// behind it keeps sending as a peer that ignores the shutdown does. Returns its address.
async fn deaf_relay(server: SocketAddr) -> SocketAddr {
	let outside = tokio::net::UdpSocket::bind("127.0.0.1:0").await.unwrap();
	let inside = tokio::net::UdpSocket::bind("127.0.0.1:0").await.unwrap();
	inside.connect(server).await.unwrap();
	let addr = outside.local_addr().unwrap();
	tokio::spawn(async move {
		let mut caller = None;
		let (mut up, mut down) = ([0u8; 2048], [0u8; 2048]);
		loop {
			tokio::select! {
				Ok((len, from)) = outside.recv_from(&mut up) => {
					caller = Some(from);
					let _ = inside.send(&up[..len]).await;
				}
				Ok(len) = inside.recv(&mut down) => {
					// A control packet sets the top bit; its type 5 is a shutdown.
					let shutdown = len >= 2 && u16::from_be_bytes([down[0], down[1]]) == 0x8005;
					if let (Some(caller), false) = (caller, shutdown) {
						let _ = outside.send_to(&down[..len], caller).await;
					}
				}
			}
		}
	});
	addr
}

/// Seven TS null packets, one SRT payload.
fn padding() -> Bytes {
	let mut padding = Vec::new();
	for _ in 0..7 {
		padding.extend_from_slice(&[0x47, 0x1f, 0xff, 0x10]);
		padding.extend_from_slice(&[0xff; 184]);
	}
	Bytes::from(padding)
}

/// Send null padding at about 4 Mbps for as long as the connection takes it, then wait forever.
async fn flood(caller: &mut Connection) {
	let padding = padding();
	while caller.send(Instant::now(), padding.clone()).await.is_ok() {
		kio::clock::sleep(Duration::from_micros(2_600)).await;
	}
	std::future::pending::<()>().await
}

/// The ingest's verdict, waiting no longer than `wait` while the caller floods.
async fn verdict(ingest: tokio::task::JoinHandle<Result<()>>, caller: &mut Connection, wait: Duration) -> Result<()> {
	kio::clock::timeout(wait, async {
		tokio::select! {
			result = ingest => result.unwrap(),
			() = flood(caller) => unreachable!(),
		}
	})
	.await
	.expect("the flood held the verdict back")
}

/// A failed ingest ends its session at once with its own error, its bytes counted, even for a
/// publisher that never hears the shutdown and keeps sending: past its cap, or refused by its
/// import after the handshake admitted it.
#[tokio::test]
#[expect(deprecated, reason = "exercise the 0.22 compatibility field")]
async fn a_failed_ingest_ends_its_session_whatever_the_publisher_does() {
	let cap = moq_net::bandwidth::Cap::new(moq_net::bandwidth::Rate::from_bps(400_000))
		.with_burst(Duration::from_millis(100));
	let (ingest, mut caller, wire) = publishing(
		move |import| import.rate = Some(moq_net::bandwidth::Limit::new(cap)),
		true,
	)
	.await;
	match verdict(ingest, &mut caller, Duration::from_secs(5)).await {
		Err(Error::RateLimited { cap: rate }) => assert_eq!(rate, cap.rate),
		other => panic!("not rate limited: {other:?}"),
	}
	assert!(wire.received_bytes() > 0, "the session's bytes went uncounted");

	let (ingest, mut caller, _) = publishing(
		|import| {
			import.mode = ImportMode::Passthrough;
			import.program = Some(Program::All);
		},
		true,
	)
	.await;
	match verdict(ingest, &mut caller, Duration::from_secs(5)).await {
		Err(Error::ProgramModeConflict) => {}
		other => panic!("not refused: {other:?}"),
	}
}

/// A publisher past the cap plus its burst is closed mid-session with a reason for the
/// embedder, after a handshake that admitted it, even while it keeps sending; null padding
/// counts toward the cap.
#[tokio::test]
async fn a_publisher_past_its_cap_is_closed() {
	let cap = moq_net::bandwidth::Cap::new(moq_net::bandwidth::Rate::from_bps(400_000))
		.with_burst(Duration::from_millis(100));
	let (ingest, mut caller) = capped_publish(cap).await;
	// Ten times the cap.
	match verdict(ingest, &mut caller, Duration::from_secs(5)).await {
		Err(Error::RateLimited { cap: rate }) => assert_eq!(rate, cap.rate),
		other => panic!("not rate limited: {other:?}"),
	}
	kio::clock::timeout(Duration::from_secs(3), async { while caller.recv().await.is_some() {} })
		.await
		.expect("the caller never heard the shutdown");
}

/// A publisher whose multiplex, padding included, runs just under the cap for longer than its
/// burst is untouched.
#[tokio::test]
async fn a_publisher_under_its_cap_is_untouched() {
	// The clip is five seconds of a constant rate multiplex; send two seconds of it at that rate.
	let rate = CLIP.len() as u64 * 8 / 5;
	let cap = moq_net::bandwidth::Cap::new(moq_net::bandwidth::Rate::from_bps(rate * 11 / 10))
		.with_burst(Duration::from_millis(200));
	let (ingest, mut caller) = capped_publish(cap).await;
	let start = Instant::now();
	let mut sent = 0;
	for chunk in CLIP[..CLIP.len() * 2 / 5].chunks(SRT_PAYLOAD) {
		let due = start.saturating_add(Duration::from_nanos(sent * 8 * 1_000_000_000 / rate));
		kio::clock::sleep_until(due).await;
		caller
			.send(Instant::now(), Bytes::copy_from_slice(chunk))
			.await
			.unwrap();
		sent += chunk.len() as u64;
	}
	drop(caller);
	kio::clock::timeout(Duration::from_secs(5), ingest)
		.await
		.expect("the ingest outlived its caller")
		.unwrap()
		.expect("an ingest under its cap ends cleanly");
}

/// Whether the publisher at `path` still caches its catalog and its first rendition's newest group
/// once it settles, looked for until `wait`. With a budget of nothing, each frame written sheds
/// what the other tracks hold.
async fn cached(origin: &moq_net::origin::Consumer, path: &str, wait: Duration) -> bool {
	async fn first(broadcast: &moq_net::broadcast::Consumer, name: &str) -> Option<bytes::Bytes> {
		let mut track = broadcast.track(name).ok()?.subscribe(None).await.ok()?;
		let frame = track.recv_group().await.ok()??.read_frame().await.ok()??;
		Some(frame.payload)
	}
	let probe = async {
		let broadcast = origin.follow(path, None).ok()?.available().await.ok()??;
		kio::clock::sleep(Duration::from_millis(300)).await;
		let listed = first(&broadcast, hang::Catalog::DEFAULT_NAME).await?;
		let catalog = hang::Catalog::<()>::from_slice(&listed).unwrap();
		let mut names = catalog.video.renditions.keys().chain(catalog.audio.renditions.keys());
		first(&broadcast, names.next()?).await
	};
	matches!(kio::clock::timeout(wait, probe).await, Ok(Some(_)))
}

/// An ingest, whose import an accepted publish and a dialed pull share, gives the publisher its
/// `live_edges` in place of the caller's budget, which `None` keeps.
#[tokio::test]
async fn an_ingest_applies_its_live_edge_limit() {
	kio::clock::host_time(); // real SRT sockets
	const CLIP: &[u8] = include_bytes!("../../../moq-mux/src/container/ts/test_data/scte35/bbb5s.ts");
	for limit in [moq_mux::Ingest::default().live_edges, None] {
		let mut server = loopback().await;
		let caller = tokio::spawn(call(server.local_addr(), "#!::r=live,m=publish", LATENCY));
		let Some(Request::Publish(publish)) = server.accept().await else {
			panic!("m=publish must create a publish request");
		};
		let (origin, driver) = origin::Producer::new(origin::Config::default());
		tokio::spawn(moq_net::clock::run(driver));
		let origin = origin.with_live_edges(Some(0));
		let consumer = origin.consume();
		let ingest = tokio::spawn(async move {
			let mut import = Import::new(&origin, moq_net::Path::from_static("live"));
			import.ingest.live_edges = limit;
			publish.accept(import).await
		});
		let mut sender = caller.await.unwrap();
		for payload in CLIP.chunks(SRT_PAYLOAD) {
			(sender.send(kio::clock::now(), Bytes::copy_from_slice(payload)).await).unwrap();
		}
		let wait = Duration::from_secs(if limit.is_some() { 10 } else { 1 });
		assert_eq!(cached(&consumer, "live", wait).await, limit.is_some());
		ingest.abort();
	}
}

/// A QUIC listener accepting every MoQ session, the SRT share of its port, and its address.
async fn quic_port() -> (moq_tokio::quic::demux::Srt, SocketAddr) {
	kio::clock::host_time(); // real sockets
	let demux = moq_tokio::quic::demux::Demux::default();
	let mut config = moq_tokio::server::Config::default();
	config.listen.bind = Some("127.0.0.1:0".parse().unwrap());
	config.listen.tls.generate = vec!["localhost".into()];
	config.demux = demux.clone();
	let mut listener = config.init().unwrap().listen().await.unwrap();
	let quic = listener.local_addr().unwrap();
	tokio::spawn(async move {
		while let Ok(request) = listener.accept().await {
			tokio::spawn(async move {
				if let Ok(session) = request.ok().await {
					let _ = session.closed().await;
				}
			});
		}
	});
	(demux.srt().unwrap(), quic)
}

/// An SRT listener on a QUIC listener's port.
async fn shared_port() -> (Server, SocketAddr) {
	let (srt, quic) = quic_port().await;
	(fed(srt), quic)
}

/// An SRT listener on `srt`'s port.
fn fed(srt: moq_tokio::quic::demux::Srt) -> Server {
	let addr = srt.local_addr();
	let server = Server::feed(
		srt,
		Config {
			latency: LATENCY,
			..Config::default()
		},
	)
	.unwrap();
	assert_eq!(server.local_addr(), addr);
	server
}

/// A client that dials over QUIC alone.
fn quic_client() -> moq_tokio::Client {
	let mut client = moq_tokio::connect::Config::default();
	client.tls.insecure = Some(true);
	client.websocket.enabled = Some(false);
	client.init(Default::default()).unwrap()
}

/// `client`'s QUIC session with the listener at `quic`.
async fn dial_quic(client: moq_tokio::Client, quic: SocketAddr) -> moq_tokio::Connection {
	let url: url::Url = format!("https://localhost:{}", quic.port()).parse().unwrap();
	kio::clock::timeout(Duration::from_secs(10), client.with_reconnect(false).connect(url))
		.await
		.expect("the QUIC handshake hung")
		.expect("the QUIC session failed")
}

/// A feed that always has another datagram still yields, so the connections it feeds run.
#[tokio::test]
async fn a_backlogged_shared_port_yields() {
	// More than tokio's budget for one poll, 128.
	const BACKLOG: usize = 200;
	let (srt, quic) = quic_port().await;
	let caller = std::net::UdpSocket::bind("127.0.0.1:0").unwrap();
	let _pin = srt.pin(caller.local_addr().unwrap());
	for _ in 0..BACKLOG {
		caller.send_to(&[0x80, 0], quic).unwrap();
	}
	// The socket reads in order, so the whole backlog is queued once this session is up.
	let _session = dial_quic(quic_client(), quic).await;

	let socket = crate::srt::Socket::Fed(srt);
	let mut buffer = [0; 16];
	let mut drain = std::pin::pin!(async {
		for _ in 0..BACKLOG {
			socket.recv_from(&mut buffer).await.unwrap().expect("a datagram");
		}
	});
	assert!(futures::poll!(&mut drain).is_pending(), "drained the feed in one poll");
	assert!(
		futures::poll!(&mut drain).is_pending(),
		"a budget lasts one poll of the task"
	);
	tokio::task::yield_now().await;
	assert!(futures::poll!(&mut drain).is_ready(), "the backlog was not all queued");
}

/// An SRT caller publishes to the QUIC port, and a QUIC client connecting from a new address
/// mid-session still reaches QUIC, while the SRT session keeps flowing.
#[tokio::test]
async fn srt_shares_the_quic_port() {
	let (server, quic) = shared_port().await;
	srt_shares(server, quic).await;
}

async fn srt_shares(mut server: Server, quic: SocketAddr) {
	let handshakes = async {
		tokio::join!(
			async {
				let Some(Request::Publish(publish)) = server.accept().await else {
					panic!("m=publish must create a publish request");
				};
				publish.handshake_encryption(None).await.unwrap()
			},
			call(quic, "#!::r=shared,m=publish", LATENCY),
		)
	};
	let (mut published, mut caller) = kio::clock::timeout(Duration::from_secs(10), handshakes)
		.await
		.expect("the SRT handshake hung");

	let mut deliver = async |payload: &'static [u8]| {
		caller
			.send(kio::clock::now(), Bytes::from_static(payload))
			.await
			.unwrap();
		let (_, received) = kio::clock::timeout(Duration::from_secs(3), published.socket.recv())
			.await
			.expect("the SRT payload never arrived")
			.expect("the SRT connection closed");
		assert_eq!(received.as_ref(), payload);
	};
	deliver(b"before").await;

	let session = dial_quic(quic_client(), quic).await;
	deliver(b"after").await;
	drop(session);
}

/// QUIC's socket forbids fragmentation, so a player on the shared port gets datagrams that fit any
/// path QUIC does, where a port of SRT's own sends seven TS packets.
#[tokio::test]
async fn a_shared_port_sends_payloads_a_quic_path_carries() {
	for (server, max) in [(loopback().await, SRT_PAYLOAD), (shared_port().await.0, SHARED_PAYLOAD)] {
		sends_payloads(server, max).await;
	}
}

/// A play of two full payloads arrives from `server` in payloads of up to `max`.
async fn sends_payloads(mut server: Server, max: usize) {
	let addr = server.local_addr();
	let caller = tokio::spawn(call(addr, "#!::r=live,m=request", LATENCY));
	let Some(Request::Play(play)) = server.accept().await else {
		panic!("expected a play request");
	};
	let socket = play.0.accept(None, MediaDirection::Send).await.unwrap();
	let mut receiver = caller.await.unwrap();
	let mut egress = Egress::new(true, socket.max_payload());
	let (sender, _closed) = socket.into_egress();
	for payload in egress.push(&frame(0, &[0x47; 2 * SRT_PAYLOAD]), 0, Instant::now()) {
		sender.send(payload).await.unwrap();
	}
	let mut received = Vec::new();
	while received.iter().sum::<usize>() < 2 * SRT_PAYLOAD {
		let (_, payload) = kio::clock::timeout(Duration::from_secs(3), receiver.recv())
			.await
			.expect("a payload never arrived")
			.expect("the connection closed");
		received.push(payload.len());
	}
	assert_eq!(received.iter().max(), Some(&max));
	assert!(received.iter().all(|len| len.is_multiple_of(188)));
}

/// A caller's encryption is refused through a demuxed port as through a bound one, and the
/// refusal reaches the caller.
#[tokio::test]
async fn a_shared_port_refuses_a_wrong_passphrase() {
	refuses_a_wrong_passphrase(shared_port().await.0).await;
}

async fn refuses_a_wrong_passphrase(mut server: Server) {
	let caller = encrypted("the wrong passphrase", KeySize::Unspecified);
	let (accepted, caller) = handshake(&mut server, "publish", Some(PASSPHRASE), caller).await;
	assert_eq!(refused(accepted), Refused::Passphrase);
	assert_eq!(refusal(caller), RejectReason::Core(CoreRejectReason::BadSecret));
}

/// Which end of an ingest dials: the publisher into a [`Server`], or a [`Client`](crate::Client)
/// pulling from it.
#[derive(Clone, Copy, Debug)]
enum Dials {
	Publisher,
	Puller,
}

/// Ingest a live stream over a simulated network until `end` ends its sender, given the
/// connection and how to cut the network. Returns the ingest's verdict, how the broadcast's
/// catalog track ended, and how long after `end` the verdict came.
fn ingest_until(
	dials: Dials,
	end: impl FnOnce(Connection, &dyn Fn()) -> Option<Connection> + 'static,
) -> (Result<()>, std::result::Result<(), moq_net::Error>, Duration) {
	let listening: SocketAddr = "10.0.0.1:9000".parse().unwrap();
	let calling: SocketAddr = "10.0.0.2:5000".parse().unwrap();
	sim::run_seeded(1, async move {
		let network = kuic::sim::udp::Network::new(1);
		let config = |bind| Config {
			latency: LATENCY,
			sim: Some(crate::sim::Host {
				network: network.clone(),
				bind,
			}),
		};
		let (origin, driver) = origin::Producer::new(origin::Config::default());
		drop(sim::spawn(moq_net::clock::run(driver)));
		let consumer = origin.consume();
		let mut server = Server::bind(listening, config(listening)).await.unwrap();

		let mut ingest = moq_mux::Ingest::default();
		ingest.linger = Duration::ZERO;
		let (ingest, mut sender) = match dials {
			Dials::Publisher => {
				let ingest = sim::spawn(async move {
					let Some(Request::Publish(publish)) = server.accept().await else {
						panic!("expected a publish request");
					};
					let mut import = Import::new(&origin, moq_net::Path::from_static("live"));
					import.ingest = ingest;
					publish.accept(import).await
				});
				let (_, caller) = config(calling).into_parts();
				let dial = dial(listening, Some("#!::r=live,m=publish"), None);
				let sender = crate::srt::call(&caller, dial, options(LATENCY).unwrap()).await;
				(ingest, sender.unwrap())
			}
			Dials::Puller => {
				let client = crate::Client::new(listening, "live", config(calling)).unwrap();
				let ingest = sim::spawn(async move {
					let mut import = Import::new(&origin, moq_net::Path::from_static("live"));
					import.ingest = ingest;
					client.pull(import).await
				});
				let Some(Request::Play(play)) = server.accept().await else {
					panic!("expected a play request");
				};
				(ingest, play.0.accept(None, MediaDirection::Send).await.unwrap())
			}
		};
		for payload in CLIP[..CLIP.len() / 5].chunks(SRT_PAYLOAD) {
			sender
				.send(Instant::now(), Bytes::copy_from_slice(payload))
				.await
				.unwrap();
			kio::clock::sleep(Duration::from_millis(1)).await;
		}
		let broadcast = consumer.follow("live", None).unwrap().available().await;
		let mut catalog = broadcast
			.unwrap()
			.unwrap()
			.track(hang::Catalog::DEFAULT_NAME)
			.unwrap()
			.subscribe(None)
			.await
			.unwrap();
		assert!(catalog.recv_group().await.unwrap().is_some(), "a catalog");

		let ended = Instant::now();
		let _kept = end(sender, &|| {
			for (from, to) in [(calling, listening), (listening, calling)] {
				network.path(from, to, |path| path.link.loss = 1.0);
			}
		});
		let verdict = kio::clock::timeout(Duration::from_secs(60), ingest)
			.await
			.expect("the ingest outlived its peer")
			.unwrap();
		let took = Instant::now().saturating_duration_since(ended);
		let track = loop {
			match catalog.recv_group().await {
				Ok(Some(_)) => {}
				Ok(None) => break Ok(()),
				Err(err) => break Err(err),
			}
		};
		(verdict, track, took)
	})
}

/// A peer that shuts its connection down ends the media, so the broadcast finishes.
#[test]
fn a_peer_shutdown_finishes_the_broadcast() {
	for dials in [Dials::Publisher, Dials::Puller] {
		let (verdict, track, _) = ingest_until(dials, |sender, _| {
			drop(sender);
			None
		});
		verdict.unwrap_or_else(|err| panic!("{dials:?}: a clean end failed: {err}"));
		track.unwrap_or_else(|err| panic!("{dials:?}: the broadcast was cut short: {err}"));
	}
}

/// How long kodecs-srt waits for a silent peer by default, as its `Config` documents.
const IDLE_TIMEOUT: Duration = Duration::from_secs(5);

/// A peer that goes silent has not ended the media, so once the idle timeout gives up on it the
/// broadcast aborts rather than passing for a finished one.
#[test]
fn a_silent_peer_aborts_the_broadcast() {
	for dials in [Dials::Publisher, Dials::Puller] {
		let (verdict, track, took) = ingest_until(dials, |sender, cut| {
			cut();
			Some(sender)
		});
		assert!(verdict.is_err(), "{dials:?}: silence passed for a clean end");
		assert!(track.is_err(), "{dials:?}: the broadcast finished");
		assert!(took >= IDLE_TIMEOUT - LATENCY, "{dials:?}: gave up after only {took:?}");
	}
}
