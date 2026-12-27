//! Adaptive ACK_FREQUENCY over seeded, bufferbloated paths: the ACKs the receiver sends, and so
//! the packets the sender must receive and decrypt, against what the delivery costs
//!
//! Each workload runs on each seed twice, once as a sender does by default and once with the
//! sender treating the peer as not supporting the extension from the handshake on, which then gets
//! no ACK_FREQUENCY and stays on RFC 9000's ACK every other packet, as every peer did before the
//! sender adapted. The gate runs the short cases on one seed. `just rs quic-sim` runs the
//! ignored sweep and reports the means across seeds.

use std::collections::HashMap;

use super::*;

/// An ACK-only packet used to prove liveness asks for an immediate ACK when the peer supports the
/// extension, just like a standalone keep-alive probe does.
#[test]
fn wants_proof_ack_only_requests_immediate_ack_when_supported() {
	let _guard = subscribe();
	let (ping, immediate_ack) = wants_proof_ack_only_frames(true);
	assert_eq!(ping, 1);
	assert_eq!(immediate_ack, 1);
}

/// A peer without ACK_FREQUENCY support still gets the liveness PING, without an unsupported
/// IMMEDIATE_ACK frame.
#[test]
fn wants_proof_ack_only_omits_immediate_ack_when_unsupported() {
	let _guard = subscribe();
	let (ping, immediate_ack) = wants_proof_ack_only_frames(false);
	assert_eq!(ping, 1);
	assert_eq!(immediate_ack, 0);
}

fn wants_proof_ack_only_frames(peer_supports_ack_frequency: bool) -> (u64, u64) {
	let interval = Duration::from_secs(1);
	let mut server = server_config();
	server.transport.limits.ping_interval = Some(interval);
	server.transport.max_ack_delay = Duration::from_millis(1);
	let mut pair = Pair::new(Default::default(), server);
	let mut client = client_config();
	client.transport.limits.ping_interval = Some(interval);
	client.transport.max_ack_delay = Duration::from_millis(1);
	let (client_ch, server_ch) = pair.connect_with(client);
	if !peer_supports_ack_frequency {
		pair.server_conn_mut(server_ch).disable_peer_ack_frequency();
	}

	let before = pair.server_conn_mut(server_ch).stats().frame_tx;
	pair.time = pair.time.saturating_add(interval / 2 + Duration::from_millis(1));
	pair.client_conn_mut(client_ch).ping();
	pair.drive();
	let after = pair.server_conn_mut(server_ch).stats().frame_tx;

	(after.ping - before.ping, after.immediate_ack - before.immediate_ack)
}

/// The usual bottleneck rate, 3 Mbit/s
const RATE: u64 = 375_000;
/// Media frames per second
const FPS: u64 = 30;
/// Frames per group, each opening with a keyframe
const GOP: u64 = 60;
/// How long a frame may take to arrive and still be played
const DEADLINE: Duration = Duration::from_millis(400);

/// What the sender writes
#[derive(Debug, Clone, Copy)]
enum Source {
	/// `bitrate` bytes per second in `fps` frames a second, a stream per frame, each group of
	/// [`GOP`] frames opening with a `keyframe`-byte frame
	Media { bitrate: u64, fps: u64, keyframe: u64 },
	/// `bytes` on one stream, as fast as the path allows
	Bulk { bytes: usize },
}

impl Source {
	/// Video at 2 Mbit/s with a 50 kB keyframe every two seconds
	const VIDEO: Self = Self::Media {
		bitrate: 250_000,
		fps: FPS,
		keyframe: 50_000,
	};

	/// Audio at 50 packets a second, as Opus in 20 ms frames sends it
	const AUDIO: Self = Self::Media {
		bitrate: 8_000,
		fps: 50,
		keyframe: 0,
	};

