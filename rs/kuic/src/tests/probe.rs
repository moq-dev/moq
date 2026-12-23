//! Native bandwidth probing ([`Connection::set_probe_target`]): an application-limited media
//! sender raises its estimate toward a target over a seeded bottleneck that steps its rate.
//!
//! Every run sends the same media trace over the same path twice, once probing and once not,
//! so the probe is judged against a baseline that differs only in the target. The probing runs
//! are held to the budgets below, which were set before the probe was tuned. The merge gate runs
//! the short cases on one seed; the `#[ignore]`d acceptance suite runs nightly in release with
//! `just rs quic-sim`, holding each budget on the mean across [`SEEDS`], since one seed's outcome
//! beside a competing upload is a coin flip. Each seed also draws when its media starts, up to a
//! frame interval after the handshake, any warmup, and the competing upload's start, so that mean
//! carries no bias from one timing alignment shared by every seed.
//!
//! The same media trace without a target also checks keyframe delivery deadlines, and two
//! nightly guards hold KBR's live-media wins against a control without them: the
//! application-limited ProbeRTT skip on a borderline stream, and the probe reopening a simulcast
//! ladder's top rung.

use std::collections::HashMap;
use std::sync::atomic::{AtomicU64, Ordering};

use rand::{RngExt, SeedableRng};
use rand_pcg::Pcg32;

use super::*;
use crate::congestion::{bbr3, cubic, gcc};

/// The media's usual bitrate, 2 Mbit/s, which the probe has to see past
const MEDIA: u64 = 250_000;
/// The rate the session wants, 4 Mbit/s
const TARGET: u64 = 500_000;
const FPS: u64 = 30;
/// Frames per group, each group on its own stream: a keyframe every two seconds
const GOP: u64 = 60;
/// How long a frame may take to arrive and still be played
const DEADLINE: Duration = Duration::from_millis(400);
/// How long after its last frame a group not yet acknowledged is reset as expired
const EXPIRY: Duration = Duration::from_secs(1);

/// Overhead budget: redundant bytes per unique media byte
const OVERHEAD: f64 = 0.10;
/// Deadline budget: frames past [`DEADLINE`] beyond the baseline's, per frame sent
const LATE: f64 = 0.005;
/// Fairness budget: the share of its baseline goodput a competing upload keeps
const FAIRNESS: f64 = 0.9;
/// Rise budget: how soon after the path opens up the estimate reaches the target
const RISE: Duration = Duration::from_secs(5);
/// Fall budget: how soon after the path drops the estimate comes within the ProbeBW_UP gain of
/// it: two cycles of BBR3's max-bw window, each waiting at most 3s to probe, plus the probe's
/// rounds and a ProbeRTT
const FALL: Duration = Duration::from_secs(8);

/// The seeds the acceptance suite runs each scenario over, probing and as the baseline
const SEEDS: ops::RangeInclusive<u64> = 1..=8;
/// The seeds for a competing upload, whose loss-driven sharing spreads one seed's late frames
/// wider than the deadline budget, so eight seeds' mean decides the budget by seed alone
const COMPETING_SEEDS: ops::RangeInclusive<u64> = 1..=32;
/// The seed the merge gate runs
const GATE: ops::RangeInclusive<u64> = 1..=1;

/// The congestion controller of a bulk upload sharing the bottleneck
#[derive(Clone, Copy)]
enum Upload {
	Cubic,
	/// Plain BBR3, seeded from the run's seed, as the media's own controller is
	Bbr,
}

/// The simulcast ladder in bytes per second, as `bench/cc-sim` climbs it: 250 kbit/s, 1, 2.5, and
/// 4 Mbit/s
const LADDER: [u64; 4] = [31_250, 125_000, 312_500, 500_000];
/// How often a simulcast sender picks a rung
const PICK: Duration = Duration::from_millis(500);
/// A simulcast sender leaves its rung only once the estimate falls below this share of it, so an
/// application-limited estimate at the rung's own rate does not flap
const HYSTERESIS: f64 = 0.85;
/// How long a simulcast sender holds the top rung before trusting the estimate, which measured
/// only the handshake at first
const HOLD: Duration = Duration::from_secs(5);

/// The bytes of frame `index` of a group of `media` bytes per second in `scenario`'s trace
fn frame_size(scenario: &Scenario, media: u64, index: u64) -> u64 {
	let group = media * GOP / FPS;
	let keyframe = scenario.keyframe.max(group / GOP);
	match index {
		0 => keyframe,
		_ => (group - keyframe) / (GOP - 1),
	}
}

/// The media's bitrate
#[derive(Clone, Copy)]
enum Media {
	/// A constant bitrate, in bytes per second
	Constant(u64),
	/// A viewer switching from one bitrate to a lower one at an instant, its keyframes a second
	/// apart.
	Switch { at: Duration, from: u64, to: u64 },
	/// A simulcast sender picking a [`LADDER`] rung from the estimate, each switch starting a group
	Ladder,
}

/// The congestion controller the media's connection runs
#[derive(Clone, Copy)]
enum Congestion {
	/// KBR: BBR3 with the RTT step-down
	Kbr,
	/// KBR entering every due ProbeRTT, as the draft does: the control for its skip
	KbrNoProbeRttSkip,
	/// BBR3 with the delay bound, reading the receive timestamps it asks for
	DelayBound,
	/// GCC, reading the receive timestamps it asks for
	Gcc,
}

/// One run's network and workload
#[derive(Clone)]
struct Scenario {
	/// Seeds the run's entropy and, from its own generator, the media's start offset
	seed: u64,
	/// One-way propagation delay
	latency: Duration,
	/// The bottleneck's rate from each instant on, the first at the start
	rates: Vec<(Duration, u64)>,
	/// The bottleneck queue in bytes
	buffer: u32,
	/// The bottleneck queue in time instead, as moq-shaper bounds it
	queue: Option<Duration>,
	/// The bytes the bottleneck lets through at line rate after an idle spell
	burst: u32,
	/// The probe target; zero for the baseline
	target: u64,
	media: Media,
	/// Each group's first frame in bytes; at most the average frame for a constant bitrate
	keyframe: u64,
	duration: Duration,
	/// When the media pauses and resumes
	idle: Option<(Duration, Duration)>,
	/// A bulk upload sharing the bottleneck
	competitor: Option<Upload>,
	/// The receiver's connection window, to limit the sender by credit
	receive_window: Option<u32>,
	/// The ACK frequency the sender requests: ack-eliciting packets per ACK
	ack_threshold: Option<u32>,
	/// Bytes of bulk upload before the media starts, to learn the path's rate first
	warmup: usize,
	/// The media's congestion controller
	congestion: Congestion,
}

impl Default for Scenario {
	fn default() -> Self {
		Self {
			seed: 1,
			latency: Duration::from_millis(20),
			rates: vec![(Duration::ZERO, 375_000)],
			buffer: 75_000,
			queue: None,
			burst: 0,
			target: TARGET,
			media: Media::Constant(MEDIA),
			keyframe: 50_000,
			duration: Duration::from_secs(30),
			idle: None,
			competitor: None,
			receive_window: None,
			ack_threshold: None,
			warmup: 0,
			congestion: Congestion::Kbr,
		}
	}
}

/// What a run measured
#[derive(Debug, Default)]
struct Outcome {
	/// The sender's state every 100ms from the media's start
	samples: Vec<Sample>,
	frames: u64,
	/// Frames that arrived later than [`DEADLINE`], or not at all once it passed; one still inside
	/// it as the run ends counts as neither
	late: u64,
	/// Each delivered frame's delay, sorted
	delays: Vec<Duration>,
	/// Media bytes written
	unique: u64,
	/// Bytes of probe packets
	redundant: u64,
	/// UDP payload bytes the media connection sent
	wire: u64,
	queue: QueueStats,
	/// The competing upload's bytes delivered
	competitor: u64,
	/// Groups reset as expired
	expired: u64,
	/// Samples taken while the controller allowed a probe
	probing: u64,
	/// The most media bytes written and not yet read at a sample: the sender's backlog plus
	/// what is in flight
	unread: u64,
	/// ProbeRTT entries, for a BBR3 sender
	probe_rtt: Option<u64>,
	/// Each [`LADDER`] rung a simulcast sender picked, from the media's start
	picks: Vec<(Duration, usize)>,
}

/// The sender's state at one instant
#[derive(Debug, Clone, Copy)]
struct Sample {
	/// Since the media's start
	at: Duration,
	/// The bandwidth estimate, in bytes per second
	estimate: u64,
	/// Probe bytes sent so far
	redundant: u64,
}

impl Outcome {
	/// The last sample at or before `at`
	fn at(&self, at: Duration) -> Sample {
		*self
			.samples
			.iter()
			.take_while(|sample| sample.at <= at)
			.last()
			.expect("sampled")
	}

