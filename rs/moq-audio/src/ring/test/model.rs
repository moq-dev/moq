//! Drives a ring that plays as written through random schedules beside a plain queue of
//! labelled segments, which says exactly what every read returns: the same samples, status, and
//! counts through stalls, overflow, declared ends, joins, clock jumps, and the final drain.
use super::*;
use std::collections::{BTreeSet, VecDeque};

const RATE: u32 = 48_000;
const HOP: usize = 480;
const WINDOW: usize = 3 * HOP;

/// Xorshift, so every run draws the same schedules.
pub(crate) struct Random(u64);

impl Random {
	pub(crate) fn new(seed: u64) -> Self {
		Self((seed + 1).wrapping_mul(0x9e37_79b9_7f4a_7c15))
	}

	pub(crate) fn below(&mut self, bound: usize) -> usize {
		self.0 ^= self.0 << 13;
		self.0 ^= self.0 >> 7;
		self.0 ^= self.0 << 17;
		(self.0 % bound as u64) as usize
	}

	pub(crate) fn pick<T: Copy>(&mut self, items: &[T]) -> T {
		items[self.below(items.len())]
	}
}

/// What a stretch of the queue holds, in frames.
#[derive(Clone, Copy, Debug)]
enum Segment {
	/// The silence the ring opens on.
	Prime(usize),
	/// Silence the writer pushed to hold its latency.
	Quiet(usize),
	/// Pushed samples, each its own value, counted from `first`.
	Media { first: usize, frames: usize },
	/// Comfort noise ahead of the next utterance, which reaching the end of clears `ends`.
	Cushion { frames: usize, ends: u64 },
}

impl Segment {
	fn frames(&mut self) -> &mut usize {
		match self {
			Self::Prime(frames) | Self::Quiet(frames) | Self::Media { frames, .. } | Self::Cushion { frames, .. } => {
				frames
			}
		}
	}
}

/// How the ring under test corrects, each of which plays samples as written.
#[derive(Clone, Copy, Debug, PartialEq)]
enum Mode {
	/// No clock: the queue pads and trims by depth alone.
	Fixed { pad: bool, trim: bool },
	/// A clock with a zero stretch: skip or pad onto it.
	Clocked,
}

struct Model {
	mode: Mode,
	queue: VecDeque<Segment>,
	capacity: usize,
	/// The latency the ring opened on.
	opened: usize,
	target: usize,
	heard: usize,
	/// Frames played or skipped, ever.
	position: usize,
	/// How far the reader trails the clock at frame zero of both.
	clock: i64,
	now: i64,
	/// Media frames admitted, ever, which number the samples.
	media: usize,
	pushed: bool,
	joined: bool,
	/// Whether the last skip has yet to reach audio on the clock.
	skipping: bool,
	padding: bool,
	refill: bool,
	finished: bool,
	resuming: bool,
	ends: u64,
	cleared: u64,
	skips: u64,
	trimmed: u64,
	comfort: u64,
}

/// A sample no other frame shares, and small enough to stay exact.
fn sample(index: usize) -> f32 {
	(index + 1) as f32 / (1 << 24) as f32
}

impl Model {
	fn total(&self) -> usize {
		self.queue.iter().map(|segment| *segment.clone().frames()).sum()
	}

	/// What the ring itself holds: a cushion is counted, never stored.
	fn occupied(&self) -> usize {
		let stored = self.queue.iter().filter(|s| !matches!(s, Segment::Cushion { .. }));
		stored.map(|segment| *segment.clone().frames()).sum()
	}

	fn declared(&self) -> bool {
		self.ends != self.cleared && !self.finished
	}

	fn lag(&self, elapsed: usize) -> i64 {
		self.clock + self.now + elapsed as i64 - self.position as i64
	}

	fn depth(&self) -> usize {
		self.target.saturating_sub(self.heard)
	}