	/// The bytes of frame `n`
	fn frame(self, n: u64) -> usize {
		let Self::Media { bitrate, fps, keyframe } = self else {
			unreachable!("only media has frames")
		};
		let average = bitrate / fps;
		let keyframe = keyframe.max(average);
		let size = match n % GOP {
			0 => keyframe,
			_ => (average * GOP - keyframe) / (GOP - 1),
		};
		size as usize
	}
}

/// One run's network and workload
#[derive(Debug, Clone, Copy)]
struct Workload {
	seed: u64,
	/// One-way propagation delay
	latency: Duration,
	/// The bottleneck's rate in bytes per second
	rate: u64,
	/// The bottleneck queue in bytes, or `None` for no bottleneck
	buffer: Option<u32>,
	source: Source,
	duration: Duration,
	/// Whether the sender may send ACK_FREQUENCY
	adaptive: bool,
	/// The sender's congestion controller
	congestion: Congestion,
}

/// A sender's congestion controller
#[derive(Debug, Clone, Copy)]
enum Congestion {
	/// The default, KBR
	Bbr,
	/// No congestion window limit
	Unlimited,
}

/// What a run measured
#[derive(Debug, Default)]
struct Measured {
	/// ACK frames the receiver sent
	acks: u64,
	/// Datagrams the sender received, each one it decrypts: ACK-only past the handshake
	received: u64,
	/// Datagrams the sender sent
	sent: u64,
	/// ACK_FREQUENCY frames the sender sent
	ack_frequency: u64,
	/// Each frame's delay from write to its last byte read, sorted
	delays: Vec<Duration>,
	/// Frames that took longer than [`DEADLINE`], or never arrived
	late: u64,
	/// How long the bulk transfer took
	elapsed: Duration,
	lost: u64,
	dropped: u64,
}

impl Measured {
	fn percentile(&self, p: f64) -> Duration {
		self.delays
			.get(((self.delays.len() as f64 * p) as usize).min(self.delays.len().saturating_sub(1)))
			.copied()
			.unwrap_or_default()
	}
}

