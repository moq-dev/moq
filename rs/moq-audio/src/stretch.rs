//! The received-audio time stretch doc/concept/audio-jitter.md specifies for
//! this crate and `@moq/watch`: a rate proportional to the playhead's lag
//! behind the shared clock, played as waveform-similarity overlap-add (WSOLA)
//! splices, whatever the content.

/// The most the stretch speeds up or slows down, as a fraction of real time.
pub(crate) const CAP: f64 = 0.1;

/// The rate is the lag over this many milliseconds: a lag past 50 ms runs at
/// the cap, and a smaller one decays with this time constant.
const GAIN: f64 = 500.0;

/// Speeding up takes only the depth every hop boundary over this many
/// milliseconds kept, so it never strips the peak an arrival leaves.
const TROUGH: usize = 500;

/// The hop boundaries [`TROUGH`] spans.
const TROUGHS: usize = TROUGH / 10;

/// What a hop boundary decides on, in frames at the device rate.
#[derive(Clone, Copy, Debug, PartialEq)]
pub(crate) struct Inputs {
	/// How far the playhead trails the shared clock: negative when it plays
	/// ahead of it.
	pub lag: f64,
	/// Received audio ahead of the playhead.
	pub depth: f64,
	/// The least `depth` at the hop boundaries over the last [`TROUGH`]
	/// milliseconds, this one's included, each less the shifts splices took
	/// since, so speeding up never takes the same room twice.
	pub trough: f64,
	/// How far audio may trail the clock before it snaps onto it. Zero turns
	/// the stretch off.
	pub bound: f64,
	/// What the device reads at once.
	pub read: f64,
}

/// How a hop may move the playhead, in frames: a positive shift skips ahead, a
/// negative one repeats.
#[derive(Clone, Copy, Debug, PartialEq)]
#[cfg_attr(test, derive(serde::Deserialize))]
pub(crate) struct Decision {
	/// The rate the playhead moves at, less real time: positive plays faster,
	/// zero holds.
	pub pace: f64,
	/// The range one splice may shift the playhead, which [`Stretch::next`]
	/// may widen toward zero to keep a tone's phase.
	pub low: i64,
	pub high: i64,
	/// Splice as soon as the cap allows, rather than once the pace adds up to
	/// a hop, as audio about to run out must.
	pub urgent: bool,
}

/// Play as received.
pub(crate) const HOLD: Decision = Decision {
	pace: 0.0,
	low: 0,
	high: 0,
	urgent: false,
};

/// The frames of one hop at `rate`: 10 ms, the crossfade a splice plays and
/// the spacing of decisions.
pub(crate) fn hop(rate: u32) -> usize {
	(rate as usize * 10 / 1000).max(1)
}

/// The shared decision rule. Audio about to run out, with less received ahead
/// of the playhead than two hops and a device read, slows down at the cap,
/// never trailing the clock past the bound. Otherwise a lag past half a hop
/// moves the playhead toward the clock at a rate proportional to it. A splice
/// onto the clock moves the playhead at least half a hop, and no splice carries
/// it more than half a hop past the clock or speeds up into that cushion, judged on the
/// trough so the peak each arrival leaves is not stripped for the next trough
/// to bridge.
pub(crate) fn decide(rate: u32, inputs: Inputs) -> Decision {
	let Inputs {
		lag,
		depth,
		trough,
		bound,
		read,
	} = inputs;
	if bound <= 0.0 {
		return HOLD;
	}
	let frames = hop(rate) as f64;
	let cushion = 2.0 * frames + read;
	let least = (frames / 2.0).floor();
	if depth < cushion && lag < bound {
		return Decision {
			pace: -CAP,
			low: (lag - bound).ceil() as i64,
			high: -least as i64,
			urgent: true,
		};
	}
	if lag.abs() <= least {
		return HOLD;
	}
	let pace = (lag * 1000.0 / (rate as f64 * GAIN)).clamp(-CAP, CAP);
	if lag > 0.0 {
		Decision {
			pace,
			low: least as i64,
			high: (lag + least).min(trough - cushion).floor() as i64,
			urgent: false,
		}
	} else {
		Decision {
			pace,
			low: (lag - least).ceil() as i64,
			high: -least as i64,
			urgent: false,
		}
	}
}