	fn silence(&mut self) {
		self.ends += 1;
	}

	fn push(&mut self, frames: usize) -> Push {
		self.pushed = true;
		if frames > 0 && std::mem::take(&mut self.resuming) {
			let wait = self.depth().saturating_sub(self.total());
			let ends = self.ends;
			let room = self.capacity - self.occupied();
			let pending = self.queue.iter_mut().find_map(|segment| match segment {
				Segment::Cushion { ends, .. } => Some(ends),
				_ => None,
			});
			// One resume waits at a time, so a second within its wait clears with it.
			match pending {
				Some(pending) => {
					*pending = ends;
					self.queue.push_back(Segment::Quiet(wait.min(room)));
				}
				None => self.queue.push_back(Segment::Cushion { frames: wait, ends }),
			}
		}
		let accepted = frames.min(self.capacity - self.occupied());
		self.queue.push_back(Segment::Media {
			first: self.media,
			frames: accepted,
		});
		self.media += accepted;
		if accepted < frames {
			return Push::Overflow { accepted };
		}
		let queued = self.occupied();
		if matches!(self.mode, Mode::Fixed { pad: true, .. }) && queued <= self.opened / 4 && queued < self.depth() {
			let frames = (self.depth() - queued).min(self.capacity - queued);
			self.queue.push_back(Segment::Quiet(frames));
			return Push::Padded { frames };
		}
		Push::Ok
	}

	/// Take up to `limit` frames off the front segment, writing them to `out` unless skipped.
	/// Returns the frames taken, and whether the writer pushed them.
	fn take(&mut self, limit: usize, out: Option<&mut Vec<f32>>) -> (usize, bool) {
		let front = self.queue.front_mut().expect("a queued segment");
		let taken = limit.min(*front.frames());
		*front.frames() -= taken;
		let (pushed, comfort) = match front {
			Segment::Prime(_) => (false, false),
			Segment::Quiet(_) => (true, false),
			Segment::Media { .. } => (true, false),
			Segment::Cushion { .. } => (false, true),
		};
		if let Some(out) = out {
			self.comfort += if comfort { taken as u64 } else { 0 };
			match front {
				Segment::Media { first, .. } => out.extend((*first..*first + taken).map(sample)),
				_ => out.resize(out.len() + taken, 0.0),
			}
		}
		if let Segment::Media { first, .. } = front {
			*first += taken;
		}
		self.position += taken;
		if *front.frames() == 0
			&& let Some(Segment::Cushion { ends, .. }) = self.queue.pop_front()
		{
			self.cleared = ends;
		}
		(taken, pushed)
	}

	/// Drop `left` frames, returning those the writer pushed.
	fn discard(&mut self, mut left: usize) -> usize {
		let mut dropped = 0;
		while left > 0 && !self.queue.is_empty() {
			let (taken, pushed) = self.take(left, None);
			left -= taken;
			dropped += if pushed { taken } else { 0 };
		}
		dropped
	}

	fn skip(&mut self, late: usize) -> usize {
		let before = self.total();
		let dropped = self.discard(late);
		if dropped == 0 {
			return 0;
		}
		self.trimmed += dropped as u64;
		before - self.total()
	}