fn run(workload: Workload) -> Measured {
	let _guard = subscribe();
	entropy::reseed(workload.seed);
	let mut server_config = server_config();
	server_config.transport.limits.max_streams = NonZeroU64::new(1 << 16);
	let mut pair = Pair::new(Default::default(), server_config);
	pair.latency = workload.latency;
	let mut client = client_config();
	if let Congestion::Unlimited = workload.congestion {
		client.transport.congestion = Arc::new(congestion::Unlimited);
	}
	let (client_ch, server_ch) = match workload.adaptive {
		true => pair.connect_with(client),
		false => pair.connect_without_ack_frequency(client),
	};
	if let Some(buffer) = workload.buffer {
		pair.to_server.bottleneck = Some(Bottleneck::new(workload.rate, buffer, false));
	}

	let client_before = pair.client_conn_mut(client_ch).stats();
	let server_before = pair.server_conn_mut(server_ch).stats();
	let start = pair.time;
	let end = start.saturating_add(workload.duration);
	// Let the last frame reach its deadline before counting outstanding frames as late.
	let drain = end.saturating_add(DEADLINE);
	let mut measured = Measured::default();

	// Each stream's write time and, once written, how many bytes it carries
	let mut written: HashMap<StreamId, (Instant, usize)> = HashMap::new();
	let mut backlog: Vec<(StreamId, Vec<u8>)> = Vec::new();
	let mut read: HashMap<StreamId, usize> = HashMap::new();
	let mut next_frame = 0u64;
	let frame_at = |n: u64| match workload.source {
		Source::Media { fps, .. } => start.saturating_add(Duration::from_nanos(n * 1_000_000_000 / fps)),
		Source::Bulk { .. } => start,
	};
	let total = match workload.source {
		Source::Bulk { bytes } => {
			let id = pair
				.client_streams(client_ch)
				.open(Dir::Uni, Default::default())
				.unwrap();
			written.insert(id, (start, bytes));
			backlog.push((id, vec![0; bytes]));
			1
		}
		Source::Media { .. } => 0,
	};
	let mut done = 0;

	loop {
		let now = pair.time;
		if let Source::Media { .. } = workload.source {
			while frame_at(next_frame) <= now && frame_at(next_frame) < end {
				let bytes = workload.source.frame(next_frame);
				let id = pair
					.client_streams(client_ch)
					.open(Dir::Uni, Default::default())
					.expect("stream limit");
				written.insert(id, (now, bytes));
				backlog.push((id, vec![next_frame as u8; bytes]));
				next_frame += 1;
			}
		}
		backlog.retain_mut(|(id, data)| {
			let mut stream = pair.client_send(client_ch, *id);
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

		pair.drive_client();
		pair.drive_server();

		let conn = pair.server_conn_mut(server_ch);
		while let Some(id) = conn.streams().accept(Dir::Uni) {
			read.insert(id, 0);
		}
		read.retain(|&id, bytes| {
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
			let (at, len) = written[&id];
			assert_eq!(*bytes, len);
			let delay = now - at;
			if let Source::Media { .. } = workload.source {
				tracing::debug!(?id, ?delay, len, written = ?(at - start), "frame delivered");
				measured.late += (delay > DEADLINE) as u64;
				measured.delays.push(delay);
			}
			done += 1;
			false
		});

		let finished = match workload.source {
			Source::Bulk { .. } => done == total,
			Source::Media { .. } => now >= drain,
		};
		if finished {
			break;
		}
		let wakeups = [
			pair.client.next_wakeup(),
			pair.server.next_wakeup(),
			matches!(workload.source, Source::Media { .. }).then(|| {
				let next = frame_at(next_frame);
				if next < end { next } else { drain }
			}),
		];
		let next = wakeups.into_iter().flatten().min().expect("the run stalled");
		pair.time = pair.time.max(next);
	}

	if let Source::Media { .. } = workload.source {
		measured.late += next_frame - measured.delays.len() as u64;
	}
	measured.elapsed = pair.time - start;
	measured.delays.sort();
	let client = pair.client_conn_mut(client_ch).stats();
	let server = pair.server_conn_mut(server_ch).stats();
	measured.acks = server.frame_tx.acks - server_before.frame_tx.acks;
	measured.received = client.udp_rx.datagrams - client_before.udp_rx.datagrams;
	measured.sent = client.udp_tx.datagrams - client_before.udp_tx.datagrams;
	measured.ack_frequency = client.frame_tx.ack_frequency;
	if !workload.adaptive {
		assert_eq!(measured.ack_frequency, 0, "baseline sent ACK_FREQUENCY");
	}
	measured.lost = client.path.lost_packets - client_before.path.lost_packets;
	measured.dropped = pair.to_server.bottleneck.take().map_or(0, |b| b.stats.dropped);
	measured
}

/// One seed's run each way
struct Trial {
	adaptive: Measured,
	baseline: Measured,
}

/// Runs `workload` adaptive and as the baseline on each of `seeds`, reporting every run and the
/// means across them
fn compare(label: &str, workload: Workload, seeds: ops::RangeInclusive<u64>) -> Vec<Trial> {
	let _guard = subscribe();
	let trials: Vec<_> = seeds
		.map(|seed| {
			let workload = Workload { seed, ..workload };
			let adaptive = run(Workload {
				adaptive: true,
				..workload
			});
			let baseline = run(Workload {
				adaptive: false,
				..workload
			});
			for (mode, m) in [("adaptive", &adaptive), ("baseline", &baseline)] {
				info!(
					label,
					seed,
					mode,
					acks = m.acks,
					received = m.received,
					sent = m.sent,
					ack_frequency = m.ack_frequency,
					p50 = ?m.percentile(0.5),
					p99 = ?m.percentile(0.99),
					late = m.late,
					elapsed = ?m.elapsed,
					lost = m.lost,
					dropped = m.dropped,
				);
			}
			Trial { adaptive, baseline }
		})
		.collect();
	let mean = |f: &dyn Fn(&Measured) -> f64| {
		let n = trials.len() as f64;
		(
			trials.iter().map(|t| f(&t.adaptive)).sum::<f64>() / n,
			trials.iter().map(|t| f(&t.baseline)).sum::<f64>() / n,
		)
	};
	let (received, baseline_received) = mean(&|m| m.received as f64);
	let (sent, baseline_sent) = mean(&|m| m.sent as f64);
	let (p50, baseline_p50) = mean(&|m| m.percentile(0.5).as_secs_f64() * 1e3);
	let (p99, baseline_p99) = mean(&|m| m.percentile(0.99).as_secs_f64() * 1e3);
	let (elapsed, baseline_elapsed) = mean(&|m| m.elapsed.as_secs_f64());
	let (late, baseline_late) = mean(&|m| m.late as f64);
	info!(
		label,
		seeds = trials.len(),
		received,
		baseline_received,
		received_per_sent = received / sent,
		baseline_received_per_sent = baseline_received / baseline_sent,
		p50_ms = p50,
		baseline_p50_ms = baseline_p50,
		p99_ms = p99,
		baseline_p99_ms = baseline_p99,
		elapsed,
		baseline_elapsed,
		late,
		baseline_late,
		"mean across seeds"
	);
	trials
}

/// 2 Mbit/s video to a 3 Mbit/s, 40 ms path behind `bdps` bandwidth-delay products of queue
fn video(bdps: u32) -> Workload {
	Workload {
		seed: 1,
		latency: Duration::from_millis(20),
		rate: RATE,
		buffer: Some(15_000 * bdps),
		source: Source::VIDEO,
		duration: Duration::from_secs(20),
		adaptive: true,
		congestion: Congestion::Bbr,
	}
}

/// A viewer with ample capacity stays application-limited even during keyframes.
fn fast_video() -> Workload {
	Workload {
		rate: 6_250_000,
		buffer: Some(1_000_000),
		..video(4)
	}
}

/// Halve ACKs even when BBR3 stays in Startup. Allow one maximum ACK delay on
/// p99, but preserve the cold-start tail when the first keyframe spans several flights.
#[test]
fn video_halves_acks() {
	let long = Workload {
		latency: Duration::from_millis(100),
		buffer: Some(300_000),
		..video(4)
	};
	let max_delay = Duration::from_millis(25);
	for (label, workload, allowance) in [
		("video", video(4), max_delay),
		("video 50 Mbit/s", fast_video(), max_delay),
		("video rtt 200ms", long, Duration::ZERO),
	] {
		let trial = &compare(label, workload, 1..=1)[0];
		let (a, b) = (&trial.adaptive, &trial.baseline);
		assert!(a.ack_frequency > 0, "{label} never adapted");
		assert!(
			a.received * 2 <= b.received,
			"{label}: {} ACK packets, {} before",
			a.received,
			b.received
		);
		assert!(a.late <= b.late, "{label}: {} late frames, {} before", a.late, b.late);
		assert!(
			a.percentile(0.99) <= b.percentile(0.99) + allowance,
			"{label}: p99 {:?}, {:?} before",
			a.percentile(0.99),
			b.percentile(0.99)
		);
	}
}

/// 50 packets a second of audio over a 40 ms RTT, a packet every 20 ms, never draws more ACKs
/// than RFC 9000's every other packet: a quarter-RTT delay of 10 ms would acknowledge each.
#[test]
fn sparse_audio_never_doubles_acks() {
	for congestion in [Congestion::Bbr, Congestion::Unlimited] {
		let workload = Workload {
			source: Source::AUDIO,
			buffer: None,
			congestion,
			..video(1)
		};
		for trial in compare("audio", workload, 1..=1) {
			let (a, b) = (&trial.adaptive, &trial.baseline);
			assert!(a.ack_frequency > 0, "no ACK_FREQUENCY was sent");
			assert!(a.acks <= b.acks, "{} ACKs, {} before", a.acks, b.acks);
			assert_eq!(a.delays, b.delays);
			assert_eq!(a.late, 0);
			assert_eq!(b.late, 0);
		}
	}
}

/// A bulk upload into a bufferbloated queue finishes within a round trip as soon, on a fraction of
/// the ACKs
#[test]
fn bulk_keeps_its_rate() {
	let workload = Workload {
		source: Source::Bulk { bytes: 4_000_000 },
		..video(4)
	};
	for trial in compare("bulk", workload, 1..=1) {
		let (a, b) = (&trial.adaptive, &trial.baseline);
		assert!(
			a.received * 2 <= b.received,
			"{} ACK packets, {} before",
			a.received,
			b.received
		);
		assert!(
			a.elapsed <= b.elapsed + 2 * workload.latency,
			"took {:?}, {:?} before",
			a.elapsed,
			b.elapsed
		);
	}
}

/// The sweep the PR measurements cite: video, audio, and bulk across queue depths from one to 16
/// bandwidth-delay products, and round trips from 10 to 200 ms
#[test]
#[ignore = "nightly: just rs quic-sim"]
fn sweep() {
	const SEEDS: ops::RangeInclusive<u64> = 1..=5;
	compare("video 50 Mbit/s", fast_video(), SEEDS);
	// Keyframes larger than the queue, so each loses packets
	let bursty = Workload {
		source: Source::Media {
			bitrate: 250_000,
			fps: FPS,
			keyframe: 80_000,
		},
		..video(1)
	};
	compare("video 80 kB keyframes 1 BDP", bursty, SEEDS);
	for bdps in [1, 4, 16] {
		compare(&format!("video {bdps} BDP"), video(bdps), SEEDS);
		let bulk = Workload {
			source: Source::Bulk { bytes: 4_000_000 },
			..video(bdps)
		};
		compare(&format!("bulk {bdps} BDP"), bulk, SEEDS);
	}
	for latency in [5, 50, 100] {
		let workload = Workload {
			latency: Duration::from_millis(latency),
			buffer: Some(375_000 * latency as u32 / 1000 * 2 * 4),
			..video(4)
		};
		compare(&format!("video rtt {}ms", 2 * latency), workload, SEEDS);
	}
	let audio = Workload {
		source: Source::AUDIO,
		buffer: None,
		..video(1)
	};
	compare("audio", audio, SEEDS);
	let audio = Workload {
		congestion: Congestion::Unlimited,
		..audio
	};
	compare("audio unlimited", audio, SEEDS);
}

/// One run of a 4-BDP workload, for Callgrind to count each side of the comparison:
///
/// `nix run --inputs-from . nixpkgs#valgrind -- --tool=callgrind <kuic test binary> --exact
/// tests::ack_frequency::<name> --ignored`, with the binary from
/// `CARGO_PROFILE_RELEASE_STRIP=none cargo test -p kuic --release --lib --no-run`.
fn once(source: Source, adaptive: bool) {
	run(Workload {
		source,
		adaptive,
		..video(4)
	});
}

#[test]
#[ignore = "nightly: just rs quic-sim"]
fn once_bulk() {
	once(Source::Bulk { bytes: 4_000_000 }, true);
}

#[test]
#[ignore = "nightly: just rs quic-sim"]
fn once_bulk_baseline() {
	once(Source::Bulk { bytes: 4_000_000 }, false);
}

#[test]
#[ignore = "nightly: just rs quic-sim"]
fn once_video() {
	once(Source::VIDEO, true);
}

#[test]
#[ignore = "nightly: just rs quic-sim"]
fn once_video_baseline() {
	once(Source::VIDEO, false);
}