/// Received PCM on its way out, with the history and lookahead a splice
/// searches, allocated before entering the callback.
///
/// Output copies the input until a hop boundary decides to splice: the next
/// hop then crossfades from the input's natural continuation into the stretch
/// of it most similar to that continuation, a shift of at most `span` either
/// way, and continues from there.
pub(crate) struct Stretch {
	channels: usize,
	/// One hop: the crossfade a splice plays, and the output between decisions.
	pub hop: usize,
	/// Two hops: the farthest one splice moves the playhead, and the history
	/// kept behind it.
	pub span: usize,
	/// Three hops: the received audio past the playhead a splice can need.
	pub window: usize,

	/// Interleaved input frames held, and the playhead among them. During a
	/// crossfade the playhead stays where it started, and moves on past the
	/// shifted hop once the crossfade ends.
	input: Vec<f32>,
	filled: usize,
	head: usize,
	/// The crossfade in progress, a zero shift for none, and its frames played.
	shift: i64,
	faded: usize,
	/// How far the pace has moved the playhead that no splice took yet, and
	/// which way it moves.
	owed: f64,
	direction: i8,
	/// How far splices may still move the playhead: refilled at the cap each
	/// hop, up to a span.
	allowance: f64,
	/// Output frames until the next hop boundary.
	until: usize,
	/// The depth at the latest hop boundaries, less the shifts splices took
	/// since, and how many it has noted.
	depths: [f64; TROUGHS],
	noted: usize,

	/// The crossfade's weights, and the analysis scratch: the running energy
	/// across every channel.
	weights: Vec<f64>,
	energy: Vec<f64>,
	/// The coarse search's stride: every shift on an 8 kHz grid.
	step: usize,
}

impl Stretch {
	pub fn new(rate: u32, channels: usize) -> Self {
		let hop = hop(rate);
		let span = 2 * hop;
		let window = 3 * hop;
		let weights = (0..hop)
			.map(|k| 0.5 - 0.5 * (std::f64::consts::PI * (k + 1) as f64 / (hop + 1) as f64).cos())
			.collect();
		Self {
			channels,
			hop,
			span,
			window,
			// The history, the window, and a hop of room to top it up.
			input: vec![0.0; (span + window + hop) * channels],
			filled: 0,
			head: 0,
			shift: 0,
			faded: 0,
			owed: 0.0,
			direction: 0,
			allowance: span as f64,
			until: 0,
			depths: [0.0; TROUGHS],
			noted: 0,
			weights,
			energy: vec![0.0; 2 * span + hop + 1],
			step: (rate as usize / 8000).max(1),
		}
	}

	/// Whether a hop boundary is next, so [`next`](Self::next) must decide
	/// before anything more plays.
	pub fn due(&self) -> bool {
		self.until == 0
	}

	/// Output frames left in what the stretch holds, as no further splice
	/// changes them.
	pub fn available(&self) -> usize {
		(self.filled as i64 - self.head as i64 - self.shift - self.faded as i64) as usize
	}

	/// Input frames past the playhead, with a crossfade's played share mapped
	/// onto the shifted input, to the nearest frame.
	pub fn ahead(&self) -> usize {
		let moved = if self.shift == 0 {
			0.0
		} else {
			self.faded as f64 * (self.hop as i64 + self.shift) as f64 / self.hop as f64
		};
		(self.filled as f64 - self.head as f64 - moved).round() as usize
	}

	/// Input frames past where the playhead, or the crossfade it plays, starts.
	pub fn queued(&self) -> usize {
		self.filled - self.head
	}

	/// Input frames the stretch has room for, keeping its history.
	pub fn room(&mut self) -> usize {
		self.compact(self.span);
		self.input.len() / self.channels - self.filled
	}

	/// The interleaved room for the next `frames` input frames, which
	/// [`commit`](Self::commit) appends once filled. At most [`room`](Self::room).
	pub fn spare(&mut self, frames: usize) -> &mut [f32] {
		let channels = self.channels;
		&mut self.input[self.filled * channels..(self.filled + frames) * channels]
	}

	/// Append the first `frames` of the [`spare`](Self::spare) room.
	pub fn commit(&mut self, frames: usize) {
		self.filled += frames;
	}

	/// Drop the history, so no splice reaches back across a boundary in what
	/// the queue holds.
	pub fn forget(&mut self) {
		self.compact(0);
	}

