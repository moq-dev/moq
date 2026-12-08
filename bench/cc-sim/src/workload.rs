//! The three workload families, each returning one seed's metrics

use std::collections::BTreeMap;
use std::time::Duration;

use crate::sim::{Path, Sim};
use crate::stack::{Lost, Read, Variant};

/// The upload that shares the bottleneck in coexistence rows: always kuic CUBIC, so every row
/// faces the same competitor
pub const COMPETITOR: Variant = Variant::KuicCubic;

/// How much a bulk sender keeps queued in its send buffer past what the server read, more than
/// any window the workloads reach
const BACKLOG: u64 = 16 << 20;
/// How often a bulk sender tops up its send buffer
const TICK: Duration = Duration::from_millis(10);
/// Bytes per write
static CHUNK: [u8; 64 * 1024] = [0; 64 * 1024];
/// Samples before this long into a run are startup, not steady state
pub const WARMUP: Duration = Duration::from_secs(5);

/// A bulk upload on one stream
struct Bulk {
	flow: usize,
	stream: u64,
	written: u64,
}

impl Bulk {
	fn new(sim: &mut Sim, flow: usize) -> Self {
		let stream = sim.flow(flow).open();
		Self {
			flow,
			stream,
			written: 0,
		}
	}

	/// Writes until `BACKLOG` bytes are waiting or the stack refuses more
	fn top_up(&mut self, sim: &mut Sim) {
		// The upload's one stream holds everything the server read.
		let read = sim.reads(self.flow).last().map_or(0, |read| read.total);
		while self.written < read + BACKLOG {
			let written = sim.flow(self.flow).write(self.stream, &CHUNK);
			self.written += written as u64;
			if written < CHUNK.len() {
				break;
			}
		}
	}
}

/// What a running total of `(time, bytes)` steps held at `at`
fn at(series: &[(Duration, u64)], at: Duration) -> u64 {
	let index = series.partition_point(|&(t, _)| t <= at);
	index.checked_sub(1).map_or(0, |i| series[i].1)
}

/// The `p`th percentile of `values`, which it sorts
pub fn percentile(values: &mut [f64], p: f64) -> f64 {
	if values.is_empty() {
		return 0.0;
	}
	values.sort_by(f64::total_cmp);
	let rank = ((p / 100.0) * (values.len() - 1) as f64).round() as usize;
	values[rank]
}

fn ms(duration: Duration) -> f64 {
	duration.as_secs_f64() * 1000.0
}

/// Queueing delays in milliseconds of the packets that reached the queue within `[from, to)`
fn queue_delays(sim: &Sim, from: Duration, to: Duration) -> Vec<f64> {
	sim.queue_trace()
		.filter(|&(at, _)| at >= from && at < to)
		.map(|(_, delay)| ms(delay))
		.collect()
}

/// One bulk run's metrics
#[derive(Debug, Clone, PartialEq)]
pub struct BulkRun {
	/// The bytes the flow under test carried through the bottleneck over its capacity, after warmup
	pub utilization: f64,
	/// Queueing delay percentiles after warmup, in ms
	pub delay: [f64; 3],
	pub drops: u64,
	pub marks: u64,
	/// The flow under test's share of what both flows delivered, beside a competitor
	pub share: Option<f64>,
}

/// A bulk upload over `path` for `duration` after the handshake, beside a [`COMPETITOR`] upload if `competing`
pub fn bulk(variant: Variant, seed: u64, path: Path, duration: Duration, competing: bool) -> Result<BulkRun, Lost> {
	let mut sim = Sim::new(path, seed);
	let flow = sim.connect(variant, seed)?;
	let competitor = match competing {
		true => Some(sim.connect(COMPETITOR, seed + 1000)?),
		false => None,
	};
	let start = sim.now();
	let mut uploads: Vec<Bulk> = [Some(flow), competitor]
		.into_iter()
		.flatten()
		.map(|f| Bulk::new(&mut sim, f))
		.collect();
	let end = start + duration;
	while sim.now() < end {
		for upload in &mut uploads {
			upload.top_up(&mut sim);
		}
		let next = (sim.now() + TICK).min(end);
		sim.run_until(next)?;
	}

	let from = start + WARMUP;
	let span = (end - from).as_secs_f64();
	let carried = |flow| at(sim.delivered(flow), end) - at(sim.delivered(flow), from);
	let mine = carried(flow);
	let mut delays = queue_delays(&sim, from, end);
	Ok(BulkRun {
		utilization: mine as f64 / (path.rate as f64 * span),
		delay: [50.0, 95.0, 99.0].map(|p| percentile(&mut delays, p)),
		drops: sim.queue().dropped,
		marks: sim.queue().marked,
		share: competitor.map(|c| mine as f64 / (mine + carried(c)).max(1) as f64),
	})
}