	/// The first instant in `range` the estimate meets `pred`
	fn first(&self, range: ops::Range<Duration>, pred: impl Fn(u64) -> bool) -> Option<Duration> {
		self.samples
			.iter()
			.find(|sample| range.contains(&sample.at) && pred(sample.estimate))
			.map(|sample| sample.at)
	}

	/// How soon after `from` the estimate reaches `target`, if it ever does
	fn rise(&self, from: Duration, target: u64) -> Option<Duration> {
		self.first(from..Duration::MAX, |estimate| estimate >= target)
			.map(|reached| reached - from)
	}

	/// The rung a simulcast sender last picked before `at`
	fn rung_before(&self, at: Duration) -> Option<usize> {
		self.picks
			.iter()
			.rev()
			.find(|&&(picked, _)| picked < at)
			.map(|&(_, rung)| rung)
	}

	/// How soon after `from` a simulcast sender first picked a rung meeting `pred`
	fn picked(&self, from: Duration, pred: impl Fn(usize) -> bool) -> Option<Duration> {
		self.picks
			.iter()
			.find(|&&(at, rung)| at >= from && pred(rung))
			.map(|&(at, _)| at - from)
	}

	fn percentile(&self, p: f64) -> Duration {
		self.delays
			.get(((self.delays.len() as f64 * p) as usize).min(self.delays.len().saturating_sub(1)))
			.copied()
			.unwrap_or_default()
	}

	fn report(&self, label: &str) {
		let estimates = self
			.samples
			.iter()
			.step_by(10)
			.map(|sample| {
				let mbps = sample.estimate as f64 * 8.0 / 1e6;
				format!("{}s:{mbps:.2}", sample.at.as_secs())
			})
			.collect::<Vec<_>>()
			.join(" ");
		info!(
			label,
			frames = self.frames,
			late = self.late,
			p50 = ?self.percentile(0.5),
			p99 = ?self.percentile(0.99),
			max = ?self.delays.last(),
			unique = self.unique,
			redundant = self.redundant,
			overhead = self.redundant as f64 / self.unique.max(1) as f64,
			wire = self.wire,
			mean_queue = ?self.queue.mean_delay(),
			max_queue = ?self.queue.max_delay,
			dropped = self.queue.dropped,
			competitor = self.competitor,
			expired = self.expired,
			probing = self.probing,
			unread = self.unread,
			probe_rtt = ?self.probe_rtt,
			"Mbit/s {estimates}"
		);
	}
}

/// A group the sender has opened
struct Group {
	id: StreamId,
	/// Its bitrate
	media: u64,
	/// The trace's frame number it opened at
	first: u64,
	/// When its last frame was written, once it was
	ended: Option<Instant>,
	/// When it was reset as expired
	reset: Option<Instant>,
	/// When each of its frames was written
	written: Vec<Instant>,
	/// Frame bytes written that the stream had no credit for yet
	backlog: Vec<u8>,
	finished: bool,
}

/// A group the receiver is reading
#[derive(Default)]
struct Reading {
	read: u64,
	/// The next frame to complete
	frame: u64,
	done: bool,
}

fn run(scenario: &Scenario) -> Outcome {
	// Each run's packet trace is about 30 MB, so `RUST_LOG=trace` is slow here; what it measured
	// is reported once it returns
	let _guard = subscribe();
	entropy::reseed(scenario.seed);
	let mut server_transport = transport::Config::default();
	if let Some(window) = scenario.receive_window {
		server_transport.limits.receive_window = NonZeroU64::new(window.into());
		server_transport.limits.stream_receive_window = NonZeroU64::new(window.into());
	}
	server_transport.limits.max_streams = NonZeroU64::new(1000);
	let mut server_config = server_config();
	server_config.transport = server_transport;
	let mut pair = Pair::new(Default::default(), server_config);
	pair.latency = scenario.latency;

	let mut transport = transport::Config::default();
	if let Some(threshold) = scenario.ack_threshold {
		let ack = transport::ack_frequency::Config {
			ack_eliciting_threshold: threshold.into(),
			max_ack_delay: Some(Duration::from_millis(25)),
			..transport::ack_frequency::Config::default()
		};
		transport.ack_frequency = Some(ack);
	}
	let probe_rtt = Arc::new(AtomicU64::new(0));
	match scenario.congestion {
		Congestion::Kbr | Congestion::KbrNoProbeRttSkip => {
			let mut kbr = bbr3::Config::kbr();
			kbr.probe_rtt_skip(matches!(scenario.congestion, Congestion::Kbr))
				.probe_rtt_entries(probe_rtt.clone());
			transport.congestion = Arc::new(kbr);
		}
		Congestion::DelayBound => {
			let mut bbr = bbr3::Config::default();
			bbr.delay_bound(true).probe_rtt_entries(probe_rtt.clone());
			transport.congestion = Arc::new(bbr);
			transport.receive_timestamps = NonZeroU32::new(32);
			// Multipath refuses a client's receive timestamps until per-path ones land
			one_path(&mut transport);
		}
		Congestion::Gcc => {
			transport.congestion = Arc::new(gcc::Config::default());
			transport.receive_timestamps = NonZeroU32::new(32);
			one_path(&mut transport);
		}
	}
	let mut config = client_config();
	config.transport = transport;
	let (client_ch, server_ch) = pair.connect_with(config);
	let competitor = scenario.competitor.map(|upload| {
		let congestion: Arc<dyn crate::congestion::Factory + Send + Sync> = match upload {
			Upload::Cubic => Arc::new(cubic::Config::default()),
			Upload::Bbr => Arc::new(bbr3::Config::default()),
		};
		let mut config = client_config();
		config.transport = transport::Config {
			congestion,
			..transport::Config::default()
		};
		pair.connect_with(config)
	});

	let (_, first) = scenario.rates[0];
	let bottleneck = match scenario.queue {
		Some(queue) => Bottleneck::timed(first, queue),
		None => Bottleneck::new(first, scenario.buffer, false),
	};
	pair.to_server.bottleneck = Some(bottleneck.with_burst(scenario.burst));
	pair.client_conn_mut(client_ch).set_probe_target(scenario.target);

	if scenario.warmup > 0 {
		super::upload(&mut pair, client_ch, server_ch, scenario.warmup, |_| {});
	}

	// The seed delays the media up to a frame interval past the handshake, any warmup, and the
	// competing upload's start. Its own generator leaves the run's other draws as they were.
	let offset = Pcg32::seed_from_u64(scenario.seed).random_range(Duration::ZERO..Duration::from_secs(1) / FPS as u32);
	let start = pair.time.saturating_add(offset);
	let end = start.saturating_add(scenario.duration);
	let mut outcome = Outcome::default();
	let mut groups: Vec<Group> = Vec::new();
	let mut readings: HashMap<StreamId, Reading> = HashMap::new();
	let mut next_frame = 0u64;
	let mut next_sample = start;
	let mut next_rate = 1;
	let mut rung = LADDER.len() - 1;
	let mut next_pick = start.saturating_add(HOLD);
	let mut competing = competitor.map(|(client, server)| {
		let id = pair.client_streams(client).open(Dir::Uni, Default::default()).unwrap();
		(client, server, id, None::<StreamId>)
	});

	loop {
		let now = pair.time;
		if next_rate < scenario.rates.len() && now >= start.saturating_add(scenario.rates[next_rate].0) {
			let rate = scenario.rates[next_rate].1;
			pair.to_server.bottleneck.as_mut().unwrap().set_rate(rate);
			next_rate += 1;
		}

		if matches!(scenario.media, Media::Ladder) && now >= next_pick {
			let estimate = pair
				.client_conn_mut(client_ch)
				.stats()
				.path
				.bandwidth_estimate
				.unwrap_or(0);
			let fits = LADDER.iter().rposition(|&r| r <= estimate).unwrap_or(0);
			if fits > rung || (LADDER[rung] as f64) * HYSTERESIS > estimate as f64 {
				rung = fits;
			}
			outcome.picks.push((now - start, rung));
			next_pick = next_pick.saturating_add(PICK);
		}
		let media = match scenario.media {
			Media::Constant(rate) => rate,
			Media::Switch { at, from, .. } if now - start < at => from,
			Media::Switch { to, .. } => to,
			Media::Ladder => LADDER[rung],
		};

		// Write every frame that is due
		let frame_at = |n: u64| start.saturating_add(Duration::from_nanos(n * 1_000_000_000 / FPS));
		while frame_at(next_frame) <= now && frame_at(next_frame) < end {
			let at = frame_at(next_frame) - start;
			let paused = scenario.idle.is_some_and(|(from, until)| at >= from && at < until);
			if !paused {
				outcome.unique += write_frame(&mut pair, client_ch, &mut groups, scenario, media, next_frame, now);
				outcome.frames += 1;
			}
			next_frame += 1;
		}
		expire(&mut pair, client_ch, &mut groups, now, &mut outcome);
		flush(&mut pair, client_ch, &mut groups);

		if let Some((client, _, id, _)) = &competing {
			let mut stream = pair.client_send(*client, *id);
			while matches!(stream.try_write(&mut &[0; 16_384][..]), Poll::Ready(Ok(_))) {}
		}

		pair.drive_client();
		pair.drive_server();

		receive(
			&mut pair,
			server_ch,
			scenario,
			&mut readings,
			&groups,
			now,
			&mut outcome,
		);
		if let Some((_, server, _, recv)) = &mut competing {
			if recv.is_none() {
				*recv = pair.server_streams(*server).accept(Dir::Uni);
			}
			if let Some(id) = *recv {
				let mut stream = pair.server_recv(*server, id);
				let mut chunks = stream.test_reader();
				while let Poll::Ready(Ok(Some(chunk))) = chunks.try_next(usize::MAX) {
					outcome.competitor += chunk.len() as u64;
				}
			}
		}

		// No probe resends a group's data once it is reset
		let conn = pair.client_conn_mut(client_ch);
		for (sent, id) in conn.bandwidth_probes_in_flight() {
			let group = groups.iter().find(|g| g.id == id).unwrap();
			assert!(
				group.reset.is_none_or(|reset| sent < reset),
				"resent stream {id} at {sent:?} after its reset"
			);
		}

		if now >= next_sample {
			let estimate = conn.stats().path.bandwidth_estimate.unwrap_or(0);
			outcome.probing += conn.congestion_state().metrics().probe_inflight.is_some() as u64;
			let read: u64 = readings.values().map(|r| r.read).sum();
			outcome.unread = outcome.unread.max(outcome.unique - read);
			outcome.samples.push(Sample {
				at: now - start,
				estimate,
				redundant: conn.stats().path.sent_bandwidth_probe_bytes,
			});
			next_sample = next_sample.saturating_add(Duration::from_millis(100));
		}
		if now >= end {
			break;
		}

		let wakeups = [
			pair.client.next_wakeup(),
			pair.server.next_wakeup(),
			Some(frame_at(next_frame)),
			Some(next_sample),
			matches!(scenario.media, Media::Ladder).then_some(next_pick),
			scenario.rates.get(next_rate).map(|&(at, _)| start.saturating_add(at)),
		];
		let next = wakeups.into_iter().flatten().min().unwrap();
		pair.time = pair.time.max(next);
	}

	// Frames still missing count as late once their deadline passed; one still inside it as the
	// run ends has missed nothing yet
	for group in &groups {
		let completed = readings.get(&group.id).map_or(0, |r| r.frame) as usize;
		let missed = group.written.iter().skip(completed);
		outcome.late += missed.filter(|&&at| at.saturating_add(DEADLINE) <= pair.time).count() as u64;
	}
	outcome.delays.sort();
	let stats = pair.client_conn_mut(client_ch).stats();
	outcome.redundant = stats.path.sent_bandwidth_probe_bytes;
	outcome.wire = stats.udp_tx.bytes;
	outcome.queue = pair.to_server.bottleneck.take().unwrap().stats;
	outcome.probe_rtt = match scenario.congestion {
		Congestion::Gcc => None,
		_ => Some(probe_rtt.load(Ordering::Relaxed)),
	};
	outcome
}