	/// Drop everything held, a crossfade in progress included.
	pub fn clear(&mut self) {
		self.filled = 0;
		self.head = 0;
		self.shift = 0;
		self.faded = 0;
		self.owed = 0.0;
		self.direction = 0;
		self.allowance = self.span as f64;
		self.until = 0;
		self.noted = 0;
	}

	/// Note the depth at this hop boundary, returning the least over the last
	/// [`TROUGH`] milliseconds of them, each less the shifts splices took since:
	/// the decision's `trough`.
	pub fn trough(&mut self, depth: f64) -> f64 {
		self.depths[self.noted % TROUGHS] = depth;
		self.noted += 1;
		self.depths[..self.noted.min(TROUGHS)]
			.iter()
			.copied()
			.fold(depth, f64::min)
	}

	/// Decide the hop starting now, returning the shift a splice took, or zero.
	/// The pace adds up until it reaches a hop, or at once when urgent, and a
	/// splice then takes the most similar shift within a hop of that, inside
	/// the decision's range, the cap's allowance, and what the stretch holds,
	/// widened toward zero to hold a whole period of any tone it reaches.
	pub fn next(&mut self, decision: Decision) -> i64 {
		let hop = self.hop as f64;
		let span = self.span as f64;
		self.until = self.hop;
		self.allowance = (self.allowance + CAP * hop).min(span);
		let direction = if decision.pace > 0.0 {
			1
		} else if decision.pace < 0.0 {
			-1
		} else {
			0
		};
		// A hold keeps the pace owed, so a lag flickering across half a hop still adds up to a splice.
		if direction == 0 {
			return 0;
		}
		if direction != self.direction {
			self.direction = direction;
			self.owed = 0.0;
		}
		self.owed = (self.owed + decision.pace * hop).clamp(-span, span);
		if !decision.urgent && f64::from(direction) * self.owed < hop {
			return 0;
		}

		// The crossfade reads a hop of natural continuation and a hop past the shift.
		let Some(ahead) = self.queued().checked_sub(self.hop) else {
			return 0;
		};
		let allowed = self.allowance.floor() as i64;
		let mut low = decision.low.max(-allowed).max(-(self.head as i64));
		let mut high = decision.high.min(allowed).min(ahead as i64);
		if !decision.urgent {
			low = low.max(self.owed.ceil() as i64 - self.hop as i64);
			high = high.min(self.owed.floor() as i64 + self.hop as i64);
		}
		// Every range from half its far end, or from half a hop, to that far end
		// holds a whole period of any tone it reaches, so its near end gives way
		// that far, to a hop short of the far end, rather than jump a tone's phase.
		// A splice onto the clock waits until it reaches a hop, as a spent
		// allowance or thin depth may not let it, so it keeps any period up to
		// one; an urgent bridge cannot wait.
		let hop = self.hop as i64;
		let (near, far) = if direction > 0 { (low, high) } else { (-high, -low) };
		if near > far || (!decision.urgent && far < hop) {
			return 0;
		}
		let near = near.min((far - hop).max((hop / 2).min((far + 1) / 2)));
		let (low, high) = if direction > 0 { (near, far) } else { (-far, -near) };
		let shift = self.search(low, high, direction);
		if shift == 0 {
			return 0;
		}
		self.shift = shift;
		self.faded = 0;
		// The depths noted before it, as the splice leaves them.
		for depth in &mut self.depths[..self.noted.min(TROUGHS)] {
			*depth -= shift as f64;
		}
		self.owed = (self.owed - shift as f64).clamp(-span, span);
		self.allowance -= shift.unsigned_abs() as f64;
		shift
	}

	/// Play up to `output`'s frames from the playhead, stopping at the next hop
	/// boundary, and return how many.
	pub fn read(&mut self, output: &mut [f32]) -> usize {
		self.advance(output.len() / self.channels, Some(output))
	}

	/// Drop up to `frames` of output as though played, deciding to hold at
	/// each hop boundary they cross, and return how many. The depths the trough
	/// noted no longer hold.
	pub fn discard(&mut self, frames: usize) -> usize {
		self.noted = 0;
		let mut done = 0;
		loop {
			done += self.advance(frames - done, None);
			if done == frames || !self.due() || self.queued() == 0 {
				return done;
			}
			self.next(HOLD);
		}
	}