/// One step run's metrics
#[derive(Debug, Clone, PartialEq)]
pub struct StepRun {
	/// After the rate falls: how long until the queue drains to a round trip of delay
	pub down: Option<Duration>,
	/// After the rate returns: how long until the bytes through the bottleneck reach 85% of it
	pub up: Option<Duration>,
	/// Queueing delay p95 over the whole run, in ms
	pub delay_p95: f64,
}

/// How long the step metrics average over
const STEP_WINDOW: Duration = Duration::from_millis(500);

/// A bulk upload over `path` at `high`, stepping to `low` after `phase` and back after `2 * phase`
pub fn step(variant: Variant, seed: u64, path: Path, low: u64, phase: Duration) -> Result<StepRun, Lost> {
	let high = path.rate;
	let mut sim = Sim::new(path, seed);
	let flow = sim.connect(variant, seed)?;
	let start = sim.now();
	let mut upload = Bulk::new(&mut sim, flow);
	let end = start + 3 * phase;
	while sim.now() < end {
		let rate = match sim.now() - start {
			t if t < phase => high,
			t if t < 2 * phase => low,
			_ => high,
		};
		sim.set_rate(rate);
		upload.top_up(&mut sim);
		// Step exactly on the phase boundaries.
		let boundary = [start + phase, start + 2 * phase, end]
			.into_iter()
			.find(|&b| b > sim.now())
			.unwrap_or(end);
		sim.run_until((sim.now() + TICK).min(boundary))?;
	}

	let rtt = 2 * path.latency;
	let windows = |from: Duration| {
		(0..)
			.map(move |i| from + i * TICK)
			.take_while(move |&t| t + STEP_WINDOW <= from + phase)
	};
	let down_at = start + phase;
	let down = windows(down_at)
		.find(|&t| {
			let delays = queue_delays(&sim, t, t + STEP_WINDOW);
			!delays.is_empty() && delays.iter().sum::<f64>() / delays.len() as f64 <= ms(rtt)
		})
		.map(|t| t - down_at);
	let series = sim.delivered(flow);
	let up_at = start + 2 * phase;
	let target = 0.85 * high as f64 * STEP_WINDOW.as_secs_f64();
	let up = windows(up_at)
		.find(|&t| (at(series, t + STEP_WINDOW) - at(series, t)) as f64 >= target)
		.map(|t| t - up_at);
	let mut delays = queue_delays(&sim, start, end);
	Ok(StepRun {
		down,
		up,
		delay_p95: percentile(&mut delays, 95.0),
	})
}

/// A frame written to its group's stream
struct Frame {
	stream: u64,
	/// The stream offset its last byte ends at
	end: u64,
	sent: Duration,
}

/// Where a group is in its life
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum State {
	/// Still taking frames, so nothing to expire yet
	Open,
	/// Finished, and checked until delivered or expired
	Finished,
	/// Delivered or reset, so needs no more checks
	Settled,
}

/// A group's stream and what was written to it
struct Group {
	stream: u64,
	len: u64,
	/// When its last frame was written
	last: Duration,
	state: State,
}

/// The 30 fps stream the media workloads send, one unidirectional stream per two-second group,
/// each reset once it expires, as `rs/kuic/src/tests/probe.rs` sends it
struct Media {
	flow: usize,
	groups: Vec<Group>,
	index: u64,
	frames: Vec<Frame>,
	written: u64,
}