/// Write frame `n` of the trace at `media` bytes per second, returning its size. A group's stream
/// opens on a keyframe at the group boundary or when the bitrate switches rendition.
fn write_frame(
	pair: &mut Pair,
	ch: ConnectionHandle,
	groups: &mut Vec<Group>,
	scenario: &Scenario,
	media: u64,
	n: u64,
	now: Instant,
) -> u64 {
	let gop = if matches!(scenario.media, Media::Switch { .. }) {
		FPS
	} else {
		GOP
	};
	if groups.last().is_none_or(|g| n - g.first >= gop || g.media != media) {
		if let Some(group) = groups.last_mut() {
			group.ended.get_or_insert(now);
		}
		let sequence = groups.len() as i64;
		let id = pair
			.client_streams(ch)
			.open(
				Dir::Uni,
				send::Options {
					group: None,
					priority: sequence,
				},
			)
			.expect("stream limit");
		groups.push(Group {
			id,
			media,
			first: n,
			ended: None,
			reset: None,
			written: Vec::new(),
			backlog: Vec::new(),
			finished: false,
		});
	}
	let group = groups.last_mut().unwrap();
	let size = frame_size(scenario, media, n - group.first);
	if group.reset.is_none() {
		group.backlog.extend([(n % 251) as u8].repeat(size as usize));
		group.written.push(now);
	}
	size
}

/// Write what credit allows of each group's backlog, finishing every ended group once written
fn flush(pair: &mut Pair, ch: ConnectionHandle, groups: &mut [Group]) {
	for group in groups.iter_mut().filter(|g| g.reset.is_none() && !g.finished) {
		let mut stream = pair.client_send(ch, group.id);
		while !group.backlog.is_empty() {
			match stream.try_write(&mut &group.backlog[..]) {
				Poll::Ready(Ok(n)) => drop(group.backlog.drain(..n)),
				Poll::Pending => return,
				Poll::Ready(Err(e)) => panic!("write: {e}"),
			}
		}
		if group.ended.is_some() {
			stream.finish().unwrap();
			group.finished = true;
		}
	}
}

/// Reset every group that ended [`EXPIRY`] ago and is not yet acknowledged
fn expire(pair: &mut Pair, ch: ConnectionHandle, groups: &mut [Group], now: Instant, outcome: &mut Outcome) {
	for group in groups.iter_mut() {
		let Some(ended) = group.ended else { continue };
		if group.reset.is_some() || now < ended.saturating_add(EXPIRY) {
			continue;
		}
		let mut stream = pair.client_send(ch, group.id);
		let offset = stream.offset();
		let Ok(false) = stream.acked(offset) else {
			// Completion is not a reset: older probe packets may still be in flight.
			continue;
		};
		stream.reset(VarInt(0)).unwrap();
		group.reset = Some(now);
		group.backlog.clear();
		outcome.expired += 1;
	}
}

/// Read every group that has arrived, completing frames in order
fn receive(
	pair: &mut Pair,
	ch: ConnectionHandle,
	scenario: &Scenario,
	readings: &mut HashMap<StreamId, Reading>,
	groups: &[Group],
	now: Instant,
	outcome: &mut Outcome,
) {
	let conn = pair.server_conn_mut(ch);
	while let Some(id) = conn.streams().accept(Dir::Uni) {
		readings.insert(id, Reading::default());
	}
	for (&id, reading) in readings.iter_mut() {
		if reading.done {
			continue;
		}
		let mut stream = conn.recv_stream(id);
		let mut chunks = stream.test_reader();
		loop {
			match chunks.try_next(usize::MAX) {
				Poll::Ready(Ok(Some(chunk))) => reading.read += chunk.len() as u64,
				Poll::Ready(Ok(None)) => {
					reading.done = true;
					break;
				}
				Poll::Pending => break,
				// Only an expiry ends a read early, and the read that reaches its reset frees the
				// stream and the stream ID credit the sender opens later groups with.
				Poll::Ready(Err(err)) => {
					assert!(matches!(err, recv::Error::Reset(_)), "{err}");
					reading.done = true;
					break;
				}
			}
		}

		// The sender opens each group's stream in order, after any it opened before the media
		let group = &groups[(id.index() - groups[0].id.index()) as usize];
		let frames = &group.written;
		let size = |i| frame_size(scenario, group.media, i);
		let mut end: u64 = (0..reading.frame).map(size).sum();
		while (reading.frame as usize) < frames.len() {
			end += size(reading.frame);
			if reading.read < end {
				break;
			}
			let delay = now - frames[reading.frame as usize];
			outcome.late += (delay > DEADLINE) as u64;
			outcome.delays.push(delay);
			reading.frame += 1;
		}
	}
}

/// One seed's probing run and its baseline
struct Trial {
	seed: u64,
	probing: Outcome,
	baseline: Outcome,
}

/// The mean of `f` over the probing runs and over the baselines
fn mean(trials: &[Trial], f: impl Fn(&Outcome) -> f64) -> (f64, f64) {
	let n = trials.len() as f64;
	let probing = trials.iter().map(|t| f(&t.probing)).sum::<f64>();
	let baseline = trials.iter().map(|t| f(&t.baseline)).sum::<f64>();
	(probing / n, baseline / n)
}