	/// The samples and status a read of `frames` returns, `demand` left in the callback.
	fn read(&mut self, frames: usize, demand: usize) -> (Read, Vec<f32>) {
		let mut out = Vec::new();
		if !self.pushed {
			let read = if self.declared() {
				self.comfort += frames as u64;
				Read::Comfort { frames: 0 }
			} else {
				Read::NotReady
			};
			return (read, vec![0.0; frames]);
		}
		let mut skipped = 0;
		let mut waiting = false;
		if self.mode == Mode::Clocked {
			// Nothing was heard off the clock before a join, so it lands closer.
			let bound = if self.joined { WINDOW } else { HOP } as i64;
			if self.lag(0) > bound && !self.finished && !self.declared() {
				skipped = self.skip(self.lag(0) as usize);
				if skipped > 0 && !self.skipping {
					self.skips += 1;
				}
				if skipped > 0 {
					// Caught up with audio left to play, so the next outage is new.
					self.skipping = self.lag(0) > WINDOW as i64 || self.total() == 0;
				}
				self.joined |= skipped > 0;
			} else if self.finished || self.declared() {
				self.skipping = false;
			}
			let lead = -self.lag(0);
			let refilling = self.refill && !self.finished;
			self.padding = !refilling && self.total() > 0 && lead > if self.padding { 0 } else { bound };
			if self.padding {
				out.resize((lead as usize).min(frames), 0.0);
			}
			if refilling {
				let cushion = (WINDOW + demand).min(self.target);
				waiting = !self.declared() && self.total() < cushion;
			}
			self.refill &= waiting;
		}
		while !waiting && out.len() < frames && !self.queue.is_empty() {
			let room = frames - out.len();
			let late = self.lag(out.len()).max(0) as usize;
			let cushioned = matches!(self.queue[0], Segment::Cushion { .. });
			// The next utterance is already due, so its wait need not play.
			if cushioned && late > 0 && self.mode == Mode::Clocked {
				self.take(late, None);
				continue;
			}
			let (taken, pushed) = self.take(room, Some(&mut out));
			self.joined |= pushed && taken > 0;
			if pushed && taken > 0 && self.lag(out.len()) <= WINDOW as i64 {
				self.skipping = false;
			}
		}
		let filled = out.len();
		out.resize(frames, 0.0);
		if filled < frames {
			if self.declared() {
				self.comfort += (frames - filled) as u64;
				return (Read::Comfort { frames: filled }, out);
			}
			self.refill = self.mode == Mode::Clocked;
			return (Read::Underflow { frames: filled }, out);
		}
		if skipped > 0 {
			return (Read::Trimmed { frames: skipped }, out);
		}
		let watermark = self.target + (self.capacity - self.target) * 3 / 4;
		if matches!(self.mode, Mode::Fixed { trim: true, .. }) && self.total() >= watermark {
			let frames = self.total() - self.target;
			self.skips += 1;
			self.trimmed += self.discard(frames) as u64;
			return (Read::Trimmed { frames }, out);
		}
		(Read::Ok, out)
	}
}

#[test]
fn a_ring_plays_what_a_plain_queue_would() {
	let mut seen = BTreeSet::new();
	for seed in 0..100 {
		schedule(seed, &mut seen);
	}
	// Every outcome the schedules exist to reach was reached.
	let expected = [
		"clock caught up",
		"clock waited out",
		"comfort",
		"drained",
		"joined",
		"late resume",
		"not ready",
		"overflow",
		"padded",
		"refilled",
		"second resume",
		"trimmed",
		"underflow",
	];
	assert_eq!(seen.into_iter().collect::<Vec<_>>(), expected);
}

