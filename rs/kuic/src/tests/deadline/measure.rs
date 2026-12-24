//! What a deadline is worth to media, beside no deadline and one the application keeps itself

use std::collections::HashMap;

use super::*;

/// Media bytes per second, 2 Mbit/s
const MEDIA: u64 = 250_000;
/// Media frames per second
const FPS: u64 = 30;
/// Frames per group, half a second, each opening with a keyframe four times the size
const GOP: u64 = 15;
/// How long each run sends for
const RUN: Duration = Duration::from_secs(20);

/// The seeds a table sums over
const SEEDS: ops::RangeInclusive<u64> = 1..=8;

/// What carries the media's deadlines
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Mode {
	/// Nothing: every byte arrives, however late
	Never,
	/// The application, resetting a stream when its deadline passes, as moq-net does itself
	App,
	/// [`send::Stream::set_deadline`], without tail probes
	Deadline,
	/// [`send::Stream::set_deadline`]
	Probe,
}

impl Mode {
	const ALL: [Self; 4] = [Self::Never, Self::App, Self::Deadline, Self::Probe];
}

/// How the media is cut into streams
#[derive(Debug, Clone, Copy)]
enum Source {
	/// A stream per group, newest first, each late once the next has begun for the max delay
	Groups,
	/// A small stream every 100 ms, late the max delay after it is written, so each is a burst's
	/// last packet
	Events,
}

/// A path the media crosses
#[derive(Debug, Clone, Copy)]
struct Profile {
	name: &'static str,
	/// The bottleneck's bytes per second, and the longest it queues before it drops
	bottleneck: Option<(u64, Duration)>,
	/// The bottleneck's rate from [`DROP`] until [`RESTORE`], if it changes
	dropped: Option<u64>,
	/// Whether a CUBIC upload shares the bottleneck, which keeps its queue full to overflowing
	contended: bool,
	/// How often an arrival is overtaken, and by how long at most
	reorder: (f64, Duration),
	/// Random loss, for recovery alone: congestion drops what the bottleneck's queue overflows
	loss: f64,
}

/// One-way
const DELAY: Duration = Duration::from_millis(40);
/// When a rate that drops does so
const DROP: Duration = Duration::from_secs(6);
/// When it comes back
const RESTORE: Duration = Duration::from_secs(12);

const CLEAN: Profile = Profile {
	name: "clean",
	bottleneck: None,
	dropped: None,
	contended: false,
	reorder: (0.0, Duration::ZERO),
	loss: 0.0,
};
/// Three quarters of the media's rate behind a second of queue
const SLOW: Profile = Profile {
	name: "slow",
	bottleneck: Some((MEDIA * 3 / 4, Duration::from_secs(1))),
	..CLEAN
};
/// Room for the media, until it drops to a third of it
const DROPS: Profile = Profile {
	name: "drops",
	bottleneck: Some((MEDIA * 2, Duration::from_millis(500))),
	dropped: Some(MEDIA / 3),
	..CLEAN
};
/// Bufferbloat another flow keeps up
const BLOATED: Profile = Profile {
	name: "bloated",
	bottleneck: Some((MEDIA * 3 / 2, Duration::from_millis(500))),
	contended: true,
	..CLEAN
};
/// As [`BLOATED`], overflowing sooner
const SHALLOW: Profile = Profile {
	name: "shallow",
	bottleneck: Some((MEDIA * 3 / 2, Duration::from_millis(100))),
	contended: true,
	..CLEAN
};
const REORDERED: Profile = Profile {
	name: "reordered",
	reorder: (0.05, Duration::from_millis(30)),
	..CLEAN
};
const LOSSY: Profile = Profile {
	name: "lossy",
	loss: 0.03,
	..CLEAN
};

/// An endless upload beside the media, on a connection of its own
struct Bulk {
	client: ConnectionHandle,
	server: ConnectionHandle,
	stream: StreamId,
}

impl Bulk {
	fn new(pair: &mut Pair) -> Self {
		let mut config = client_config();
		config.transport = cubic_transport();
		let (client, server) = pair.connect_with(config);
		let stream = pair.client_streams(client).open(Dir::Uni, Default::default()).unwrap();
		Self { client, server, stream }
	}

	fn write(&self, pair: &mut Pair) {
		let mut stream = pair.client_send(self.client, self.stream);
		while let Poll::Ready(Ok(_)) = stream.try_write(&mut &[0; 16 << 10][..]) {}
	}