/// Runs `scenario` probing and as the baseline on each of `seeds`, reporting every run and
/// holding the probing runs to every budget on the mean across seeds
fn compare(label: &str, scenario: Scenario, seeds: ops::RangeInclusive<u64>) -> Vec<Trial> {
	let rtt = 2 * scenario.latency;
	let trials: Vec<_> = seeds
		.map(|seed| {
			let scenario = Scenario {
				seed,
				..scenario.clone()
			};
			let probing = run(&scenario);
			probing.report(&format!("{label} seed {seed} probing"));
			let baseline = run(&Scenario { target: 0, ..scenario });
			baseline.report(&format!("{label} seed {seed} baseline"));
			assert_eq!(baseline.redundant, 0);
			Trial {
				seed,
				probing,
				baseline,
			}
		})
		.collect();

	let (overhead, _) = mean(&trials, |o| o.redundant as f64 / o.unique as f64);
	let (late, baseline_late) = mean(&trials, |o| o.late as f64);
	let (frames, _) = mean(&trials, |o| o.frames as f64);
	let (p99, baseline_p99) = mean(&trials, |o| o.percentile(0.99).as_secs_f64() * 1e3);
	let (competitor, baseline_competitor) = mean(&trials, |o| o.competitor as f64);
	info!(
		label,
		seeds = trials.len(),
		overhead,
		late,
		baseline_late,
		p99_ms = p99,
		baseline_p99_ms = baseline_p99,
		competitor,
		baseline_competitor,
		"mean across seeds"
	);
	assert!(overhead <= OVERHEAD, "{label}: overhead {overhead:.3} over {OVERHEAD}");
	assert!(
		late <= baseline_late + frames * LATE,
		"{label}: {late:.1} late frames, {baseline_late:.1} for the baseline"
	);
	assert!(
		p99 <= baseline_p99 + rtt.as_secs_f64() * 1e3,
		"{label}: p99 {p99:.1}ms, {baseline_p99:.1}ms for the baseline"
	);
	assert!(
		competitor >= baseline_competitor * FAIRNESS,
		"{label}: competitor got {competitor:.0} bytes, {baseline_competitor:.0} beside the baseline"
	);
	trials
}

/// Asserts the probing runs' estimate reaches the target within [`RISE`] of `from` on the mean
fn rises(trials: &[Trial], from: Duration) {
	let rise = reaches(trials, from, TARGET);
	assert!(
		rise <= RISE.as_secs_f64(),
		"estimate reached {TARGET} B/s {rise:.1}s after {from:?} on the mean"
	);
}

/// Asserts every probing run's estimate reaches `target` after `from`, returning how soon, in
/// seconds on the mean
fn reaches(trials: &[Trial], from: Duration, target: u64) -> f64 {
	let rises = trials.iter().map(|Trial { seed, probing, .. }| {
		let rise = probing.rise(from, target).unwrap_or_else(|| {
			panic!(
				"seed {seed}: estimate {} B/s never reached {target} B/s after {from:?}",
				probing.samples.last().expect("sampled").estimate
			)
		});
		rise.as_secs_f64()
	});
	let rise = rises.sum::<f64>() / trials.len() as f64;
	info!(target, rise, "estimate reached the target after {from:?} on the mean");
	rise
}

/// Asserts the estimate, probing or not, falls to within the ProbeBW_UP gain of `rate` within
/// [`FALL`] of `from` on the mean
fn falls(trials: &[Trial], from: Duration, rate: u64) {
	for (run, pick) in [
		("probing", (|t| &t.probing) as fn(&Trial) -> &Outcome),
		("baseline", |t| &t.baseline),
	] {
		let falls = trials.iter().map(|trial| {
			let outcome = pick(trial);
			let fell = outcome
				.first(from..Duration::MAX, |estimate| estimate <= rate * 5 / 4)
				.unwrap_or_else(|| {
					panic!(
						"seed {} {run}: estimate {} B/s never fell to {rate} B/s after {from:?}",
						trial.seed,
						outcome.samples.last().expect("sampled").estimate
					)
				});
			(fell - from).as_secs_f64()
		});
		let fall = falls.sum::<f64>() / trials.len() as f64;
		info!(run, fall, "estimate fell to {rate} B/s on the mean");
		assert!(
			fall <= FALL.as_secs_f64(),
			"{run}: estimate fell to {rate} B/s {fall:.1}s after {from:?} on the mean"
		);
	}
}

/// A 3 Mbit/s path, below the target, that opens up to 12 Mbit/s at 20s and falls back at 40s
fn steps() -> Scenario {
	Scenario {
		rates: vec![
			(Duration::ZERO, 375_000),
			(Duration::from_secs(20), 1_500_000),
			(Duration::from_secs(40), 375_000),
		],
		duration: Duration::from_secs(60),
		..Scenario::default()
	}
}

/// A constant bitrate never fills its estimate, so only the probe finds the path opened up: at
/// this 100ms round trip the baseline's estimate stays at the first path's 3 Mbit/s
#[test]
fn rises_to_target() {
	let _guard = subscribe();
	rises(&compare("rises", opening(), GATE), Duration::from_secs(5));
}

/// The same under the delay bound: its brake on queue growth leaves BBR3's probing to raise the
/// estimate, so a rung stopped for want of it comes back
#[test]
fn rises_to_target_under_delay_bound() {
	let _guard = subscribe();
	let scenario = Scenario {
		congestion: Congestion::DelayBound,
		..opening()
	};
	rises(&compare("rises delay bound", scenario, GATE), Duration::from_secs(5));
}

/// The same under GCC, at the target and at twice it. GCC aims its probes at the target, at
/// twice its estimate but no more than twice the target, and reads each at the slower of its send
/// and receive rates, so the duplicates fill each cluster at its pace. Once the target is above
/// its estimate, GCC probes from the application-limited region five seconds after it last
/// probed or entered that region, so this holds the rise to reaching the target, not to [`RISE`],
/// and reports how soon for the bake-off.
#[test]
#[ignore = "nightly: just rs quic-sim"]
fn rises_to_target_under_gcc() {
	let _guard = subscribe();
	let opens = Duration::from_secs(5);
	for target in [TARGET, 2 * TARGET] {
		let scenario = Scenario {
			duration: Duration::from_secs(20),
			target,
			congestion: Congestion::Gcc,
			..opening()
		};
		let trials = compare(&format!("rises gcc {target}"), scenario, SEEDS);
		for Trial {
			seed,
			probing,
			baseline,
		} in &trials
		{
			info!(
				seed,
				target,
				rise = ?probing.rise(opens, target),
				probing = probing.samples.last().expect("sampled").estimate,
				baseline = baseline.samples.last().expect("sampled").estimate,
				"estimate after the path opened up, in B/s"
			);
		}
		reaches(&trials, opens, target);
	}
}

/// A constant bitrate over a 3 Mbit/s path with a 100ms round trip that opens up to 12 Mbit/s
/// at 5s
fn opening() -> Scenario {
	Scenario {
		latency: Duration::from_millis(50),
		buffer: 170_000,
		keyframe: 0,
		rates: vec![(Duration::ZERO, 375_000), (Duration::from_secs(5), 1_500_000)],
		duration: Duration::from_secs(15),
		..Scenario::default()
	}
}

/// The shaped watch downlink reopens while the viewer plays SD at 30 fps. Its keyframes
/// carry the same payload as delta frames. Split the 20 ms downlink delay over both legs.
/// Switch to SD four seconds into the cut to exercise recovery after HD built a queue.
#[test]
fn sparse_reopens_above_target() {
	let wide = Duration::from_secs(30);
	for seed in SEEDS {
		let scenario = Scenario {
			seed,
			media: Media::Switch {
				at: Duration::from_secs(14),
				from: 125_000,
				to: 31_250,
			},
			queue: Some(Duration::from_millis(500)),
			target: 156_250,
			keyframe: 0,
			latency: Duration::from_millis(10),
			rates: vec![
				(Duration::ZERO, 500_000),
				(Duration::from_secs(10), 50_000),
				(wide, 500_000),
			],
			duration: wide + RISE,
			..Scenario::default()
		};
		let outcome = run(&scenario);
		outcome.report(&format!("watch seed {seed}"));
		let before = outcome.at(wide).estimate;
		assert!(before < scenario.target, "seed {seed} never stepped down: {before}");
		let rise = outcome.rise(wide, scenario.target);
		assert!(
			rise.is_some_and(|d| d <= RISE),
			"seed {seed} from {before} B/s reached target after {rise:?}"
		);
	}
}