fn schedule(seed: u64, seen: &mut BTreeSet<&'static str>) {
	let mut random = Random::new(seed);
	let mode = random.pick(&[
		Mode::Clocked,
		Mode::Clocked,
		Mode::Fixed {
			pad: false,
			trim: false,
		},
		Mode::Fixed { pad: true, trim: true },
	]);
	let opened = random.pick(&[480, 2400, 4800]);
	let capacity = opened + random.pick(&[4_800, 24_000]);
	let time = |frames: usize| Duration::from_secs_f64(frames as f64 / f64::from(RATE));
	let config = Config {
		latency: time(opened),
		capacity: time(capacity),
		correction: match mode {
			Mode::Fixed { pad, trim } => Correction::Fixed { pad, trim },
			Mode::Clocked => Correction::Stretch,
		},
		// Unmeasured, so comfort noise is silence the model predicts exactly.
		comfort: false,
	};
	let (mut prod, mut cons) = channel(STEREO, RATE, RATE, config);
	cons.start();
	// Hours in, so the frame counts wrap 32 bits however the two clocks sit.
	let mut now = random.pick(&[0, u32::MAX as usize - 9_600, 1 << 40]);
	let mut model = Model {
		mode,
		queue: VecDeque::from([Segment::Prime(opened)]),
		capacity: capacity.max(2 * opened),
		opened,
		target: opened,
		heard: 0,
		position: 0,
		clock: 0,
		now: now as i64,
		media: 0,
		pushed: false,
		joined: false,
		skipping: false,
		padding: false,
		refill: false,
		finished: false,
		resuming: false,
		ends: 0,
		cleared: 0,
		skips: 0,
		trimmed: 0,
		comfort: 0,
	};
	// Put the clock `lag` frames ahead of the reader.
	let anchor = |prod: &mut Producer, model: &mut Model, lag: i64| {
		if mode == Mode::Clocked {
			prod.due_frame((model.now + model.total() as i64 - lag) as usize, 0);
			model.clock = lag + model.position as i64 - model.now;
		}
	};
	anchor(&mut prod, &mut model, 0);

	for step in 0..150 {
		let context = || format!("seed {seed} step {step} {mode:?}");
		match random.below(16) {
			0..6 => {
				let frames = random.pick(&[0, 1, 240, 480, 960, 960, 960, 1024, 4_800, 30_000]);
				let first = model.media;
				let pcm: Vec<f32> = (first..first + frames).flat_map(|i| [sample(i); STEREO]).collect();
				let cushioned = |model: &Model| matches!(model.queue.iter().rev().nth(1), Some(Segment::Quiet(1..)));
				let resuming = model.resuming;
				let push = model.push(frames);
				assert_eq!(prod.push(&pcm), push, "{}", context());
				match push {
					Push::Overflow { .. } => drop(seen.insert("overflow")),
					Push::Padded { .. } => drop(seen.insert("padded")),
					_ if resuming && cushioned(&model) => drop(seen.insert("second resume")),
					_ => {}
				}
			}
			6..12 => {
				let frames = random.pick(&[64, 128, 480, 480, 512, 960, 1024, 4_096]);
				let demand = frames * random.pick(&[1, 1, 2]);
				let was = (model.lag(0), model.joined, model.refill, model.comfort);
				let pending = |model: &Model| matches!(model.queue.front(), Some(Segment::Cushion { frames: 1.., .. }));
				let cushioned = pending(&model);
				let (status, expected) = model.read(frames, demand);
				let mut out = vec![f32::NAN; frames * STEREO];
				let read = cons.read_at_frame(&mut out, now, demand, demand);
				assert_eq!(read, status, "{} lag {}", context(), was.0);
				for (frame, (out, expected)) in out.as_chunks::<STEREO>().0.iter().zip(&expected).enumerate() {
					assert_eq!(out, &[*expected; STEREO], "{} frame {frame}", context());
				}
				seen.insert(match status {
					Read::NotReady => "not ready",
					Read::Comfort { .. } => "comfort",
					Read::Underflow { .. } => "underflow",
					Read::Trimmed { .. } if mode != Mode::Clocked => "trimmed",
					Read::Trimmed { .. } if was.1 => "clock caught up",
					Read::Trimmed { .. } => "joined",
					Read::Ok if model.padding => "clock waited out",
					Read::Ok if was.2 => "refilled",
					Read::Ok if cushioned && !pending(&model) && was.3 == model.comfort => "late resume",
					Read::Ok => "drained",
				});
				now += frames;
				model.now += frames as i64;
			}
			12 => {
				prod.silence();
				model.silence();
				if random.below(3) > 0 {
					prod.resume();
					model.resuming = true;
				}
			}
			13 => {
				prod.resume();
				model.resuming = true;
			}
			// Within a hop, within a window, past it, and far off, either way.
			14 => {
				let lag = random.pick(&[0, 300, 700, 1_600, 9_000]) as i64;
				anchor(&mut prod, &mut model, if random.below(2) == 0 { lag } else { -lag });
			}
			_ => {
				let frames = random.pick(&[480, 960, 2_400, 4_800, 60_000]);
				let fits = frames + WINDOW < model.capacity;
				assert_eq!(prod.set_latency(time(frames)), fits, "{}", context());
				if fits {
					model.target = frames;
				}
				model.heard = random.pick(&[0, 480]);
				cons.heard(model.heard);
				let dropped = random.pick(&[0, 0, 100, 2_000]);
				if model.pushed {
					assert_eq!(cons.discard(dropped), model.discard(dropped), "{}", context());
				}
			}
		}
		let available = if model.pushed { model.total() } else { 0 };
		assert_eq!(cons.available(), available, "{}", context());
		assert_eq!(prod.buffered(), time(model.total()), "{}", context());
		assert_eq!(
			(cons.skips(), cons.trimmed(), cons.comfort()),
			(model.skips, model.trimmed, model.comfort),
			"{}",
			context()
		);
	}

	// A finished queue plays out everything left, however little, then runs dry for good. A last
	// burst still waits for the clock, even one that lands while an underrun is refilling.
	if random.below(2) == 0 {
		let (first, frames) = (model.media, random.pick(&[100, 2_000]));
		let pcm: Vec<f32> = (first..first + frames).flat_map(|i| [sample(i); STEREO]).collect();
		assert_eq!(prod.push(&pcm), model.push(frames), "seed {seed} last burst");
		anchor(&mut prod, &mut model, -(random.pick(&[300, 9_000]) as i64));
	}
	assert!(prod.flush());
	model.finished = true;
	for _ in 0..2_000 {
		let (status, expected) = model.read(480, 480);
		let mut out = [f32::NAN; 480 * STEREO];
		assert_eq!(cons.read_at_frame(&mut out, now, 480, 480), status, "seed {seed} drain");
		assert!(
			out.as_chunks::<STEREO>()
				.0
				.iter()
				.zip(&expected)
				.all(|(a, b)| a == &[*b; STEREO])
		);
		now += 480;
		model.now += 480;
		if model.total() == 0 {
			break;
		}
	}
	assert_eq!(cons.available(), 0, "seed {seed}: the tail never drained");
}