	fn read(&self, pair: &mut Pair) {
		let _ = pair.server_streams(self.server).accept(Dir::Uni);
		let mut recv = pair.server_recv(self.server, self.stream);
		let mut chunks = recv.test_reader();
		while let Poll::Ready(Ok(Some(_))) = chunks.try_next(usize::MAX) {}
	}
}

#[derive(Debug, Default)]
struct Measured {
	/// Each frame's delay from write to its last byte read, sorted, of those that arrived
	delays: Vec<Duration>,
	/// Frames written
	frames: usize,
	/// Frames that arrived within the max delay
	in_time: usize,
	/// Bytes sent again
	retransmitted: u64,
	/// Streams reset, by the application or their deadline
	resets: usize,
	/// Of those, the ones whose every byte had arrived by the deadline
	spurious: usize,
	probes: u64,
	/// Packets sent
	packets: u64,
	immediate_acks: u64,
}

impl Measured {
	fn percentile(&self, p: f64) -> f64 {
		let last = self.delays.len().saturating_sub(1);
		let index = ((self.delays.len() as f64 * p) as usize).min(last);
		self.delays.get(index).map_or(f64::NAN, |d| d.as_secs_f64() * 1e3)
	}

	fn add(&mut self, other: Self) {
		self.delays.extend(other.delays);
		self.delays.sort_unstable();
		self.frames += other.frames;
		self.in_time += other.in_time;
		self.retransmitted += other.retransmitted;
		self.resets += other.resets;
		self.spurious += other.spurious;
		self.probes += other.probes;
		self.packets += other.packets;
		self.immediate_acks += other.immediate_acks;
	}
}

/// A stream of the run, from both ends
struct Track {
	/// Where each frame ends, and when it was written
	frames: Vec<(u64, Instant)>,
	/// Written bytes the send window has yet to take
	backlog: usize,
	/// Whether no frame follows
	complete: bool,
	finished: bool,
	deadline: Option<Instant>,
	reset: bool,
	read: u64,
	read_at: Instant,
	arrived: usize,
	ended: bool,
}