pub const FPS: u32 = 30;
/// Frames per group: a keyframe every two seconds
const GOP: u64 = 60;
/// How long a frame may take to arrive and still be played
pub const DEADLINE: Duration = Duration::from_millis(400);
/// How long after its last frame a group the server has not read in full is reset as expired
pub const EXPIRY: Duration = Duration::from_secs(1);

impl Media {
	fn new(flow: usize) -> Self {
		Self {
			flow,
			groups: Vec::new(),
			index: 0,
			frames: Vec::new(),
			written: 0,
		}
	}

	/// Writes the next frame of `bytes`, opening a group's stream on its first frame
	fn send(&mut self, sim: &mut Sim, bytes: usize) {
		if self.index.is_multiple_of(GOP) {
			self.finish(sim);
			let stream = sim.flow(self.flow).open();
			self.groups.push(Group {
				stream,
				len: 0,
				last: sim.now(),
				state: State::Open,
			});
		}
		let group = self.groups.last_mut().unwrap();
		let data = vec![0; bytes];
		let written = sim.flow(self.flow).write(group.stream, &data);
		assert_eq!(written, bytes, "the send buffer refused a frame");
		group.len += bytes as u64;
		group.last = sim.now();
		self.written += bytes as u64;
		self.index += 1;
		self.frames.push(Frame {
			stream: group.stream,
			end: group.len,
			sent: sim.now(),
		});
	}

	/// Finishes the current group's stream
	fn finish(&mut self, sim: &mut Sim) {
		if let Some(group) = self.groups.last_mut() {
			sim.flow(self.flow).finish(group.stream);
			group.state = State::Finished;
		}
	}

	/// Resets every finished group whose last frame is [`EXPIRY`] old and that the server has
	/// not read in full; the server's reads stand in for the acknowledgments a sender would track
	fn expire(&mut self, sim: &mut Sim) {
		for group in self.groups.iter_mut().filter(|g| g.state == State::Finished) {
			if sim.received(self.flow, group.stream) >= group.len {
				group.state = State::Settled;
			} else if sim.now() >= group.last + EXPIRY {
				sim.flow(self.flow).reset(group.stream);
				group.state = State::Settled;
			}
		}
	}

	/// Each frame's delay, or `None` if it never arrived
	fn delays(&self, reads: &[Read]) -> Vec<Option<Duration>> {
		let mut by_stream: BTreeMap<u64, Vec<&Read>> = BTreeMap::new();
		for read in reads {
			by_stream.entry(read.stream).or_default().push(read);
		}
		self.frames
			.iter()
			.map(|frame| {
				let reads = by_stream.get(&frame.stream)?;
				let index = reads.partition_point(|read| read.total < frame.end);
				reads.get(index).map(|read| read.at - frame.sent)
			})
			.collect()
	}
}

/// Frame-delay metrics
#[derive(Debug, Clone, PartialEq)]
pub struct Frames {
	/// p50, p99, and max in ms over the frames that arrived
	pub delay: [f64; 3],
	/// Frames that arrived past [`DEADLINE`] or never did
	pub late: usize,
	/// Frames that never arrived, their group reset as expired
	pub dropped: usize,
	pub count: usize,
}

fn frames(media: &Media, reads: &[Read]) -> Frames {
	let delays = media.delays(reads);
	let mut values: Vec<f64> = delays.iter().flatten().map(|&d| ms(d)).collect();
	let late = delays.iter().filter(|d| d.is_none_or(|d| d > DEADLINE)).count();
	let max = values.iter().copied().fold(0.0, f64::max);
	Frames {
		delay: [percentile(&mut values, 50.0), percentile(&mut values, 99.0), max],
		late,
		dropped: delays.iter().filter(|d| d.is_none()).count(),
		count: delays.len(),
	}
}

/// One live-media run's metrics
#[derive(Debug, Clone, PartialEq)]
pub struct MediaRun {
	pub frames: Frames,
	pub probe_rtt: Option<u64>,
	/// The median over each second after warmup of the least queueing delay a packet met, in ms
	pub standing: f64,
}

/// How long after the last frame a run waits for stragglers
const DRAIN: Duration = Duration::from_secs(5);