/// The real ring counts every unclocked Stretch depth trim, including after a
/// previous trim has set its clocked episode flag.
#[test]
fn unclocked_stretch_depth_trims_are_separate() {
	let rate = 48_000;
	let (mut prod, mut cons) = channel(
		2,
		rate,
		rate,
		Config {
			latency: Duration::from_millis(10),
			capacity: Duration::from_secs(3),
			correction: Correction::Stretch,
			comfort: true,
		},
	);
	cons.start();
	let pcm = vec![0.25; 480 * 2];
	let mut out = vec![0.0; 480 * 2];
	let base = prod.base;
	let fill = |prod: &mut Producer, cons: &Consumer, lag: i64| {
		let mut left = (lag - cons.lag(0).0) as usize;
		while left > 0 {
			let frames = left.min(pcm.len() / 2);
			assert_eq!(prod.push(&pcm[..frames * 2]), Push::Ok);
			left -= frames;
		}
	};
	let bound = cons.lag(0).1;
	fill(
		&mut prod,
		&cons,
		bound + 2 * cons.stretch.as_ref().unwrap().window as i64,
	);
	assert!(matches!(pull(&mut cons, &mut out, base), Read::Trimmed { .. }));
	fill(
		&mut prod,
		&cons,
		bound + 2 * cons.stretch.as_ref().unwrap().window as i64,
	);
	assert!(matches!(pull(&mut cons, &mut out, base), Read::Trimmed { .. }));
	assert_eq!(cons.skips(), 2);
}