fn run(profile: &Profile, source: Source, mode: Mode, max_delay: Duration, seed: u64) -> Measured {
	entropy::reseed(seed);
	TAIL_PROBES.set(mode == Mode::Probe);
	let mut config = server_config();
	config.transport.limits.max_streams = NonZeroU64::new(1 << 16);
	let mut pair = Pair::new(Default::default(), config);
	pair.latency = DELAY;
	let (client_ch, server_ch) = pair.connect();
	let bulk = profile.contended.then(|| Bulk::new(&mut pair));
	pair.to_server.bottleneck = profile.bottleneck.map(|(rate, queue)| Bottleneck::timed(rate, queue));
	(pair.to_server.reorder, pair.to_server.reorder_delay) = profile.reorder;
	pair.to_server.loss = profile.loss;

	let start = pair.time;
	let end = start.saturating_add(RUN);
	let drain = end.saturating_add(4 * max_delay);
	let before = pair.client_conn_mut(client_ch).stats();
	let retransmitted = crate::sim::retransmitted_stream_bytes();
	let (interval, gop) = match source {
		Source::Groups => (Duration::from_secs(1) / FPS as u32, GOP),
		Source::Events => (Duration::from_millis(100), 1),
	};
	let mut measured = Measured::default();
	let mut tracks: HashMap<StreamId, Track> = HashMap::new();
	let mut current = None;
	let mut frame = 0u64;
	let at = |frame: u64| start.saturating_add(frame as u32 * interval);
	let chunk = vec![0; 64 << 10];
	let mut steps = match (profile.bottleneck, profile.dropped) {
		(Some((rate, _)), Some(dropped)) => vec![(RESTORE, rate), (DROP, dropped)],
		_ => Vec::new(),
	};
	loop {
		let now = pair.time;
		if let Some((_, rate)) = steps.pop_if(|&mut (at, _)| start.saturating_add(at) <= now) {
			pair.to_server.bottleneck.as_mut().unwrap().set_rate(rate);
		}
		if let Some(bulk) = &bulk {
			bulk.write(&mut pair);
		}
		while at(frame) <= now && at(frame) < end {
			let written = at(frame);
			let late = written.saturating_add(max_delay);
			if frame.is_multiple_of(gop) {
				let options = send::Options {
					priority: frame as i64,
					..Default::default()
				};
				let id = pair.client_streams(client_ch).open(Dir::Uni, options).unwrap();
				if let Some(prior) = current.replace(id) {
					let track = tracks.get_mut(&prior).unwrap();
					track.complete = true;
					track.deadline.get_or_insert(late);
				}
				tracks.insert(
					id,
					Track {
						frames: Vec::new(),
						backlog: 0,
						complete: false,
						finished: false,
						deadline: matches!(source, Source::Events).then_some(late),
						reset: false,
						read: 0,
						read_at: written,
						arrived: 0,
						ended: false,
					},
				);
			}
			let track = tracks.get_mut(&current.unwrap()).unwrap();
			let average = (MEDIA / FPS) as usize;
			let size = match source {
				Source::Events => 200,
				Source::Groups if frame.is_multiple_of(gop) => 4 * average,
				Source::Groups => average * (GOP as usize - 4) / (GOP as usize - 1),
			};
			let from = track.frames.last().map_or(0, |&(end, _)| end);
			track.frames.push((from + size as u64, written));
			track.backlog += size;
			track.complete |= gop == 1;
			measured.frames += 1;
			frame += 1;
		}
		for (&id, track) in &mut tracks {
			if track.reset {
				continue;
			}
			if let Some(at) = track.deadline {
				match mode {
					Mode::Never => {}
					Mode::App if at <= now => {
						// A stream the peer has whole is already gone
						track.reset = pair.client_send(client_ch, id).reset(CODE).is_ok();
						continue;
					}
					Mode::App => {}
					Mode::Deadline | Mode::Probe => {
						let deadline = send::Deadline::new(at, CODE);
						// As above, and once it was given up
						let _ = pair.client_send(client_ch, id).set_deadline(Some(deadline));
					}
				}
			}
			let mut send = pair.client_send(client_ch, id);
			while track.backlog > 0 {
				match send.try_write(&mut &chunk[..track.backlog.min(chunk.len())]) {
					Poll::Ready(Ok(n)) => track.backlog -= n,
					Poll::Ready(Err(send::Error::Stopped(CODE))) => {
						track.reset = true;
						break;
					}
					Poll::Ready(Err(error)) => panic!("write: {error}"),
					Poll::Pending => break,
				}
			}
			if track.complete && track.backlog == 0 && !track.finished && !track.reset {
				// One given up since tells its writer the same
				let _ = send.finish();
				track.finished = true;
			}
		}

		pair.drive_client();
		pair.drive_server();

		if let Some(bulk) = &bulk {
			bulk.read(&mut pair);
		}
		while pair.server_streams(server_ch).accept(Dir::Uni).is_some() {}
		for (&id, track) in &mut tracks {
			if track.ended {
				continue;
			}
			let mut recv = pair.server_recv(server_ch, id);
			let mut chunks = recv.test_reader();
			loop {
				match chunks.try_next(usize::MAX) {
					Poll::Ready(Ok(Some(chunk))) => {
						track.read += chunk.len() as u64;
						track.read_at = now;
					}
					Poll::Ready(Ok(None)) => {
						track.ended = true;
						break;
					}
					Poll::Ready(Err(recv::Error::Reset(_))) => {
						track.ended = true;
						track.reset = true;
						break;
					}
					Poll::Ready(Err(_)) | Poll::Pending => break,
				}
			}
			while let Some(&(end, written)) = track.frames.get(track.arrived)
				&& end <= track.read
			{
				track.arrived += 1;
				measured.delays.push(now - written);
				measured.in_time += usize::from(now - written <= max_delay);
			}
		}
		if now >= drain {
			break;
		}
		let deadlines = tracks
			.values()
			.filter(|track| mode == Mode::App && !track.reset)
			.filter_map(|track| track.deadline)
			.filter(|&at| at > now)
			.min();
		let next = at(frame);
		let next = [
			pair.client.next_wakeup(),
			pair.server.next_wakeup(),
			Some(if next < end { next } else { drain }),
			deadlines,
			steps.last().map(|&(at, _)| start.saturating_add(at)),
		];
		pair.time = pair.time.max(next.into_iter().flatten().min().unwrap());
	}
	TAIL_PROBES.set(true);
	for track in tracks.values().filter(|track| track.reset) {
		measured.resets += 1;
		let whole = track.complete && track.backlog == 0 && track.arrived == track.frames.len();
		measured.spurious += usize::from(whole && track.deadline.is_some_and(|at| track.read_at <= at));
	}
	let after = pair.client_conn_mut(client_ch).stats();
	measured.retransmitted = crate::sim::retransmitted_stream_bytes() - retransmitted;
	measured.probes = after.deadline.probes;
	measured.packets = after.path.sent_packets - before.path.sent_packets;
	measured.immediate_acks = after.frame_tx.immediate_ack - before.frame_tx.immediate_ack;
	measured.delays.sort();
	measured
}