/// A 2 Mbit/s 30 fps stream with 50 KB keyframes over `path` for `duration`, beside a
/// [`COMPETITOR`] upload if `competing`
pub fn media(variant: Variant, seed: u64, path: Path, duration: Duration, competing: bool) -> Result<MediaRun, Lost> {
	const BITRATE: u64 = 250_000;
	const KEYFRAME: usize = 50_000;
	let group = (BITRATE * GOP / FPS as u64) as usize;
	let delta = (group - KEYFRAME) / (GOP as usize - 1);

	let mut sim = Sim::new(path, seed);
	let flow = sim.connect(variant, seed)?;
	let competitor = match competing {
		true => Some(sim.connect(COMPETITOR, seed + 1000)?),
		false => None,
	};
	let mut upload = competitor.map(|c| Bulk::new(&mut sim, c));
	let start = sim.now();
	let entries = sim.flow(flow).stats().probe_rtt_entries;
	let mut media = Media::new(flow);
	let interval = Duration::from_secs(1) / FPS;
	let end = start + duration;
	while sim.now() < end {
		let size = if media.index.is_multiple_of(GOP) {
			KEYFRAME
		} else {
			delta
		};
		media.send(&mut sim, size);
		let next = start + (media.index as u32) * interval;
		while sim.now() < next {
			if let Some(upload) = &mut upload {
				upload.top_up(&mut sim);
			}
			media.expire(&mut sim);
			sim.run_until((sim.now() + TICK).min(next))?;
		}
	}
	media.finish(&mut sim);
	let probe_rtt = sim
		.flow(flow)
		.stats()
		.probe_rtt_entries
		.zip(entries)
		.map(|(after, before)| after - before);
	while sim.now() < end + DRAIN {
		media.expire(&mut sim);
		sim.run_until((sim.now() + TICK).min(end + DRAIN))?;
	}

	let mut minima: Vec<f64> = (WARMUP.as_secs()..duration.as_secs())
		.filter_map(|second| {
			let from = start + Duration::from_secs(second);
			queue_delays(&sim, from, from + Duration::from_secs(1))
				.into_iter()
				.reduce(f64::min)
		})
		.collect();
	Ok(MediaRun {
		frames: frames(&media, sim.reads(flow)),
		probe_rtt,
		standing: percentile(&mut minima, 50.0),
	})
}

/// The simulcast ladder, in bytes per second: 250 kbit/s, 1, 2.5, and 4 Mbit/s
pub const LADDER: [u64; 4] = [31_250, 125_000, 312_500, 500_000];
/// How often the sender picks a rung
const SELECT: Duration = Duration::from_millis(500);
/// A rung is left for a lower one only once the estimate falls below this share of it, so an
/// application-limited estimate sitting at the rung's own rate does not flap
const HYSTERESIS: f64 = 0.85;

/// One simulcast run's metrics
#[derive(Debug, Clone, PartialEq)]
pub struct SimulcastRun {
	/// After the rate falls: how long until the sender picks a rung the path carries
	pub down: Option<Duration>,
	/// After the rate returns: how the sender got back to the top rung
	pub up: Recovery,
	/// Redundant probe bytes per media byte, for a stack that probes natively
	pub overhead: Option<f64>,
	pub frames: Frames,
	/// Whether the rung followed a bandwidth estimate, rather than the window over the RTT
	pub estimated: bool,
	/// The competitor's share of what both flows delivered, beside one
	pub competitor_share: Option<f64>,
}

/// How a simulcast sender got back to the top rung once the path returned
#[derive(Debug, Clone, Copy, PartialEq)]
pub enum Recovery {
	/// It picked the top rung this long after the path returned
	After(Duration),
	/// It was already on the top rung at the last pick before the path returned, so it had
	/// climbed past what the low path carried
	Early,
	/// It never picked the top rung again
	Never,
}

/// When a simulcast path steps, from the start of the media
#[derive(Debug, Clone, Copy)]
pub struct Steps {
	/// The rate falls to `low`
	pub down: Duration,
	/// The rate returns
	pub up: Duration,
	pub end: Duration,
}