/// Media at five times a token bucket's rate goes light, leaving the bucket full, while the probe
/// asks for far more than the link carries. Its estimate then stays within the ProbeBW_UP gain of
/// the link's rate, whatever the burst allowance, the rate, or the round trip: a single round
/// trip reads `rate + burst / RTT`, up to hundreds of times the link.
///
/// The rows are the ones of <https://github.com/moq-dev/moq/issues/13085>, then others up to the
/// 32 KiB allowance BBR3 is proof against. The first is the control without an allowance.
#[test]
fn token_bucket_bursts_never_raise_the_estimate() {
	let _guard = subscribe();
	let ms = Duration::from_millis;
	for (rate, burst, delay, target) in [
		(25_000, 1, ms(0), TARGET),
		(25_000, 1, ms(10), TARGET),
		(25_000, 1_500, ms(0), 125_000),
		(25_000, 1_500, ms(0), TARGET),
		(25_000, 1_500, ms(10), TARGET),
		(25_000, 1_500, ms(40), TARGET),
		(25_000, 16_384, ms(0), TARGET),
		(25_000, 16_384, ms(10), TARGET),
		(25_000, 16_384, ms(40), TARGET),
		(25_000, 1_500, ms(10), 0),
		// Not in the issue
		(25_000, 6_000, ms(100), TARGET),
		(25_000, 24_576, ms(10), TARGET),
		(25_000, 32_768, ms(20), TARGET),
		(50_000, 16_384, ms(0), 1_250_000),
		(125_000, 16_384, ms(200), TARGET),
		(125_000, 32_768, ms(40), TARGET),
		(250_000, 16_384, ms(2), 1_250_000),
		(625_000, 32_768, ms(0), 1_250_000),
	] {
		let (light, settled) = (ms(8_000), ms(9_000));
		let outcome = run(&Scenario {
			rates: vec![(Duration::ZERO, rate)],
			queue: Some(ms(200)),
			burst,
			// The path's own 200us round trip bounds the 0 ms rows
			latency: delay / 2 + Duration::from_micros(100),
			target,
			media: Media::Switch {
				at: light,
				from: rate * 5,
				to: rate * 8 / 25,
			},
			keyframe: 0,
			..Scenario::default()
		});
		let label = format!("{rate} B/s, burst {burst}, delay {delay:?}, target {target}");
		outcome.report(&label);
		let highest = outcome.samples.iter().filter(|sample| sample.at >= settled);
		let highest = highest.map(|sample| sample.estimate).max().expect("sampled");
		assert!(highest <= rate * 5 / 4, "{label}: estimate reached {highest} B/s");
	}
}

/// A 4 Mbit/s path drops to a 200 kbit/s token bucket. The step-down cuts the estimate, and once
/// the media goes light no burst restores what the path no longer carries.
#[test]
fn token_bucket_bursts_never_restore_a_cut_estimate() {
	let _guard = subscribe();
	let (slow, light) = (Duration::from_secs(8), Duration::from_secs(12));
	for (burst, rtt) in [(16_384, 20), (24_576, 40)] {
		let outcome = run(&Scenario {
			rates: vec![(Duration::ZERO, 500_000), (slow, 25_000)],
			queue: Some(Duration::from_millis(200)),
			burst,
			latency: Duration::from_millis(rtt) / 2,
			target: 625_000,
			media: Media::Switch {
				at: light,
				from: 50_000,
				to: 8_000,
			},
			keyframe: 0,
			..Scenario::default()
		});
		let label = format!("cut, burst {burst}, rtt {rtt}ms");
		outcome.report(&label);
		let settled = light + Duration::from_secs(1);
		let highest = outcome.samples.iter().filter(|sample| sample.at >= settled);
		let highest = highest.map(|sample| sample.estimate).max().expect("sampled");
		assert!(highest <= 31_250, "{label}: estimate reached {highest} B/s");
	}
}

/// The path behind a token bucket widens after the media went light, and the probe finds it as
/// soon as it does behind a plain bottleneck, burst or not
#[test]
fn widening_found_behind_a_token_bucket() {
	let _guard = subscribe();
	let (light, wide) = (Duration::from_secs(8), Duration::from_secs(16));
	for burst in [1, 1_500, 16_384] {
		let outcome = run(&Scenario {
			rates: vec![(Duration::ZERO, 25_000), (wide, 625_000)],
			queue: Some(Duration::from_millis(200)),
			burst,
			latency: Duration::from_millis(10),
			media: Media::Switch {
				at: light,
				from: 125_000,
				to: 8_000,
			},
			keyframe: 0,
			target: 125_000,
			duration: wide + RISE,
			..Scenario::default()
		});
		outcome.report(&format!("widening behind a burst of {burst}"));
		let before = outcome.at(wide).estimate;
		assert!(before <= 31_250, "burst {burst}: {before} B/s before the path widened");
		let rise = outcome.rise(wide, 125_000);
		assert!(rise.is_some(), "burst {burst}: never found the wider path");
	}
}

/// A target within the probing gain of the estimate is still reached once the path widens. The
/// estimate only follows a probe that outruns it, which one paced at such a target could not.
#[test]
fn target_just_above_the_estimate_is_reached() {
	let _guard = subscribe();
	let (light, wide) = (Duration::from_secs(8), Duration::from_secs(16));
	for (rtt, target) in [(20, 54_000), (40, 52_500)] {
		let outcome = run(&Scenario {
			rates: vec![(Duration::ZERO, 50_000), (wide, 625_000)],
			queue: Some(Duration::from_millis(200)),
			latency: Duration::from_millis(rtt) / 2,
			media: Media::Switch {
				at: light,
				from: 125_000,
				to: 16_000,
			},
			keyframe: 0,
			target,
			duration: Duration::from_secs(40),
			..Scenario::default()
		});
		let label = format!("target {target}, rtt {rtt}ms");
		outcome.report(&label);
		assert!(
			outcome.at(wide).estimate < target,
			"{label}: reached before the path widened"
		);
		assert!(outcome.rise(wide, target).is_some(), "{label}: never reached");
	}
}

/// The peer moves to another address at each point of a probe's round. The new path counts its
/// deliveries from zero, so the probe starts over there instead of judging them by the old one's.
#[test]
fn probe_starts_over_when_the_peer_migrates() {
	let _guard = subscribe();
	for offset in (0..60).step_by(5) {
		let mut pair = Pair::default();
		pair.latency = Duration::from_millis(20);
		pair.to_client.bottleneck = Some(Bottleneck::new(200_000, 200_000, false));
		let (client_ch, server_ch) = pair.connect();
		// Past what the path carries, so the server keeps probing
		pair.server_conn_mut(server_ch).set_probe_target(2_000_000);
		let id = pair
			.server_streams(server_ch)
			.open(Dir::Uni, Default::default())
			.unwrap();
		let media = |pair: &mut Pair, length: Duration| {
			let end = pair.time.saturating_add(length);
			let mut next_write = pair.time;
			while pair.time < end {
				if pair.time >= next_write {
					pair.server_send(server_ch, id).write(&mut &[0; 1000][..]).unwrap();
					next_write = next_write.saturating_add(Duration::from_millis(10));
				}
				pair.drive_client();
				pair.drive_server();
				let wakeups = [
					pair.client.next_wakeup(),
					pair.server.next_wakeup(),
					Some(next_write),
					Some(end),
				];
				pair.time = pair.time.max(wakeups.into_iter().flatten().min().unwrap());
			}
		};
		media(&mut pair, Duration::from_millis(200 + offset));
		assert!(pair.server_conn_mut(server_ch).stats().path.sent_bandwidth_probes > 0);

		// Another IP, as a move of the port alone keeps the old path's counts
		pair.client.addr.set_ip(Ipv4Addr::new(192, 0, 2, 1).into());
		pair.client_conn_mut(client_ch).ping();
		media(&mut pair, Duration::from_secs(1));
		assert_eq!(pair.server_conn_mut(server_ch).remote_address(), pair.client.addr);
		let probes = pair.server_conn_mut(server_ch).stats().path.sent_bandwidth_probes;
		assert!(probes > 0, "never probed the path it moved to, {offset}ms in");
	}
}

/// The lowest rung of a simulcast ladder, 250 kbit/s, probes for the 1.25 Mbit/s its rungs
/// reserve over a 2 Mbit/s path with a 40ms round trip, and reaches it. A frame fits in a packet
/// and the probe's inflight in a few, so packet granularity and the peer's ACK delay are much of
/// every round. Its resent bytes are not held to [`OVERHEAD`], set for a target twice the media:
/// holding an estimate five times the media resends more per media byte.
#[test]
fn sparse_rises_to_target() {
	let _guard = subscribe();
	let scenario = Scenario {
		media: Media::Constant(31_250),
		target: 156_250,
		keyframe: 0,
		rates: vec![(Duration::ZERO, 250_000)],
		buffer: 12_500,
		duration: Duration::from_secs(10),
		..Scenario::default()
	};
	let outcome = run(&scenario);
	outcome.report("sparse");
	let rise = outcome.rise(Duration::ZERO, scenario.target);
	assert!(
		rise.is_some_and(|rise| rise <= RISE),
		"estimate reached the target after {rise:?}"
	);
}