/// Every source and max delay over `profile` under each mode, summed over [`SEEDS`]
fn media(profile: Profile) {
	println!(
		"{:<10} {:<7} {:>5} {:<9} {:>8} {:>8} {:>8} {:>8} {:>8} {:>9} {:>7} {:>8} {:>7} {:>8} {:>7}",
		"path",
		"source",
		"max",
		"mode",
		"in time",
		"arrived",
		"p50 ms",
		"p95 ms",
		"p99 ms",
		"resent B",
		"resets",
		"spurious",
		"probes",
		"packets",
		"imm ack",
	);
	for source in [Source::Groups, Source::Events] {
		for max_delay in [150, 300, 600].map(Duration::from_millis) {
			for mode in Mode::ALL {
				let mut total = Measured::default();
				for seed in SEEDS {
					total.add(run(&profile, source, mode, max_delay, seed));
				}
				println!(
					"{:<10} {:<7} {:>5} {:<9} {:>7.2}% {:>7.2}% {:>8.1} {:>8.1} {:>8.1} {:>9} {:>7} {:>8} {:>7} {:>8} {:>7}",
					profile.name,
					format!("{source:?}"),
					max_delay.as_millis(),
					format!("{mode:?}"),
					100.0 * total.in_time as f64 / total.frames as f64,
					100.0 * total.delays.len() as f64 / total.frames as f64,
					total.percentile(0.5),
					total.percentile(0.95),
					total.percentile(0.99),
					total.retransmitted,
					total.resets,
					total.spurious,
					total.probes,
					total.packets,
					total.immediate_acks,
				);
			}
		}
	}
}

/// The merge gate's short case: through a rate drop to below the media's, deadlines get more of it
/// there in time and cut its tail, and reset nothing that had arrived in time.
#[test]
fn a_rate_drop() {
	let max_delay = Duration::from_millis(300);
	let [never, deadline] = [Mode::Never, Mode::Probe].map(|mode| run(&DROPS, Source::Groups, mode, max_delay, 1));
	assert!(
		deadline.in_time > never.in_time,
		"{} > {}",
		deadline.in_time,
		never.in_time
	);
	assert!(deadline.percentile(0.99) < never.percentile(0.99) / 2.0);
	assert!(deadline.resets > 0);
	assert_eq!(deadline.spurious, 0);
}

/// [`media`] over each profile, as a test of its own so they run at once
macro_rules! tables {
	($($name:ident: $profile:expr;)*) => {$(
		#[test]
		#[ignore = "a table for `just rs quic-sim`"]
		fn $name() {
			media($profile);
		}
	)*};
}

tables! {
	media_clean: CLEAN;
	media_slow: SLOW;
	media_drops: DROPS;
	media_bloated: BLOATED;
	media_shallow: SHALLOW;
	media_reordered: REORDERED;
	media_lossy: LOSSY;
}