/// A 30 fps sender over `path`, which steps to `low` and back at `steps`; beside a
/// [`COMPETITOR`] upload if `competing`
pub fn simulcast(
	variant: Variant,
	seed: u64,
	path: Path,
	low: u64,
	steps: Steps,
	competing: bool,
) -> Result<SimulcastRun, Lost> {
	let high = path.rate;
	let mut sim = Sim::new(path, seed);
	let flow = sim.connect(variant, seed)?;
	let competitor = match competing {
		true => Some(sim.connect(COMPETITOR, seed + 1000)?),
		false => None,
	};
	let mut upload = competitor.map(|c| Bulk::new(&mut sim, c));
	if variant == (Variant::KuicBbr3 { probe: true }) {
		sim.flow(flow).set_probe_target(*LADDER.last().unwrap());
	}
	let start = sim.now();
	let probe_before = sim.flow(flow).stats().probe_bytes;
	let mut media = Media::new(flow);
	let interval = Duration::from_secs(1) / FPS;
	let end = start + steps.end;
	let rate = |t: Duration| if t >= steps.down && t < steps.up { low } else { high };
	let mut rung = LADDER.len() - 1;
	let mut estimated = true;
	let mut picks: Vec<(Duration, usize)> = Vec::new();
	// The estimate right after the handshake measured only the handshake, so the sender holds
	// the top rung through warmup, as one that already knows the path does.
	let mut next_select = start + WARMUP;
	while sim.now() < end {
		sim.set_rate(rate(sim.now() - start));
		if sim.now() >= next_select {
			let stats = sim.flow(flow).stats();
			let estimate = match stats.bandwidth {
				Some(bandwidth) => bandwidth as f64,
				None => {
					estimated = false;
					stats.cwnd as f64 / stats.rtt.as_secs_f64()
				}
			};
			let fits = LADDER.iter().rposition(|&r| r as f64 <= estimate).unwrap_or(0);
			if fits > rung || (LADDER[rung] as f64) * HYSTERESIS > estimate {
				rung = fits;
			}
			picks.push((sim.now() - start, rung));
			next_select += SELECT;
		}
		media.send(&mut sim, (LADDER[rung] / FPS as u64) as usize);
		let next = start + (media.index as u32) * interval;
		while sim.now() < next {
			if let Some(upload) = &mut upload {
				upload.top_up(&mut sim);
			}
			media.expire(&mut sim);
			let boundary = [start + steps.down, start + steps.up, next]
				.into_iter()
				.filter(|&b| b > sim.now())
				.min()
				.unwrap();
			sim.run_until((sim.now() + TICK).min(boundary))?;
			sim.set_rate(rate(sim.now() - start));
		}
	}
	media.finish(&mut sim);
	let probe_bytes = sim.flow(flow).stats().probe_bytes;
	while sim.now() < end + DRAIN {
		media.expire(&mut sim);
		sim.run_until((sim.now() + TICK).min(end + DRAIN))?;
	}

	let carried = LADDER.iter().rposition(|&r| r <= low).unwrap_or(0);
	let down = picks
		.iter()
		.find(|&&(t, r)| t >= steps.down && t < steps.up && r <= carried)
		.map(|&(t, _)| t - steps.down);
	let top = LADDER.len() - 1;
	let up = match picks.iter().rev().find(|&&(t, _)| t < steps.up) {
		Some(&(_, rung)) if rung == top => Recovery::Early,
		_ => picks
			.iter()
			.find(|&&(t, r)| t >= steps.up && r == top)
			.map_or(Recovery::Never, |&(t, _)| Recovery::After(t - steps.up)),
	};
	let carried = |flow| at(sim.delivered(flow), end);
	Ok(SimulcastRun {
		down,
		up,
		overhead: probe_bytes
			.zip(probe_before)
			.map(|(after, before)| (after - before) as f64 / media.written as f64),
		frames: frames(&media, sim.reads(flow)),
		estimated,
		competitor_share: competitor.map(|c| {
			let theirs = carried(c);
			theirs as f64 / (theirs + carried(flow)).max(1) as f64
		}),
	})
}