/// A path short of the target, behind a queue a second deep: each attempt that misses sits out
/// past the longest BBR3 waits between its own probes, and the path opening up is still found
#[test]
fn backs_off_unreachable_target() {
	let _guard = subscribe();
	let opens = Duration::from_secs(20);
	let outcome = run(&Scenario {
		rates: vec![(Duration::ZERO, 375_000), (opens, 1_500_000)],
		buffer: 375_000,
		duration: Duration::from_secs(25),
		..Scenario::default()
	});
	outcome.report("backoff");

	// When each attempt began: probe bytes in a sample after one without any
	let mut starts = Vec::new();
	for pair in outcome.samples.windows(3) {
		let [before, quiet, sent] = pair else { unreachable!() };
		if before.at < opens && quiet.redundant == before.redundant && sent.redundant > quiet.redundant {
			starts.push(sent.at);
		}
	}
	assert!(starts.len() > 2, "attempts began at {starts:?}");
	for gap in starts.windows(2).map(|w| w[1] - w[0]) {
		// The samples are 100ms apart
		assert!(gap > Duration::from_millis(2900), "attempts began at {starts:?}");
	}
	let rise = outcome.rise(opens, TARGET).expect("reached the target");
	assert!(rise <= RISE, "reached the target {rise:?} after the path opened");
}

/// Below the media's bitrate groups expire, and none is resent after its reset
///
/// BBR keeps a queue a second deep from filling, so a queue of one BDP checks the overflow.
#[test]
fn congested() {
	let _guard = subscribe();
	for buffer in [187_500, 7_500] {
		let scenario = Scenario {
			rates: vec![(Duration::ZERO, 187_500)],
			buffer,
			duration: Duration::from_secs(15),
			..Scenario::default()
		};
		let trials = compare(&format!("congested buffer {buffer}"), scenario, GATE);
		for outcome in trials.iter().flat_map(|t| [&t.probing, &t.baseline]) {
			assert!(outcome.expired > 0, "no group expired");
			assert!(
				buffer > 7_500 || outcome.queue.dropped > 0,
				"the queue never overflowed"
			);
		}
	}
}

/// A write that fits one packet still gets resent: the probe looks for in-flight data while that
/// packet is being built, before it is tracked, and the flight drains between writes
#[test]
fn single_packet_writes() {
	let _guard = subscribe();
	let mut pair = Pair::default();
	pair.latency = Duration::from_millis(20);
	let (client_ch, _) = pair.connect();
	pair.client_conn_mut(client_ch).set_probe_target(TARGET);
	let id = pair
		.client_streams(client_ch)
		.open(Dir::Uni, Default::default())
		.unwrap();

	let end = pair.time.saturating_add(Duration::from_secs(1));
	let mut next_write = pair.time;
	while pair.time < end {
		if pair.time >= next_write {
			pair.client_send(client_ch, id).write(&mut &[0; 100][..]).unwrap();
			next_write = next_write.saturating_add(Duration::from_millis(200));
		}
		pair.drive_client();
		pair.drive_server();
		let wakeups = [pair.client.next_wakeup(), pair.server.next_wakeup(), Some(next_write)];
		pair.time = pair.time.max(wakeups.into_iter().flatten().min().unwrap());
	}
	assert!(pair.client_conn_mut(client_ch).stats().path.sent_bandwidth_probes > 0);
}

/// A batch of probe packets stops at the inflight the controller allows a probe, crossing it by
/// less than its last packet, counting the packet still being built
#[test]
fn batch_within_probe_inflight() {
	let _guard = subscribe();
	let mut pair = Pair::default();
	pair.latency = Duration::from_millis(20);
	let (client_ch, _) = pair.connect();
	// Far above the path, so only the inflight bound holds the probe back
	pair.client_conn_mut(client_ch).set_probe_target(1000 * TARGET);
	let id = pair
		.client_streams(client_ch)
		.open(Dir::Uni, Default::default())
		.unwrap();
	pair.client_send(client_ch, id).write(&mut &[0; 1400][..]).unwrap();
	pair.drive_client();

	let conn = pair.client_conn_mut(client_ch);
	let inflight = conn
		.congestion_state()
		.metrics()
		.probe_inflight
		.expect("probing in Startup");
	assert!(conn.stats().path.sent_bandwidth_probes > 1);
	let mtu = u64::from(conn.path_mtu());
	assert!(
		conn.bytes_in_flight() < inflight + mtu,
		"{} bytes in flight a packet past the probe's {inflight}",
		conn.bytes_in_flight()
	);
}

/// The inflight the controller allows a probe holds the sender back only once an attempt has
/// sent a duplicate: media alone past it leaves the sender application-limited
#[test]
fn probe_inflight_limits_only_an_attempt() {
	let _guard = subscribe();
	let mut pair = Pair::default();
	pair.latency = Duration::from_millis(20);
	let (client_ch, _) = pair.connect();
	pair.client_conn_mut(client_ch).set_probe_target(1000 * TARGET);
	let inflight = pair
		.client_conn_mut(client_ch)
		.congestion_state()
		.metrics()
		.probe_inflight
		.expect("probing in Startup");

	// More media than the probe may fill, within the initial window
	let media = pair
		.client_streams(client_ch)
		.open(Dir::Uni, Default::default())
		.unwrap();
	pair.client_send(client_ch, media)
		.write(&mut &vec![0; inflight as usize + 2400][..])
		.unwrap();
	// Past the pacer's bursts, short of the first ACK
	for _ in 0..10 {
		pair.drive_client();
		pair.time = pair.time.saturating_add(Duration::from_millis(1));
	}
	let conn = pair.client_conn_mut(client_ch);
	assert!(conn.bytes_in_flight() > inflight);
	assert_eq!(conn.stats().path.sent_bandwidth_probes, 0);
	assert!(conn.app_limited(), "media alone past the bound held the sender back");

	// Once the media drains, an attempt fills up to the bound, which then holds it back
	pair.drive();
	pair.client_send(client_ch, media).write(&mut &[0; 1400][..]).unwrap();
	pair.drive_client();
	let conn = pair.client_conn_mut(client_ch);
	assert!(conn.stats().path.sent_bandwidth_probes > 0);
	assert!(
		!conn.app_limited(),
		"an attempt held back by the bound was application-limited"
	);
}

/// A controller that always probes, allowing [`Cluster::INFLIGHT`] in flight, and never limits
/// the pace
#[derive(Clone)]
struct Cluster {
	paces_probe: bool,
	window: u64,
	/// How many times the sender reported the window limited it
	cwnd_limited: Arc<AtomicU64>,
}

impl Cluster {
	const INFLIGHT: u64 = 20_000;

	/// One that never limits the window either
	fn new(paces_probe: bool) -> Self {
		Self {
			paces_probe,
			window: u64::MAX / 2,
			cwnd_limited: Default::default(),
		}
	}
}

impl Controller for Cluster {
	fn on_sent(&mut self, _sent: congestion::Sent, _packet: &mut congestion::Packet) {}