/// How well each estimate of when a packet sent now arrives judges a deadline: half the fastest
/// round trip, as a stream's deadline does, with the queue the latest round trip or the peer's
/// latest receive timestamp shows added, or half the smoothed round trip
///
/// A packet given up that would have made its deadline is lost media, and one sent that missed it
/// is only wasted bytes, so an estimate earns its place by avoiding the second without the first.
#[test]
#[ignore = "a table for `just rs quic-sim`"]
fn estimates() {
	use super::super::receive_ts::{Recorder, pair_with};

	println!(
		"{:<10} {:<12} {:>6} {:>12} {:>9}",
		"path", "estimate", "left", "given up", "late"
	);
	for profile in [SLOW, DROPS, BLOATED, SHALLOW] {
		let mut wrong = [[(0usize, 0usize); 4]; 4];
		let lefts = [75, 150, 300, 600].map(Duration::from_millis);
		let mut judged = 0;
		for seed in SEEDS {
			entropy::reseed(seed);
			let recorder = Recorder::new(MEDIA);
			let (mut pair, client_ch, server_ch) = pair_with(&recorder, Some(32), None);
			pair.latency = DELAY;
			let bulk = profile.contended.then(|| Bulk::new(&mut pair));
			let (rate, queue) = profile.bottleneck.unwrap();
			pair.to_server.bottleneck = Some(Bottleneck::timed(rate, queue));
			let start = pair.time;
			let media = Bulk {
				client: client_ch,
				server: server_ch,
				stream: pair
					.client_streams(client_ch)
					.open(Dir::Uni, Default::default())
					.unwrap(),
			};
			let mut steps = match profile.dropped {
				Some(dropped) => vec![(RESTORE, rate), (DROP, dropped)],
				None => Vec::new(),
			};
			while pair.time < start.saturating_add(RUN) {
				let now = pair.time;
				if let Some((_, rate)) = steps.pop_if(|&mut (at, _)| start.saturating_add(at) <= now) {
					pair.to_server.bottleneck.as_mut().unwrap().set_rate(rate);
				}
				for flow in bulk.iter().chain([&media]) {
					flow.write(&mut pair);
				}
				pair.drive_client();
				pair.drive_server();
				for flow in bulk.iter().chain([&media]) {
					flow.read(&mut pair);
				}
				let next = [pair.client.next_wakeup(), pair.server.next_wakeup()];
				pair.time = pair.time.max(next.into_iter().flatten().min().unwrap());
			}

			let log = recorder.log.lock().unwrap();
			let first = log[0].sent;
			let offset = |a: &receive_ts::Acked| {
				a.received
					.map(|at| at.as_nanos() as i128 - (a.sent - first).as_nanos() as i128)
			};
			// The path delays an unqueued packet by exactly `DELAY`, which the log's fastest shows
			let fastest = log.iter().filter_map(offset).min().unwrap();
			let sends: BTreeMap<Instant, i128> = log
				.iter()
				.filter(|a| a.sent >= start)
				.filter_map(|a| Some((a.sent, offset(a)? - fastest)))
				.collect();
			let mut acks = log.iter().peekable();
			let (mut min_rtt, mut latest, mut smoothed) = (Duration::MAX, Duration::ZERO, None::<Duration>);
			let (mut min_offset, mut last_offset) = (i128::MAX, 0);
			for (&sent, &queued) in &sends {
				while let Some(ack) = acks.next_if(|a| a.acked <= sent) {
					if let Some(offset) = offset(ack) {
						min_offset = min_offset.min(offset);
						last_offset = offset;
					}
					if ack.newest {
						latest = ack.acked - ack.sent;
						min_rtt = min_rtt.min(latest);
						smoothed = Some(smoothed.map_or(latest, |smoothed| (7 * smoothed + latest) / 8));
					}
				}
				if min_offset == i128::MAX || min_rtt == Duration::MAX {
					continue;
				}
				judged += 1;
				let actual = DELAY + Duration::from_nanos(queued as u64);
				let estimates = [
					min_rtt / 2,
					smoothed.unwrap() / 2,
					min_rtt / 2 + (latest - min_rtt),
					min_rtt / 2 + Duration::from_nanos((last_offset - min_offset) as u64),
				];
				for (estimate, wrong) in estimates.into_iter().zip(&mut wrong) {
					for (left, (given_up, late)) in lefts.into_iter().zip(wrong) {
						*given_up += usize::from(estimate > left && actual <= left);
						*late += usize::from(estimate <= left && actual > left);
					}
				}
			}
		}
		for (name, wrong) in ["min rtt", "smoothed rtt", "latest rtt", "receive time"]
			.into_iter()
			.zip(wrong)
		{
			for (left, (given_up, late)) in lefts.into_iter().zip(wrong) {
				let percent = |n: usize| 100.0 * n as f64 / judged as f64;
				println!(
					"{:<10} {:<12} {:>6} {:>11.2}% {:>8.2}%",
					profile.name,
					name,
					left.as_millis(),
					percent(given_up),
					percent(late),
				);
			}
		}
	}
}