	// Play, or drop without `output`, up to `frames` from the playhead,
	// stopping at the next hop boundary.
	fn advance(&mut self, frames: usize, mut output: Option<&mut [f32]>) -> usize {
		let channels = self.channels;
		let mut done = 0;
		while done < frames && self.until > 0 {
			if self.shift != 0 {
				let count = (frames - done).min(self.until);
				if let Some(output) = output.as_deref_mut() {
					let from = self.head + self.faded;
					let to = (from as i64 + self.shift) as usize;
					for i in 0..count {
						let weight = self.weights[self.faded + i];
						for channel in 0..channels {
							let a = self.input[(from + i) * channels + channel] as f64;
							let b = self.input[(to + i) * channels + channel] as f64;
							output[(done + i) * channels + channel] = (a * (1.0 - weight) + b * weight) as f32;
						}
					}
				}
				self.faded += count;
				self.until -= count;
				done += count;
				if self.faded == self.hop {
					self.head = (self.head as i64 + self.shift) as usize + self.hop;
					self.shift = 0;
					self.faded = 0;
				}
				continue;
			}
			let count = (frames - done).min(self.until).min(self.filled - self.head);
			if count == 0 {
				break;
			}
			if let Some(output) = output.as_deref_mut() {
				output[done * channels..(done + count) * channels]
					.copy_from_slice(&self.input[self.head * channels..(self.head + count) * channels]);
			}
			self.head += count;
			self.until -= count;
			done += count;
		}
		done
	}

	/// Keep at most `history` frames behind the playhead.
	fn compact(&mut self, history: usize) {
		let Some(drop) = self.head.checked_sub(history).filter(|&drop| drop > 0) else {
			return;
		};
		let channels = self.channels;
		self.input.copy_within(drop * channels..self.filled * channels, 0);
		self.head -= drop;
		self.filled -= drop;
	}

	/// The shift in `low..=high` whose hop best matches the natural
	/// continuation, by normalized correlation over every channel's samples
	/// together, so channels in opposite phase never cancel. Nearest first, so a
	/// tie keeps the smaller shift: every shift on the coarse grid, then every
	/// one within a step of the best. Zero when the range is empty.
	fn search(&mut self, low: i64, high: i64, direction: i8) -> i64 {
		if low > high {
			return 0;
		}
		let hop = self.hop;
		let channels = self.channels;
		let from = self.head as i64 + low.min(0);
		let length = (high.max(0) + hop as i64 - low.min(0)) as usize;
		for i in 0..length {
			let frame = (from as usize + i) * channels;
			let mut sum = 0.0;
			for &sample in &self.input[frame..frame + channels] {
				sum += sample as f64 * sample as f64;
			}
			self.energy[i + 1] = self.energy[i] + sum;
		}
		let natural = (self.head as i64 - from) as usize;
		let input = &self.input;
		let head = self.head * channels;
		let energy = &self.energy;
		let power = energy[natural + hop] - energy[natural];
		let similarity = |shift: i64| {
			// Repeating silence reaches into the previous hop and can echo speech that is no longer
			// part of this timeline. There is no useful correlation to preserve when slowing silence.
			if power == 0.0 && shift < 0 {
				return f64::NEG_INFINITY;
			}
			let at = (natural as i64 + shift) as usize;
			let shifted = (head as i64 + shift * channels as i64) as usize;
			let mut dot = 0.0;
			for i in 0..hop * channels {
				dot += input[head + i] as f64 * input[shifted + i] as f64;
			}
			let product = power * (energy[at + hop] - energy[at]);
			if product > 0.0 { dot / product.sqrt() } else { 0.0 }
		};

		let direction = i64::from(direction);
		let (near, far) = if direction > 0 { (low, high) } else { (high, low) };
		let step = self.step as i64;
		let mut best = near;
		let mut score = f64::NEG_INFINITY;
		let mut shift = near;
		while direction * (far - shift) >= 0 {
			let value = similarity(shift);
			if value > score {
				score = value;
				best = shift;
			}
			shift += direction * step;
		}
		let (start, end) = if direction > 0 {
			(low.max(best - step + 1), high.min(best + step - 1))
		} else {
			(high.min(best + step - 1), low.max(best - step + 1))
		};
		score = f64::NEG_INFINITY;
		let mut shift = start;
		while direction * (end - shift) >= 0 {
			let value = similarity(shift);
			if value > score {
				score = value;
				best = shift;
			}
			shift += direction;
		}
		best
	}
}

#[cfg(test)]
mod test;