	fn on_ack(&mut self, _ack: congestion::Ack<'_>, _delivery: &mut congestion::Delivery) {}

	fn on_loss(&mut self, _loss: congestion::Loss<'_>, _delivery: &congestion::Delivery) {}

	fn on_ce(&mut self, _ce: congestion::Ce) {}

	fn on_mtu_update(&mut self, _new_mtu: u16) {}

	fn window(&self) -> u64 {
		self.window
	}

	fn on_cwnd_limited(&mut self) {
		self.cwnd_limited.fetch_add(1, Ordering::Relaxed);
	}

	fn pace(&mut self, _now: Instant, _bytes: u64) -> Option<Instant> {
		None
	}

	fn metrics(&self) -> congestion::Metrics {
		let mut metrics = congestion::Metrics::new(self.window());
		metrics.probe_inflight = Some(Self::INFLIGHT);
		metrics
	}

	fn probes(&self) -> bool {
		true
	}

	fn paces_probe(&self) -> bool {
		self.paces_probe
	}

	fn clone_box(&self) -> Box<dyn Controller> {
		Box::new(self.clone())
	}
}

impl Factory for Cluster {
	fn build(self: Arc<Self>, _init: congestion::Init) -> Box<dyn Controller> {
		Box::new((*self).clone())
	}
}

/// A window too small for the probe's next duplicate holds the probe back, but leaves the sender,
/// which had nothing else to send, limited by the probe rather than the window
#[test]
fn probe_held_by_the_window_is_not_cwnd_limited() {
	let _guard = subscribe();
	let mut pair = Pair::default();
	pair.latency = Duration::from_millis(20);
	let window = 4 * DEFAULT_MTU as u64;
	let controller = Cluster {
		window,
		..Cluster::new(false)
	};
	let limited = controller.cwnd_limited.clone();
	let mut config = client_config();
	config.transport.congestion = Arc::new(controller);
	let (client_ch, _) = pair.connect_with(config);
	limited.store(0, Ordering::Relaxed);

	pair.client_conn_mut(client_ch).set_probe_target(1000 * TARGET);
	let id = pair
		.client_streams(client_ch)
		.open(Dir::Uni, Default::default())
		.unwrap();
	pair.client_send(client_ch, id).write(&mut &[0; 1400][..]).unwrap();
	pair.drive_client();
	let conn = pair.client_conn_mut(client_ch);
	assert!(conn.stats().path.sent_bandwidth_probes > 0, "nothing probed");
	assert!(
		conn.bytes_in_flight() + DEFAULT_MTU as u64 > window,
		"the window never held the probe back"
	);
	assert_eq!(limited.load(Ordering::Relaxed), 0);
}

/// A controller that always probes but reports no estimate gives an attempt nothing to raise, so it
/// stalls as any other, rather than padding an idle connection for good
#[test]
fn probe_without_an_estimate_ends_once_idle() {
	let _guard = subscribe();
	let mut pair = Pair::default();
	pair.latency = Duration::from_millis(5);
	let mut config = client_config();
	config.transport.congestion = Arc::new(Cluster::new(false));
	let (client_ch, _) = pair.connect_with(config);
	pair.client_conn_mut(client_ch).set_probe_target(TARGET);
	let id = pair
		.client_streams(client_ch)
		.open(Dir::Uni, Default::default())
		.unwrap();
	pair.client_send(client_ch, id).write(&mut &[0; 1400][..]).unwrap();

	let mut probes_after = |span: Duration| {
		let end = pair.time.saturating_add(span);
		while pair.time < end {
			pair.drive_client();
			pair.drive_server();
			let wakeups = [pair.client.next_wakeup(), pair.server.next_wakeup(), Some(end)];
			pair.time = pair.time.max(wakeups.into_iter().flatten().min().unwrap());
		}
		pair.client_conn_mut(client_ch).stats().path.sent_bandwidth_probes
	};
	let attempt = probes_after(Duration::from_secs(1));
	assert!(attempt > 0, "nothing probed");
	assert_eq!(
		probes_after(Duration::from_secs(5)),
		attempt,
		"still probing while idle"
	);
}

/// A probe packet opened by an ACK whose receive timestamps fill the room left, as a peer that
/// takes many timestamps gets after many ACK-only packets, still holds a duplicate
#[test]
fn probe_packet_keeps_room_after_a_full_ack() {
	let _guard = subscribe();
	let mut server = server_config();
	server.transport.receive_timestamps = NonZeroU32::new(10_000);
	let mut pair = Pair::new(Default::default(), server);
	pair.latency = Duration::from_millis(20);
	let mut config = client_config();
	config.transport.congestion = Arc::new(Cluster::new(false));
	let (client_ch, server_ch) = pair.connect_with(config);
	// Paced by the target, so a duplicate is still due after the first packets go
	pair.client_conn_mut(client_ch).set_probe_target(TARGET);
	let id = pair
		.client_streams(client_ch)
		.open(Dir::Uni, Default::default())
		.unwrap();
	pair.client_send(client_ch, id).write(&mut &[0; 1400][..]).unwrap();
	pair.drive_client();
	pair.server.inbound.clear();

	// Enough ACK-only arrivals to fill an ACK with timestamps, and to make the next packet carry
	// one
	let now = pair.time;
	for _ in 0..DEFAULT_MTU {
		let packet = pair
			.server_conn_mut(server_ch)
			.forge_packet(now, SpaceId::Data, &[0; 8]);
		pair.client.inbound.push_back((now, None, packet.as_slice().into()));
	}
	let probes = pair.client_conn_mut(client_ch).stats().path.sent_bandwidth_probes;
	pair.time = pair.time.saturating_add(Duration::from_millis(10));
	let now = pair.time;
	pair.client.drive(now, pair.server.addr);
	let stats = pair.client_conn_mut(client_ch).stats();
	assert!(stats.path.sent_bandwidth_probes > probes, "nothing probed");
	assert!(stats.frame_tx.acks > 0);
}

/// A controller that paces its own probe gets the inflight it allows filled at its pace, past
/// what the target's pace would let leave at once; any other is held to the target
#[test]
fn paced_probe_fills_past_the_target() {
	let _guard = subscribe();
	let sent = |paces_probe| {
		let mut pair = Pair::default();
		pair.latency = Duration::from_millis(20);
		let mut config = client_config();
		config.transport.congestion = Arc::new(Cluster::new(paces_probe));
		let (client_ch, _) = pair.connect_with(config);
		pair.client_conn_mut(client_ch).set_probe_target(TARGET);
		let id = pair
			.client_streams(client_ch)
			.open(Dir::Uni, Default::default())
			.unwrap();
		pair.client_send(client_ch, id).write(&mut &[0; 1400][..]).unwrap();
		pair.drive_client();
		let conn = pair.client_conn_mut(client_ch);
		(conn.stats().path.sent_bandwidth_probe_bytes, conn.bytes_in_flight())
	};

	let (paced, in_flight) = sent(true);
	assert!(
		in_flight + DEFAULT_MTU as u64 > Cluster::INFLIGHT,
		"{in_flight} bytes in flight, short of the probe's {}",
		Cluster::INFLIGHT
	);
	let (held, _) = sent(false);
	assert!(
		held < paced,
		"{held} probe bytes held to the target, {paced} paced by the controller"
	);
}

#[test]
#[ignore = "nightly: just rs quic-sim"]
fn steps_keyframes() {
	let _guard = subscribe();
	let trials = compare("steps keyframes", steps(), SEEDS);
	rises(&trials, Duration::from_secs(20));
	falls(&trials, Duration::from_secs(40), 375_000);
}

/// Under the delay bound, as the keyframed steps without it
#[test]
#[ignore = "nightly: just rs quic-sim"]
fn steps_delay_bound() {
	let _guard = subscribe();
	let scenario = Scenario {
		congestion: Congestion::DelayBound,
		..steps()
	};
	let trials = compare("steps delay bound", scenario, SEEDS);
	rises(&trials, Duration::from_secs(20));
	falls(&trials, Duration::from_secs(40), 375_000);
}

#[test]
#[ignore = "nightly: just rs quic-sim"]
fn steps_constant() {
	let _guard = subscribe();
	let scenario = Scenario { keyframe: 0, ..steps() };
	let trials = compare("steps constant", scenario, SEEDS);
	rises(&trials, Duration::from_secs(20));
	falls(&trials, Duration::from_secs(40), 375_000);
}

/// Nothing is in flight while the media pauses, so nothing is resent
#[test]
#[ignore = "nightly: just rs quic-sim"]
fn idle_restart() {
	let _guard = subscribe();
	let idle = (Duration::from_secs(25), Duration::from_secs(30));
	let scenario = Scenario {
		keyframe: 0,
		idle: Some(idle),
		..steps()
	};
	let trials = compare("idle", scenario, SEEDS);
	rises(&trials, Duration::from_secs(20));
	for Trial { seed, probing, .. } in &trials {
		// The last frames drain within a second
		let drained = probing.at(idle.0 + Duration::from_secs(1)).redundant;
		assert_eq!(probing.at(idle.1).redundant, drained, "seed {seed} probed while idle");
	}
}

/// An estimate learned before the path fell ages out, though the probe stays idle while it
/// covers the target: on a path still above the media's bitrate, which the media never fills,
/// and on one below it, behind a queue that overflows
#[test]
#[ignore = "nightly: just rs quic-sim"]
fn stale_estimate() {
	let _guard = subscribe();
	for rate in [375_000, 187_500] {
		let scenario = Scenario {
			rates: vec![(Duration::ZERO, 1_500_000), (Duration::from_nanos(1), rate)],
			// Short enough to overflow before KBR follows the slower path.
			buffer: 30_000,
			warmup: 3_000_000,
			duration: Duration::from_secs(15),
			..Scenario::default()
		};
		let trials = compare(&format!("stale {rate}"), scenario, SEEDS);
		falls(&trials, Duration::ZERO, rate);
		for outcome in trials.iter().flat_map(|t| [&t.probing, &t.baseline]) {
			assert!(rate > MEDIA || outcome.queue.dropped > 0, "the queue never overflowed");
		}
	}
}

/// Resent data needs no new credit, so a receive window that limits the media does not limit
/// the probe
#[test]
#[ignore = "nightly: just rs quic-sim"]
fn credit_limited() {
	let _guard = subscribe();
	let scenario = Scenario {
		receive_window: Some(32_000),
		..steps()
	};
	rises(&compare("credit", scenario, SEEDS), Duration::from_secs(20));
}

#[test]
#[ignore = "nightly: just rs quic-sim"]
fn compressed_acks() {
	let _guard = subscribe();
	let scenario = Scenario {
		ack_threshold: Some(10),
		..steps()
	};
	rises(&compare("acks", scenario, SEEDS), Duration::from_secs(20));
}

/// A bulk upload sharing a 6 Mbit/s path keeps its goodput while the media probes beside it
/// for more than its fair share
fn competing(label: &str, upload: Upload) {
	let _guard = subscribe();
	let scenario = Scenario {
		rates: vec![(Duration::ZERO, 750_000)],
		buffer: 150_000,
		competitor: Some(upload),
		..Scenario::default()
	};
	compare(label, scenario, COMPETING_SEEDS);
}

#[test]
#[ignore = "nightly: just rs quic-sim"]
fn competing_cubic() {
	competing("cubic", Upload::Cubic);
}

#[test]
#[ignore = "nightly: just rs quic-sim"]
fn competing_bbr() {
	competing("bbr", Upload::Bbr);
}

/// A target the path can never carry keeps the probe trying, within the overhead budget
#[test]
#[ignore = "nightly: just rs quic-sim"]
fn unreachable_target() {
	let _guard = subscribe();
	let scenario = Scenario {
		target: 12_500_000,
		..Scenario::default()
	};
	compare("unreachable", scenario, SEEDS);
}

/// From a queue of one BDP at 3 Mbit/s and 40ms to a bufferbloated 64
#[test]
#[ignore = "nightly: just rs quic-sim"]
fn queue_depths() {
	let _guard = subscribe();
	for buffer in [15_000, 60_000, 240_000, 960_000] {
		let scenario = Scenario { buffer, ..steps() };
		rises(
			&compare(&format!("buffer {buffer}"), scenario, SEEDS),
			Duration::from_secs(20),
		);
	}
}

/// Round trips from 10 to 200ms, each behind a queue of four BDPs at 3 Mbit/s
fn round_trip(latency: u64) {
	let _guard = subscribe();
	for keyframe in [0, 50_000] {
		let scenario = Scenario {
			latency: Duration::from_millis(latency),
			keyframe,
			buffer: 375_000 * latency as u32 / 1000 * 8 + 20_000,
			..steps()
		};
		let label = format!("rtt {}ms keyframe {keyframe}", 2 * latency);
		rises(&compare(&label, scenario, SEEDS), Duration::from_secs(20));
	}
}

#[test]
#[ignore = "nightly: just rs quic-sim"]
fn rtt_10ms() {
	round_trip(5);
}

#[test]
#[ignore = "nightly: just rs quic-sim"]
fn rtt_100ms() {
	round_trip(50);
}

#[test]
#[ignore = "nightly: just rs quic-sim"]
fn rtt_200ms() {
	round_trip(100);
}

/// A path above the media's average but below its keyframe bursts, without a probe target
///
/// ProbeRTT's half-BDP window would hold a keyframe and the frames queued behind it for 200ms,
/// past the deadline, but between bursts the flow is application-limited without loss, so it
/// skips ProbeRTT.
#[test]
fn borderline_frames_meet_deadline() {
	let _guard = subscribe();
	let outcome = run(&Scenario {
		target: 0,
		rates: vec![(Duration::ZERO, 300_000)],
		..Scenario::default()
	});
	outcome.report("borderline");
	let slowest = *outcome.delays.last().expect("delivered");
	assert!(slowest < DEADLINE, "a frame took {slowest:?}");
}

/// The borderline stream for a minute, long enough for many due ProbeRTTs, beside KBR entering
/// each as the draft does: KBR skips them all, so every frame meets the deadline. The control is
/// logged, not held, since whether ProbeRTT costs a frame its deadline depends on where it lands.
#[test]
#[ignore = "nightly: just rs quic-sim"]
fn borderline_skips_probe_rtt() {
	let _guard = subscribe();
	let (mut p99, mut max) = (Vec::new(), Vec::new());
	for seed in SEEDS {
		let scenario = Scenario {
			seed,
			target: 0,
			rates: vec![(Duration::ZERO, 300_000)],
			duration: Duration::from_secs(60),
			..Scenario::default()
		};
		let kbr = run(&scenario);
		kbr.report(&format!("borderline seed {seed} kbr"));
		let control = run(&Scenario {
			congestion: Congestion::KbrNoProbeRttSkip,
			..scenario
		});
		control.report(&format!("borderline seed {seed} draft ProbeRTT"));

		assert_eq!(kbr.probe_rtt, Some(0), "seed {seed}: KBR entered ProbeRTT");
		let slowest = *kbr.delays.last().expect("delivered");
		assert_eq!(
			kbr.late, 0,
			"seed {seed}: frames missed the deadline, the slowest took {slowest:?}"
		);
		let ms = |d: Duration| d.as_secs_f64() * 1e3;
		p99.push(ms(control.percentile(0.99)) - ms(kbr.percentile(0.99)));
		max.push(ms(*control.delays.last().expect("delivered")) - ms(slowest));
	}
	let mean = |v: &[f64]| v.iter().sum::<f64>() / v.len() as f64;
	info!(
		p99_ms = mean(&p99),
		max_ms = mean(&max),
		"frame delay the draft's ProbeRTT adds over KBR, on the mean"
	);
}

/// A simulcast sender on a 4 Mbit/s path with a 4x BDP queue, which drops to 500 kbit/s at 10s
/// and returns at 30s, as `bench/cc-sim` runs it
fn simulcast() -> Scenario {
	Scenario {
		rates: vec![
			(Duration::ZERO, 500_000),
			(Duration::from_secs(10), 62_500),
			(Duration::from_secs(30), 500_000),
		],
		buffer: 80_000,
		target: *LADDER.last().unwrap(),
		keyframe: 0,
		media: Media::Ladder,
		duration: Duration::from_secs(50),
		..Scenario::default()
	}
}

/// After the path drops, the sender steps down to the rung it carries; once it returns, probing
/// toward the top rung finds it again within [`RISE`] on the mean, where the estimate of a sender
/// without a target, logged beside it, stays near the low rung it sends.
#[test]
#[ignore = "nightly: just rs quic-sim"]
fn simulcast_reopens_top_rung() {
	let _guard = subscribe();
	let (down, up) = (Duration::from_secs(10), Duration::from_secs(30));
	let top = LADDER.len() - 1;
	let mut rises = Vec::new();
	for seed in SEEDS {
		let scenario = Scenario { seed, ..simulcast() };
		let probing = run(&scenario);
		probing.report(&format!("simulcast seed {seed} probing"));
		let baseline = run(&Scenario { target: 0, ..scenario });
		baseline.report(&format!("simulcast seed {seed} baseline"));

		assert_eq!(
			probing.rung_before(down),
			Some(top),
			"seed {seed}: off the top rung before the drop"
		);
		let fell = probing.picked(down, |rung| rung == 0);
		assert!(
			fell.is_some_and(|fell| fell < up - down),
			"seed {seed}: never stepped down"
		);
		assert_ne!(
			probing.rung_before(up),
			Some(top),
			"seed {seed}: back on the top rung before the path returned"
		);
		let rise = probing
			.picked(up, |rung| rung == top)
			.unwrap_or_else(|| panic!("seed {seed}: never reopened the top rung"));
		info!(
			seed,
			fell = ?fell,
			rise = ?rise,
			baseline_fell = ?baseline.picked(down, |rung| rung == 0),
			baseline_rise = ?baseline.picked(up, |rung| rung == top),
			"simulcast rung changes after the path dropped and returned"
		);
		rises.push(rise.as_secs_f64());
	}
	let rise = rises.iter().sum::<f64>() / rises.len() as f64;
	assert!(
		rise <= RISE.as_secs_f64(),
		"reopened the top rung {rise:.1}s after the path returned on the mean"
	);
}

/// The same drop under a sender whose top rung leaves the path room, whether it filled the path
/// once or never left Startup: its samples are all application-limited, and the estimate must
/// still follow the slower path within [`FALL`] rather than wait for the queue to fill its window.
#[test]
#[ignore = "nightly: just rs quic-sim"]
fn simulcast_steps_down_below_capacity() {
	let _guard = subscribe();
	let down = Duration::from_secs(10);
	for warmup in [0, 3_000_000] {
		for seed in SEEDS {
			let outcome = run(&Scenario {
				seed,
				warmup,
				rates: vec![(Duration::ZERO, 750_000), (down, 62_500)],
				buffer: 150_000,
				duration: Duration::from_secs(25),
				..simulcast()
			});
			let fell = outcome.picked(down, |rung| rung == 0);
			info!(seed, warmup, fell = ?fell, "simulcast step-down below capacity");
			assert!(
				fell.is_some_and(|fell| fell <= FALL),
				"seed {seed} warmup {warmup}: stepped down after {fell:?}"
			);
		}
	}
}
