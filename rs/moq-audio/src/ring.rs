//! The queue between a PCM writer and a reader running on its own clock.
//!
//! The writer resamples to the reader's rate on the way in, so the queue holds
//! reader-rate frames and both its size and what it admits are counted in them.
//! It opens primed with silence to its latency, and either corrects a writer
//! that runs early or late by padding back up to the latency and trimming back
//! down to it, or stretches received audio onto the writer's clock (see
//! [`Producer::due`]) at a rate proportional to how far it trails it, skipping
//! audio that trails it too far onto it, and padding silence ahead of audio
//! that leads it too far until the clock arrives. An actual underrun refills
//! with emergency silence, which the stretch never plays, until one window is
//! queued again. A clock with a zero stretch turns the stretch off: the queue
//! plays as written, and a reader more than a window off the clock skips onto
//! it or pads silence until the clock reaches it.
//! A silence the writer declared is not an underrun: the reader fills it with
//! comfort noise, and the next utterance plays one latency after it resumes.
//! Neither end allocates, locks, or blocks after construction, so either may
//! run on an audio callback.

// The bus alone never flushes a ring or reads its depth; playback does, and the
// tests below cover both in every build.
#![cfg_attr(
	not(feature = "playback"),
	expect(dead_code, reason = "only playback flushes a ring or reads its depth")
)]

pub(crate) mod fade;
use fade::Source;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};
use std::time::Duration;

use ringbuf::traits::{Consumer as _, Observer as _, Producer as _, Split as _};
use ringbuf::{HeapCons, HeapProd, HeapRb};
use rubato::audioadapter_buffers::direct::InterleavedSlice;
use rubato::{Async, FixedAsync, PolynomialDegree, Resampler as _};

/// The most input frames resampled at once.
pub(crate) const CHUNK: usize = 512;

/// An instant on the host clock. The reader runs on the device thread, outside
/// any runtime, so both ends count time on the clock its callbacks play on.
#[expect(clippy::disallowed_types, reason = "the device thread runs on the host clock")]
pub(crate) type Instant = std::time::Instant;

/// The host clock's current instant.
#[expect(clippy::disallowed_methods, reason = "the device thread runs on the host clock")]
pub(crate) fn host() -> Instant {
	Instant::now()
}

/// How a queue is sized and corrected, in time at the reader's rate.
pub(crate) struct Config {
	/// Audio held between a push and the read that returns it.
	pub latency: Duration,
	/// The most audio held before pushes are dropped.
	pub capacity: Duration,
	/// How the queue corrects a writer that runs early or late.
	pub correction: Correction,
	/// Measure what plays, so a declared silence fills with comfort noise at
	/// its level. Without it a declared silence is plain silence, for a writer
	/// that never declares one.
	pub comfort: bool,
}

/// How a queue corrects a writer that runs early or late.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Correction {
	/// Play what was written at the latency, with no clock.
	Fixed {
		/// Pad with silence back up to the latency once the queue falls to a
		/// quarter of it.
		pad: bool,
		/// Trim back down to the latency once the queue fills three quarters of
		/// the room above it.
		trim: bool,
	},
	/// Time-stretch received audio onto the writer's clock. See
	/// [`Producer::due`].
	Stretch,
}

/// What a [`Producer::push`] did with its input.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Push {
	/// Every frame was queued.
	Ok,
	/// The reader has not read yet, so nothing was queued.
	NotReady,
	/// The queue filled, so only the first `accepted` input frames were queued.
	Overflow { accepted: usize },
	/// Every frame was queued, followed by `frames` of silence padding an underflow.
	Padded { frames: usize },
}

/// What a [`Consumer::read`] returned.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Read {
	/// The output was filled.
	Ok,
	/// The writer has not pushed yet, so the output is silence.
	NotReady,
	/// Only the first `frames` were queued; the rest of the output is silence.
	Underflow { frames: usize },
	/// Only the first `frames` were queued; the rest is a declared silence,
	/// filled with comfort noise.
	Comfort { frames: usize },
	/// The output was filled, then `frames` were discarded to trim the queue.
	Trimmed { frames: usize },
}

/// Which ends have started, so neither queues or plays audio for the other
/// before it exists.
#[derive(Default)]
struct Shared {
	/// The measured background RMS for a replacement device queue.
	background: AtomicU64,
	/// Frames the device delays a read by before it sounds. Reads are placed
	/// where they are heard, so the queue holds the target less this.
	heard: AtomicUsize,
	pushed: AtomicBool,
	read: AtomicBool,
	/// Effective input frames played or discarded, including stretch's length
	/// correction. One publication avoids sampling the ring and staging buffer
	/// on opposite sides of a window transfer.
	consumed: AtomicUsize,
	/// Frames of the writer's stream the reader has played or skipped:
	/// `consumed` before the stretch's length correction.
	played: AtomicUsize,
	/// `consumed` as of the last read in the low half, and the frame on the
	/// clock [`Consumer::read_at_frame`] counts at which that read's last frame
	/// is heard in the high half, each wrapping at 32 bits. One word, so a
	/// writer never pairs one read's position with another's end.
	drained: AtomicU64,
	/// The writer's end less `played`, at its latest push. Adding the reader's
	/// `played` less `consumed` gives the depth that push left, less what the
	/// stretch removed since: the level the stretch decides on.
	level: AtomicUsize,
	/// The writer's clock, once [`clocked`](Self::clocked): the writer's end
	/// less the frames from [`Producer::base`] to when it is due, modulo 2^32
	/// in the low half, and how far the reader may trail it before it skips
	/// ahead in the high half, zero turning the stretch off. One word, so the reader never pairs one anchor's
	/// clock with another's bound. Adding the frames to now less `consumed` to
	/// the clock gives how far the reader trails it.
	anchor: AtomicU64,
	clocked: AtomicBool,
	target: AtomicUsize,
	finished: AtomicBool,
	/// Declared silences, counted. See [`Producer::silence`].
	ends: AtomicU64,
	/// The resume the reader has yet to reach, [`PENDING`] set while there is one,
	/// with the count of ends reaching it clears in the other bits. See
	/// [`Producer::resume`].
	resume: AtomicU64,
	/// Where that resume starts, in written frames, and the comfort noise it
	/// plays there before the next utterance. Written only while none is pending.
	resume_at: AtomicUsize,
	resume_frames: AtomicUsize,
}

impl Shared {
	/// What the queue holds of the target: the rest is the device's delay
	/// after a read, which the target counts.
	fn queue(&self) -> usize {
		self.target
			.load(Ordering::Relaxed)
			.saturating_sub(self.heard.load(Ordering::Relaxed))
	}
}

/// Set in [`Shared::resume`] while a resume waits for the reader.
const PENDING: u64 = 1 << 63;

/// A queue resampling `input_rate` to `output_rate`, interleaved at `channels`.
///
/// # Panics
///
/// If either rate or `channels` is zero.
pub(crate) fn channel(channels: usize, input_rate: u32, output_rate: u32, config: Config) -> (Producer, Consumer) {
	assert!(channels > 0 && input_rate > 0 && output_rate > 0);

	let convert = (input_rate != output_rate).then(|| Box::new(Convert::new(channels, input_rate, output_rate)));

	// A zero latency primes nothing and keeps no depth, for a writer whose clock
	// already carries its own.
	let latency = if config.latency.is_zero() {
		0
	} else {
		let latency = ((config.latency.as_secs_f64() * output_rate as f64).round() as usize).max(1);
		// What the resampler holds back already delays the output, so the queue
		// primes only the remainder.
		let delay = convert.as_ref().map_or(0, |convert| convert.resampler.output_delay());
		latency.checked_sub(delay).filter(|&latency| latency > 0).unwrap_or(1)
	};
	// Below 50 Hz a chunk is one input frame, up to a second of output, so the
	// room above the latency must hold one chunk to admit it at all, and two so
	// that admitting one does not trigger a trim.
	let chunk = convert
		.as_ref()
		.map_or(0, |convert| convert.resampler.output_frames_max());
	let capacity = ((config.capacity.as_secs_f64() * output_rate as f64).round() as usize)
		.max(2 * latency)
		.max(latency + 2 * chunk);

	let (mut prod, cons) = HeapRb::<f32>::new(capacity * channels).split();
	prod.push_iter(std::iter::repeat_n(0.0, latency * channels));

	let (pad, trim) = match config.correction {
		Correction::Fixed { pad, trim } => (pad, trim),
		Correction::Stretch => (false, false),
	};
	let stretch = (config.correction == Correction::Stretch)
		.then(|| Box::new(crate::stretch::Stretch::new(output_rate, channels)));
	let shared = Arc::new(Shared {
		target: AtomicUsize::new(latency),
		heard: AtomicUsize::new(0),
		level: AtomicUsize::new(latency),
		..Default::default()
	});
	let base = host();
	let mut producer = Producer {
		ring: prod,
		holes: None,
		channels,
		rate: output_rate,
		base,
		convert,
		latency: config.latency,
		written: latency,
		pad: pad.then(|| latency * channels / 4),
		declared: false,
		resuming: false,
		shared: shared.clone(),
	};
	let mut consumer = Consumer {
		ring: cons,
		holes: None,

		fade: None,
		channels,
		rate: output_rate,
		base,
		now: 0,
		played: 0,
		stretch,
		staged: Staged::Media,
		refill: false,
		prime: latency,
		demand: 0,
		period: 0,
		position: 0,
		cleared: 0,
		cushioned: 0,
		comfort: crate::comfort::Comfort::new(output_rate, channels),
		measure: config.comfort,
		trim,
		padding: false,
		joined: false,
		skips: 0,
		skipping: false,
		trimmed: 0,
		accelerated: 0,
		shared,
	};
	if pad {
		// Padding is inserted after resampling, so one tag per queued frame
		// suffices even when the resampler holds a partial input chunk.
		let (tx, rx) = HeapRb::new(capacity).split();
		producer.holes = Some(tx);
		consumer.holes = Some(rx);
		mark(&mut producer.holes, latency, true);
	}
	(producer, consumer)
}

/// The writing end of a queue.
pub(crate) struct Producer {
	ring: HeapProd<f32>,
	holes: Option<HeapProd<bool>>,
	channels: usize,
	/// The reader's rate, which every queued frame is at.
	rate: u32,
	/// Where both ends count time from.
	base: Instant,
	/// Boxed, since the resampler state dwarfs the rest and a producer moves
	/// through the mixer's command channel by value.
	convert: Option<Box<Convert>>,
	/// The requested duration, preserved across device rate changes.
	latency: Duration,
	/// Output-rate frames admitted, including the initial cushion. Together
	/// with consumed this is a wrapping position, not a pair of queue snapshots.
	written: usize,
	/// Pad back up to the latency at or below this many samples.
	pad: Option<usize>,
	/// A silence was declared and no next utterance pushed since.
	declared: bool,
	/// The next push starts the next utterance. See [`resume`](Self::resume).
	resuming: bool,
	shared: Arc<Shared>,
}

fn clock_frames(duration: Duration, rate: u32) -> usize {
	((duration.as_nanos() * u128::from(rate) + 500_000_000) / 1_000_000_000) as usize
}

// Publish the classification before the corresponding PCM. Only
// the PCM ring grants credit, so the two cursors cannot race past one another.
fn mark(holes: &mut Option<HeapProd<bool>>, frames: usize, hole: bool) {
	if let Some(tags) = holes {
		let written = tags.push_iter(std::iter::repeat_n(hole, frames));
		debug_assert_eq!(written, frames);
	}
}

impl Producer {
	pub(crate) fn tag_device(&mut self, reader: &mut Consumer) {
		if let Some(convert) = &mut self.convert {
			convert.tag_input = true;
		}
		let delay = self.convert.as_ref().map_or(0, |c| c.resampler.output_delay());
		let block = self.convert.as_ref().map_or(0, |c| c.resampler.output_frames_max());
		// Tags may lead PCM by one partially filled resampler block and its filter delay.
		let (tx, rx) = HeapRb::new(self.ring.capacity().get() / self.channels + block + delay).split();
		self.holes = Some(tx);
		reader.holes = Some(rx);
		mark(&mut self.holes, self.written, false);
		mark(&mut self.holes, delay, true);
	}

	/// Declare that what was pushed so far is followed by a silence the writer
	/// announced. Once it has played, the reader fills with comfort noise rather
	/// than underflowing, until the utterance [`resume`](Self::resume) starts plays.
	/// Pushes before then continue the audio before the silence.
	pub(crate) fn silence(&mut self) {
		self.declared = true;
		self.shared.ends.fetch_add(1, Ordering::Release);
	}

	/// Start the next utterance with the next push. It plays one latency after
	/// that push, behind whatever is still queued, with comfort noise filling the
	/// wait, as a fresh queue's first push would behind its primed silence.
	pub(crate) fn resume(&mut self) {
		self.resuming = true;
	}

	/// Carry a declared silence over from the queue this one replaces.
	pub(crate) fn carry(&mut self, from: &Producer, reader: &mut Consumer) {
		let background = from.shared.background.load(Ordering::Relaxed);
		reader.comfort.restore(f64::from_bits(background));
		self.shared.background.store(background, Ordering::Relaxed);
		if from.declared {
			self.silence();
		}
		self.resuming = from.resuming;
	}

	/// A positioned bus knows the gap to play after the queued tail. Both
	/// ends are locked until the accompanying write has been pushed.
	pub(crate) fn resume_after(&mut self, gap: usize) {
		self.schedule(Some(gap));
	}

	/// Play the explicit bus gap or top the device up to its latency.
	fn schedule(&mut self, gap: Option<usize>) {
		// The resampler's tail belongs to the audio before the silence.
		if let Some(convert) = &mut self.convert {
			let before = convert.emitted;
			convert.flush(&mut self.ring, &mut self.holes);
			self.written = self.written.wrapping_add((convert.emitted - before) as usize);
		}
		self.declared = false;

		let ends = self.shared.ends.load(Ordering::Relaxed);
		// Snapshot the pending marker before the playhead. If the callback
		// clears it during the update, recompute the remaining cushion.
		let frames = loop {
			let state = self.shared.resume.load(Ordering::Acquire);
			let queued = self.written.wrapping_sub(self.shared.consumed.load(Ordering::Acquire));
			let frames = gap.unwrap_or_else(|| self.shared.queue().saturating_sub(queued));
			if state & PENDING == 0 {
				break frames;
			}
			// The reader has yet to reach the previous resume, so two declared
			// silences fall within one latency. That resume clears this end too,
			// and it already topped the queue up to the latency, so only a target
			// raised since leaves anything to wait, in plain silence: a resume's
			// place is published only while none is pending.
			match self
				.shared
				.resume
				.compare_exchange(state, PENDING | ends, Ordering::AcqRel, Ordering::Acquire)
			{
				Ok(_) => {
					let frames = frames.min(self.ring.vacant_len() / self.channels);
					mark(&mut self.holes, frames, true);
					let samples = self.ring.push_iter(std::iter::repeat_n(0.0, frames * self.channels));
					self.written = self.written.wrapping_add(samples / self.channels);
					return;
				}
				Err(_) => continue,
			}
		};
		self.shared.resume_at.store(self.written, Ordering::Relaxed);
		self.shared.resume_frames.store(frames, Ordering::Relaxed);
		self.shared.resume.store(PENDING | ends, Ordering::Release);
		self.written = self.written.wrapping_add(frames);
	}

	/// Queue interleaved input, resampling it on the way in.
	///
	/// Input frames are admitted only while their output has room, so a full
	/// queue drops the newest audio rather than overwriting what is queued.
	pub(crate) fn push(&mut self, input: &[f32]) -> Push {
		self.push_pcm(input, false)
	}

	pub(crate) fn push_pcm(&mut self, input: &[f32], hole: bool) -> Push {
		if !self.shared.read.load(Ordering::Relaxed) {
			return Push::NotReady;
		}
		let push = self.queue(input, hole);
		self.shared.pushed.store(true, Ordering::Release);
		let level = self.head().wrapping_sub(self.shared.played.load(Ordering::Relaxed));
		self.shared.level.store(level, Ordering::Relaxed);
		push
	}

	fn queue(&mut self, input: &[f32], hole: bool) -> Push {
		if input.len() >= self.channels && std::mem::take(&mut self.resuming) {
			self.schedule(None);
		}

		let frames = input.len() / self.channels;
		let input = &input[..frames * self.channels];
		let accepted = match &mut self.convert {
			Some(convert) => {
				let before = convert.emitted;
				let accepted = convert.push(&mut self.ring, input, &mut self.holes, hole);
				self.written = self.written.wrapping_add((convert.emitted - before) as usize);
				accepted
			}
			None => {
				let accepted = frames.min(self.ring.vacant_len() / self.channels);
				mark(&mut self.holes, accepted, hole);
				self.ring.push_slice(&input[..accepted * self.channels]);
				self.written = self.written.wrapping_add(accepted);
				accepted
			}
		};
		if accepted < frames {
			return Push::Overflow { accepted };
		}

		if let Some(pad) = self.pad {
			let queued = self.ring.occupied_len();
			let target = self.shared.queue() * self.channels;
			if queued <= pad && queued < target {
				mark(&mut self.holes, (target - queued) / self.channels, true);
				let samples = self.ring.push_iter(std::iter::repeat_n(0.0, target - queued));
				self.written = self.written.wrapping_add(samples / self.channels);
				return Push::Padded {
					frames: samples / self.channels,
				};
			}
		}

		Push::Ok
	}

	/// Where the audio pushed so far ends, in frames: what was queued, and what
	/// the resampler still owes for input it holds.
	fn head(&self) -> usize {
		let owed = self.convert.as_ref().map_or(0, |convert| convert.owed());
		self.written.wrapping_add(owed)
	}

	/// Anchor what was pushed so far to the writer's clock: its end is due to
	/// play at `at`. The stretch then plays the queue onto that clock, and the
	/// reader skips audio trailing it by more than `stretch` onto it. A zero
	/// `stretch` turns the stretch off. Without an anchor, the latency is the
	/// clock.
	pub(crate) fn due(&mut self, at: Instant, stretch: Duration) {
		let frames = |duration| clock_frames(duration, self.rate);
		let at = match at.checked_duration_since(self.base) {
			Some(since) => frames(since),
			None => frames(self.base - at).wrapping_neg(),
		};
		self.due_frame(at, frames(stretch));
	}

	/// [`due`](Self::due) on a clock counted in frames, wrapping, for a writer
	/// whose reader passes the same clock to [`Consumer::read_at_frame`].
	pub(crate) fn due_frame(&mut self, at: usize, stretch: usize) {
		// Within a few seconds of the writer's end, unless the caller's clock is
		// off by hours, which saturates rather than wraps.
		let clock = self.head().wrapping_sub(at) as u32;
		let stretch = u32::try_from(stretch).unwrap_or(u32::MAX);
		// Released, so a reader that sees it also sees the target set before it.
		self.shared
			.anchor
			.store(u64::from(stretch) << 32 | u64::from(clock), Ordering::Release);
		self.shared.clocked.store(true, Ordering::Release);
	}

	/// Convert silence until the resampler has emitted the full duration of
	/// everything pushed so far, returning false if the queue filled first.
	///
	/// The resampler only converts whole chunks and its filter lags its input,
	/// so the end of a stream otherwise sits inside it until more input arrives.
	pub(crate) fn flush(&mut self) -> bool {
		let flushed = match &mut self.convert {
			Some(convert) if self.shared.read.load(Ordering::Relaxed) => {
				let before = convert.emitted;
				let flushed = convert.flush(&mut self.ring, &mut self.holes);
				self.written = self.written.wrapping_add((convert.emitted - before) as usize);
				flushed
			}
			_ => true,
		};
		self.shared.finished.store(true, Ordering::Relaxed);
		flushed
	}

	/// Change the target without reallocating the queue. Leave one stretch window
	/// of headroom so the callback can still receive new PCM at the target.
	pub(crate) fn set_latency(&mut self, latency: Duration) -> bool {
		let frames = (latency.as_secs_f64() * self.rate as f64).round() as usize;
		if frames == 0 {
			return false;
		}
		let delay = self
			.convert
			.as_ref()
			.map_or(0, |convert| convert.resampler.output_delay());
		let frames = frames.saturating_sub(delay).max(1);
		let window = self.rate as usize * 30 / 1000;
		if frames == 0 || frames + window >= self.ring.capacity().get() / self.channels {
			return false;
		}
		self.shared.target.store(frames, Ordering::Relaxed);
		self.latency = latency;
		true
	}

	pub(crate) fn latency(&self) -> Duration {
		self.latency
	}

	/// Frames at the reader's rate the queue still has room for.
	pub(crate) fn vacant(&self) -> usize {
		self.ring.vacant_len() / self.channels
	}

	/// How much audio is queued ahead of the reader.
	#[cfg(test)]
	pub(crate) fn buffered(&self) -> Duration {
		Duration::from_secs_f64(
			self.written.wrapping_sub(self.shared.consumed.load(Ordering::Relaxed)) as f64 / self.rate as f64,
		)
	}

	/// How long after `now` the last frame written is heard: what is queued,
	/// plus what the last read took that has yet to sound, since a read is
	/// placed at the instant its first frame is heard.
	pub(crate) fn heard_in(&self, now: Instant) -> Duration {
		let drained = self.shared.drained.load(Ordering::Relaxed);
		let queued = (self.head() as u32).wrapping_sub(drained as u32);
		let now = clock_frames(now.saturating_duration_since(self.base), self.rate);
		let sounding = ((drained >> 32) as u32).wrapping_sub(now as u32) as i32;
		Duration::from_secs_f64((queued as f64 + sounding.max(0) as f64) / self.rate as f64)
	}
}

/// Converts whole chunks of input to the reader's rate.
struct Convert {
	resampler: Async<f32>,
	channels: usize,
	/// Input frames per conversion.
	chunk: usize,
	/// One chunk of interleaved input, filled across pushes.
	input: Vec<f32>,
	/// Frames of `input` filled so far.
	pending: usize,
	/// Room for the most interleaved output one chunk produces.
	output: Vec<f32>,
	input_rate: u32,
	output_rate: u32,
	/// Device holes follow the input through the filter delay. Fixed padding
	/// instead tags exactly the output chunks committed to the ring.
	tag_input: bool,
	/// Input frames admitted and output frames emitted, which together say how
	/// much output the input is still owed.
	fed: u64,
	emitted: u64,
}

impl Convert {
	fn new(channels: usize, input_rate: u32, output_rate: u32) -> Self {
		// At most 20 ms of input, so one chunk's output stays bounded by the
		// reader's rate however low the input's rate is.
		let chunk = (input_rate as usize / 50).clamp(1, CHUNK);
		// At sub-audio rates a 128-tap filter can hold minutes of output.
		// Interpolation alone suffices for those upsampling ratios.
		let resampler = if chunk < crate::resample::SINC_LEN && input_rate < output_rate {
			Async::new_poly(
				output_rate as f64 / input_rate as f64,
				1.0,
				PolynomialDegree::Linear,
				chunk,
				channels,
				FixedAsync::Input,
			)
		} else {
			crate::resample::Resampler::sinc(input_rate, output_rate, channels as u32, chunk, 1.0)
		}
		.expect("nonzero rates and chunk");
		let output = vec![0.0; resampler.output_frames_max() * channels];

		Self {
			resampler,
			channels,
			chunk,
			input: vec![0.0; chunk * channels],
			pending: 0,
			output,
			input_rate,
			output_rate,
			tag_input: false,
			fed: 0,
			emitted: 0,
		}
	}

	/// Buffer `input` and convert each chunk it completes, returning how many
	/// input frames were admitted.
	///
	/// A chunk is completed only when the ring has room for exactly what
	/// converting it will produce, so admission never outruns the ring in
	/// either direction of conversion.
	fn push(
		&mut self,
		ring: &mut HeapProd<f32>,
		input: &[f32],
		holes: &mut Option<HeapProd<bool>>,
		hole: bool,
	) -> usize {
		let channels = self.channels;
		let frames = input.len() / channels;
		let mut accepted = 0;
		while accepted < frames {
			let take = (self.chunk - self.pending).min(frames - accepted);
			if self.pending + take == self.chunk && ring.vacant_len() < self.resampler.output_frames_next() * channels {
				break;
			}

			self.input[self.pending * channels..(self.pending + take) * channels]
				.copy_from_slice(&input[accepted * channels..(accepted + take) * channels]);
			self.tag(holes, take, hole);
			self.pending += take;
			accepted += take;

			if self.pending == self.chunk {
				self.convert(ring, holes);
			}
		}

		accepted
	}

	/// Output frames the input admitted so far is still owed, the filter's lag
	/// included.
	fn owed(&self) -> usize {
		let owed = (self.fed as u128 * self.output_rate as u128 / self.input_rate as u128) as u64
			+ self.resampler.output_delay() as u64;
		owed.saturating_sub(self.emitted) as usize
	}

	/// Pad with silence a chunk at a time until the output covers the filter's
	/// lag and the input's whole duration, returning false if the ring filled
	/// first.
	fn flush(&mut self, ring: &mut HeapProd<f32>, holes: &mut Option<HeapProd<bool>>) -> bool {
		// A stream that never started owes no tail, not even the filter's lag.
		if self.fed == 0 {
			return true;
		}

		let owed = (self.fed as u128 * self.output_rate as u128).div_ceil(self.input_rate as u128)
			+ self.resampler.output_delay() as u128;
		while (self.emitted as u128) < owed {
			if ring.vacant_len() < self.resampler.output_frames_next() * self.channels {
				return false;
			}
			self.input[self.pending * self.channels..].fill(0.0);
			// The padding is input too, so a later flush, after the next utterance,
			// owes that utterance's tail rather than counting this padding against it.
			self.tag(holes, self.chunk - self.pending, true);
			self.convert(ring, holes);
		}
		true
	}

	fn tag(&mut self, holes: &mut Option<HeapProd<bool>>, frames: usize, hole: bool) {
		let scale = |fed: u64| (fed as u128 * self.output_rate as u128).div_ceil(self.input_rate as u128) as usize;
		let before = scale(self.fed);
		self.fed += frames as u64;
		if self.tag_input {
			mark(holes, scale(self.fed).wrapping_sub(before), hole);
		}
	}

	fn convert(&mut self, ring: &mut HeapProd<f32>, holes: &mut Option<HeapProd<bool>>) {
		let channels = self.channels;
		let input = InterleavedSlice::new(&self.input, channels, self.chunk).expect("input sized to one chunk");
		let room = self.output.len() / channels;
		let mut output =
			InterleavedSlice::new_mut(&mut self.output, channels, room).expect("output sized to the largest chunk");
		let (_, frames) = self
			.resampler
			.process_into_buffer(&input, &mut output, None)
			.expect("buffers sized at construction");

		if !self.tag_input {
			mark(holes, frames, false);
		}
		let pushed = ring.push_slice(&self.output[..frames * channels]);
		debug_assert_eq!(pushed, frames * channels, "admission reserved room for the chunk");
		self.emitted += frames as u64;
		self.pending = 0;
	}
}

/// A stretch window never spans two of these regions.
#[derive(Clone, Copy, PartialEq)]
enum Staged {
	Prime,
	Hole,
	Media,
}

/// The reading end of a queue.
pub(crate) struct Consumer {
	pub(crate) fade: Option<fade::Fade>,
	ring: HeapCons<f32>,
	holes: Option<HeapCons<bool>>,

	channels: usize,
	rate: u32,
	/// Where both ends count time from.
	base: Instant,
	/// Frames from `base` to the start of the current read.
	now: usize,
	/// See [`Shared::played`].
	played: usize,
	stretch: Option<Box<crate::stretch::Stretch>>,
	/// What the stretch currently holds.
	staged: Staged,
	/// An actual underrun waits for one window of received PCM and the read
	/// that plays it, emitting emergency silence directly rather than putting
	/// it through the stretch.
	refill: bool,
	/// The startup cushion is silence, not received audio to stretch.
	prime: usize,
	/// Frames left in the device's callback as of the current read.
	demand: usize,
	period: usize,
	/// Frames taken off the ring plus the comfort noise of each resume played
	/// out: the writer's `written`, as far as the reader has reached.
	position: usize,
	/// The count of declared ends the last resume reached clears.
	cleared: u64,
	/// Comfort noise already played at the pending resume.
	cushioned: usize,
	comfort: crate::comfort::Comfort,
	/// Whether the comfort noise measures what plays; unmeasured, it fills plain silence.
	measure: bool,
	/// Trim once the queue fills three quarters of the target's headroom.
	trim: bool,
	/// Whether the last read padded silence toward the clock, which continues
	/// until the clock reaches the reader.
	padding: bool,
	/// Whether received audio has played on the clock, or been snapped through
	/// onto it. Until then, nothing trailing the clock was heard, so a join
	/// lands on it past one hop either way rather than at the bound.
	joined: bool,
	/// Trims that discarded pushed audio, ever: each unclocked trim, and each
	/// continuous late episode of clocked catch-up, however many reads it spans.
	skips: u64,
	/// Whether a clocked catch-up is already being counted as one skip episode.
	skipping: bool,
	/// Received frames [`Read::Trimmed`] discarded, ever.
	trimmed: u64,
	/// Frames the stretch removed by speeding up, ever.
	accelerated: u64,
	shared: Arc<Shared>,
}

impl Consumer {
	pub(crate) fn smooth(&mut self) {
		self.fade
			.get_or_insert_with(|| fade::Fade::new(self.rate, self.channels));
	}

	fn render(&mut self, source: Source, samples: &mut [f32]) {
		if let Some(fade) = &mut self.fade {
			fade.render(source, samples);
		}
	}

	/// Note that the device sounds what is read `frames` after the read, which
	/// the target counts and the queue therefore does not hold.
	pub(crate) fn heard(&mut self, frames: usize) {
		self.shared.heard.store(frames, Ordering::Relaxed);
	}

	/// Fill `output` with queued interleaved frames, and silence past them.
	pub(crate) fn read(&mut self, output: &mut [f32]) -> Read {
		let demand = output.len() / self.channels;
		self.read_at(output, host(), demand, demand)
	}

	/// [`read`](Self::read), starting at `now`, with `demand` frames left in
	/// the device's callback from there, which may outlast `output`: a refill
	/// after an underrun waits until they are queued.
	pub(crate) fn read_at(&mut self, output: &mut [f32], now: Instant, demand: usize, period: usize) -> Read {
		let now = clock_frames(now.saturating_duration_since(self.base), self.rate);
		self.read_at_frame(output, now, demand, period)
	}

	/// [`read_at`](Self::read_at) on the frame clock [`Producer::due_frame`] counts.
	pub(crate) fn read_at_frame(&mut self, output: &mut [f32], now: usize, demand: usize, period: usize) -> Read {
		self.period = period;
		self.read_period(output, now, demand)
	}

	/// A bus waits for a dry write's position without advancing the ring.
	/// A pending resume keeps its declared silence through this wait.
	pub(crate) fn fill_lead(&mut self, output: &mut [f32]) {
		if self.declared() && self.resume().is_some() {
			self.comfort.fill(output);
		} else {
			output.fill(0.0);
		}
	}

	fn read_period(&mut self, output: &mut [f32], now: usize, demand: usize) -> Read {
		let read = self.read_frames(output, now, demand);
		if self.holes.is_some() && self.stretch.is_some() {
			self.shared
				.background
				.store(self.comfort.background().to_bits(), Ordering::Relaxed);
		}
		// Published once the whole read is done: what it consumed sounds by its end.
		let end = now.wrapping_add(output.len() / self.channels);
		let drained = (end as u32 as u64) << 32 | self.playhead() as u32 as u64;
		self.shared.drained.store(drained, Ordering::Relaxed);
		read
	}

	fn read_frames(&mut self, output: &mut [f32], now: usize, demand: usize) -> Read {
		self.start();
		self.demand = demand;
		self.now = now;
		let whole = output.len() - output.len() % self.channels;
		output[whole..].fill(0.0);
		if !self.shared.pushed.load(Ordering::Acquire) {
			// A silence declared before any audio, as for a listener joining a muted talker.
			if self.declared() {
				self.comfort.fill(&mut output[..whole]);
				self.render(Source::Comfort, &mut output[..whole]);
				return Read::Comfort { frames: 0 };
			}
			output.fill(0.0);
			return Read::NotReady;
		}

		// Nothing was heard off the clock before a join, so a join snaps onto it
		// past the hop the stretch leaves alone, whichever way it is off.
		let joined = self.joined;
		let skipped = self.skip(joined);
		if skipped > 0
			&& let Some(fade) = &mut self.fade
		{
			fade.cut();
		}
		let padded = self.padding(joined).min(whole / self.channels) * self.channels;
		output[..padded].fill(0.0);
		self.render(Source::Quiet, &mut output[..padded]);
		let read = padded + self.fill(&mut output[padded..whole], padded / self.channels);
		if read < whole {
			if self.declared() {
				self.comfort.fill(&mut output[read..whole]);
				self.render(Source::Comfort, &mut output[read..whole]);
				return Read::Comfort {
					frames: read / self.channels,
				};
			}
			output[read..whole].fill(0.0);
			self.render(Source::Quiet, &mut output[read..whole]);
			self.forget();
			self.refill = self.stretch.is_some();
			return Read::Underflow {
				frames: read / self.channels,
			};
		}

		if skipped > 0 {
			return Read::Trimmed { frames: skipped };
		}

		if self.trim {
			let queued = self.available();
			let latency = self.shared.target.load(Ordering::Relaxed);
			let capacity = self.ring.capacity().get() / self.channels;
			let trim = latency + (capacity - latency) * 3 / 4;
			if queued >= trim && queued > latency {
				let frames = queued - latency;
				self.skips += 1;
				self.trimmed += self.discard(frames) as u64;
				if let Some(fade) = &mut self.fade {
					fade.cut();
				}
				return Read::Trimmed { frames };
			}
		}

		Read::Ok
	}

	/// The playhead on the writer's stream: what was taken off the ring and the
	/// comfort noise played, less the input the stretch holds past the
	/// playhead, a crossfade's played share mapped onto the input it shifts to.
	fn playhead(&self) -> usize {
		let staged = self.stretch.as_ref().map_or(0, |stretch| stretch.ahead());
		self.position.wrapping_add(self.cushioned).wrapping_sub(staged)
	}

	/// How far the reader trails the clock `elapsed` frames into this read,
	/// negative when ahead, and how far it may before it skips onto it, zero
	/// turning the stretch off. Without a clock, the latency is where the
	/// reader belongs, by the depth the latest push left, and the bound is three
	/// quarters of the headroom above it.
	fn lag(&self, elapsed: usize) -> (i64, i64) {
		let playhead = self.playhead();
		if self.shared.clocked.load(Ordering::Acquire) {
			let anchor = self.shared.anchor.load(Ordering::Acquire);
			// Only the difference is signed. Both absolute clocks can wrap many times.
			let clock = anchor as u32;
			let lag = clock
				.wrapping_add(self.now.wrapping_add(elapsed) as u32)
				.wrapping_sub(playhead as u32) as i32;
			return (lag as i64, (anchor >> 32) as i64);
		}
		// The target counts the device's delay, which the queue does not hold,
		// though it still holds at least the callback being read.
		let target = self
			.shared
			.queue()
			.max(self.demand.min(self.shared.target.load(Ordering::Relaxed)));
		let level = self
			.shared
			.level
			.load(Ordering::Relaxed)
			.wrapping_add(self.played)
			.wrapping_sub(playhead) as isize;
		let capacity = self.ring.capacity().get() / self.channels;
		(
			(level - target as isize) as i64,
			(capacity.saturating_sub(target) * 3 / 4) as i64,
		)
	}

	/// Received audio ahead of the playhead: what the ring and the stretch hold.
	fn depth(&self) -> usize {
		self.ring.occupied_len() / self.channels + self.stretch.as_ref().map_or(0, |stretch| stretch.available())
	}

	/// Skip what trails the clock by more than its bound, or one window when
	/// that is larger, onto the clock (without a clock, what passes the bound
	/// by a window, back to it), returning the frames skipped. Less than that is
	/// the stretch's to catch up. Before it `joined`, past one hop. A finished
	/// or silenced stream plays as written.
	fn skip(&mut self, joined: bool) -> usize {
		let Some((hop, window)) = self.stretch.as_ref().map(|stretch| (stretch.hop, stretch.window)) else {
			return 0;
		};
		if self.shared.finished.load(Ordering::Relaxed) || self.declared() {
			self.skipping = false;
			return 0;
		}
		let (lag, bound) = self.lag(0);
		let late = if !self.shared.clocked.load(Ordering::Acquire) {
			// A window past the bound back to it, so a level hovering there skips no scraps.
			if lag > bound.saturating_add(window as i64) {
				lag - bound
			} else {
				0
			}
		} else if lag > if joined { bound.max(window as i64) } else { hop as i64 } {
			lag
		} else {
			0
		};
		if late == 0 {
			if !self.shared.clocked.load(Ordering::Acquire) {
				self.skipping = false;
			}
			return 0;
		}
		// Discarding plays out a crossfade in progress, which lands the playhead
		// off the one it maps to by what the crossfade's rest still shifts.
		let mapping = self
			.stretch
			.as_ref()
			.map_or(0, |stretch| stretch.ahead() as i64 - stretch.available() as i64);
		let available = self.available();
		let pushed = self.discard((late - mapping).max(0) as usize);
		// A join inside the startup silence shortens it, which drops nothing heard.
		if pushed == 0 {
			return 0;
		}
		// Snapping through received audio lands on the clock, even if nothing is
		// left to play: what arrives late next is the stretch's, not another snap.
		self.join(true);
		let clocked = self.shared.clocked.load(Ordering::Acquire);
		if !clocked || !self.skipping {
			self.skips += 1;
		}
		// Keep an unfinished clocked catch-up in the same episode. Once the
		// discarded audio reaches the clock's bound, the next outage is new.
		self.skipping = clocked && (self.lag(0).0 > bound.max(window as i64) || self.available() == 0);
		self.trimmed += pushed as u64;
		available - self.available()
	}

	/// Whether the stretch may alter what plays: always, until a clock with a
	/// zero stretch turns it off.
	fn stretching(&self) -> bool {
		!self.shared.clocked.load(Ordering::Acquire) || self.shared.anchor.load(Ordering::Acquire) >> 32 != 0
	}

	/// Frames of silence a jump starting at `now` crosses before consuming
	/// queued audio, using the same decision as a read at that position.
	pub(crate) fn padding_at_frame(&mut self, now: usize) -> usize {
		self.now = now;
		self.padding(self.joined)
	}

	/// Forget a wait for the clock that a jump crossed, so the next read decides
	/// afresh whether the queue is early enough to need one.
	pub(crate) fn end_padding(&mut self) {
		self.padding = false;
	}

	/// Frames of silence ahead of the queue once the reader is ahead of the clock by
	/// more than its bound, or one window when that is larger, as a target rise
	/// leaves it, until the clock reaches it.
	/// Less than that is the stretch's to slow down onto. Before it `joined`,
	/// past one hop. A tail before a declared or finished end is never skipped,
	/// but it still waits for the clock rather than playing early.
	fn padding(&mut self, joined: bool) -> usize {
		let Some((hop, window)) = self.stretch.as_ref().map(|stretch| (stretch.hop, stretch.window)) else {
			return 0;
		};
		let (lag, bound) = self.lag(0);
		let lead = -lag;
		// A finished queue never refills, so a refill an earlier underrun left pending holds nothing back.
		let refilling = self.refill && !self.shared.finished.load(Ordering::Relaxed);
		let eligible = self.shared.clocked.load(Ordering::Acquire) && !refilling && self.available() > 0;
		let threshold = if joined { bound.max(window as i64) } else { hop as i64 };
		self.padding = eligible && lead > if self.padding { 0 } else { threshold };
		if self.padding { lead as usize } else { 0 }
	}

	/// Whether running dry now is a silence the writer declared: an end it has
	/// not resumed from, on a queue that is not playing out its last samples.
	fn declared(&self) -> bool {
		self.shared.ends.load(Ordering::Acquire) != self.cleared && !self.shared.finished.load(Ordering::Relaxed)
	}

	/// The pending resume, as the frames queued ahead of it and its comfort noise
	/// still to play.
	///
	/// Read the ring's length before calling this: the writer publishes a resume
	/// before pushing what follows it, so a length that includes those frames
	/// guarantees the resume is visible too.
	fn resume(&self) -> Option<(usize, usize)> {
		if self.shared.resume.load(Ordering::Acquire) & PENDING == 0 {
			return None;
		}
		let at = self.shared.resume_at.load(Ordering::Relaxed);
		let frames = self.shared.resume_frames.load(Ordering::Relaxed);
		Some((at.wrapping_sub(self.position), frames - self.cushioned))
	}

	/// Play up to `frames` of the pending resume's comfort noise into `output`,
	/// or skip them when it is `None`, and clear its ends once it is done.
	fn cushion(&mut self, output: Option<&mut [f32]>, frames: usize) -> usize {
		let left = self.shared.resume_frames.load(Ordering::Relaxed) - self.cushioned;
		let frames = frames.min(left);
		if let Some(output) = output {
			self.comfort.fill(&mut output[..frames * self.channels]);
			self.render(Source::Comfort, &mut output[..frames * self.channels]);
			self.played = self.played.wrapping_add(frames);
		}
		self.cushioned += frames;
		if frames == left {
			self.position = self.position.wrapping_add(self.cushioned);
			self.cushioned = 0;
			self.shared.consumed.store(self.position, Ordering::Release);
			self.cleared = self.shared.resume.swap(0, Ordering::AcqRel) & !PENDING;
			// A skipped or empty cushion can put two utterances directly adjacent.
			if let Some(fade) = &mut self.fade {
				fade.cut();
			}
			// The next utterance follows, which no splice reaches back across.
			if let Some(stretch) = &mut self.stretch {
				stretch.forget();
			}
		}
		frames
	}

	/// Fill `output` from the queue, returning the samples written.
	fn fill(&mut self, output: &mut [f32], padded: usize) -> usize {
		if self.refill && !self.shared.finished.load(Ordering::Relaxed) {
			// One window for the stretch and what is left of the device's
			// callback: the least that resumes without running dry again at
			// once, and never more than the start waits for. Slowing down then
			// rebuilds the depth rather than this wait.
			let window = self.stretch.as_ref().map_or(0, |stretch| stretch.window);
			let cushion = (window + self.demand).min(self.shared.target.load(Ordering::Relaxed));
			// Nothing more comes before a declared silence, so its tail plays now.
			if !self.declared() && self.available() < cushion {
				return 0;
			}
			self.refill = false;
		}
		let channels = self.channels;
		let mut done = 0;
		while done < output.len() {
			if self.stretch.is_none() {
				let mut frames = self.ring.occupied_len() / channels;
				if let Some((ahead, _)) = self.resume() {
					if ahead == 0 {
						let room = (output.len() - done) / channels;
						done += self.cushion(Some(&mut output[done..]), room) * channels;
						continue;
					}
					frames = frames.min(ahead);
				}
				let mut frames = frames.min((output.len() - done) / channels);
				if frames == 0 {
					break;
				}
				// A single read can span both edges of producer padding.
				let mut quiet = self.prime > 0;
				if let Some(tags) = &mut self.holes {
					quiet = *tags.first().expect("tags precede PCM");
					frames = tags.iter().take(frames).take_while(|&&tag| tag == quiet).count();
					tags.skip(frames);
				} else if quiet {
					frames = frames.min(self.prime);
				}
				let read = self.ring.pop_slice(&mut output[done..done + frames * channels]);
				debug_assert_eq!(read, frames * channels);
				self.prime = self.prime.saturating_sub(frames);
				self.join(!quiet);
				let samples = &mut output[done..done + read];
				if self.measure && !quiet {
					self.comfort.played(samples);
				}
				self.render(if quiet { Source::Quiet } else { Source::Media }, samples);
				self.position = self.position.wrapping_add(frames);
				self.played = self.played.wrapping_add(frames);
				done += read;
				continue;
			}

			self.feed((output.len() - done) / channels);
			if self.stretch.as_ref().is_some_and(|stretch| stretch.due()) {
				let decision = self.decision(padded + done / channels);
				let stretch = self.stretch.as_mut().expect("checked above");
				self.accelerated += stretch.next(decision).max(0) as u64;
			}
			let stretch = self.stretch.as_mut().expect("checked above");
			let frames = stretch.read(&mut output[done..]);
			if frames == 0 {
				// What precedes a resume has played, so its comfort noise is next.
				if let Some((0, _)) = self.resume() {
					// The previous tail must play, but its wait need not delay an
					// utterance already due on the shared clock.
					if self.shared.clocked.load(Ordering::Acquire) {
						let late = self.lag(padded + done / channels).0.max(0) as usize;
						if late > 0 {
							self.cushion(None, late);
							continue;
						}
					}
					let room = (output.len() - done) / channels;
					done += self.cushion(Some(&mut output[done..]), room) * channels;
					continue;
				}
				break;
			}
			if self.staged == Staged::Hole {
				// Remove filter ringing in a hole before blending across its edges.
				output[done..done + frames * channels].fill(0.);
			}
			self.join(self.staged == Staged::Media);
			if self.staged == Staged::Media && self.shared.clocked.load(Ordering::Acquire) {
				// The playhead is already past these frames, so the clock must be too.
				let (lag, bound) = self.lag(padded + done / channels + frames);
				let window = self.stretch.as_ref().map_or(0, |stretch| stretch.window);
				if lag <= bound.max(window as i64) {
					self.skipping = false;
				}
			}
			if self.measure && self.staged == Staged::Media {
				self.comfort.played(&output[done..done + frames * channels]);
			}
			self.render(
				if self.staged != Staged::Media {
					Source::Quiet
				} else {
					Source::Media
				},
				&mut output[done..done + frames * channels],
			);
			done += frames * channels;
			self.played = self.played.wrapping_add(frames);
		}
		self.shared.consumed.store(self.playhead(), Ordering::Relaxed);
		self.shared.played.store(self.played, Ordering::Relaxed);
		done
	}

	/// Note whether received audio just played or was snapped through, which
	/// joins the clock once one is set: a later read must not snap again over
	/// what was heard.
	fn join(&mut self, received: bool) {
		self.joined |= received && self.shared.clocked.load(Ordering::Acquire);
	}

	/// What the hop starting `elapsed` frames into this read decides: hold for
	/// startup cushion, a finished or declared tail, or a stretch turned off.
	fn decision(&mut self, elapsed: usize) -> crate::stretch::Decision {
		if self.staged != Staged::Media
			|| self.shared.finished.load(Ordering::Relaxed)
			|| self.declared()
			|| !self.stretching()
		{
			return crate::stretch::HOLD;
		}
		let (lag, bound) = self.lag(elapsed);
		let depth = self.depth() as f64;
		let trough = self.stretch.as_mut().expect("deciding a stretch").trough(depth);
		crate::stretch::decide(
			self.rate,
			crate::stretch::Inputs {
				lag: lag as f64,
				depth,
				trough,
				bound: bound as f64,
				read: self.period as f64,
			},
		)
	}

	/// Top the stretch up off the ring: one window past where its playhead
	/// starts while it may stretch, or only the `need` this read plays. It holds
	/// either startup cushion or received audio, switching once it has played
	/// out, and never reaches past a pending resume, so no splice crosses a
	/// boundary between them.
	fn feed(&mut self, need: usize) {
		let channels = self.channels;
		let primed = self.prime > 0;
		let stretching =
			!primed && !self.shared.finished.load(Ordering::Relaxed) && !self.declared() && self.stretching();
		// The ring's length before the resume, as `resume` requires.
		let occupied = self.ring.occupied_len() / channels;
		let resume = self.resume().map(|(ahead, _)| ahead);
		let stretch = self.stretch.as_mut().expect("feeding the stretch");
		let hole = occupied > 0 && self.holes.as_ref().is_some_and(|tags| tags.first() == Some(&true));
		let region = if primed {
			Staged::Prime
		} else if hole {
			Staged::Hole
		} else {
			Staged::Media
		};
		if region != self.staged {
			if stretch.available() > 0 {
				return;
			}
			stretch.forget();
			self.staged = region;
		}
		let want = if stretching && !hole { stretch.window } else { need };
		let mut frames = occupied.min(want.saturating_sub(stretch.queued())).min(stretch.room());
		if primed {
			frames = frames.min(self.prime);
		}
		if let Some(ahead) = resume {
			frames = frames.min(ahead);
		}
		if frames == 0 {
			return;
		}
		if let Some(tags) = &mut self.holes {
			frames = tags.iter().take(frames).take_while(|&&tag| tag == hole).count();
			tags.skip(frames);
		}
		let read = self.ring.pop_slice(stretch.spare(frames));
		debug_assert_eq!(read, frames * channels);
		stretch.commit(frames);
		self.prime -= frames.min(self.prime);
		self.position = self.position.wrapping_add(frames);
	}

	/// Frames of comfort noise read so far, ever.
	pub(crate) fn comfort(&self) -> u64 {
		self.comfort.filled()
	}

	/// Trims that discarded pushed audio, ever. Each unclocked trim back to the
	/// latency counts. A clocked catch-up counts once per continuous late
	/// episode, however many reads it spans.
	pub(crate) fn skips(&self) -> u64 {
		self.skips
	}

	/// Pushed frames discarded to trim the queue back to its latency, ever: not
	/// the startup silence or a resume's comfort noise, though silence padding
	/// a writer pushed itself, or [`Push::Padded`] added, counts.
	pub(crate) fn trimmed(&self) -> u64 {
		self.trimmed
	}

	/// Frames of received audio the stretch removed by speeding up, ever.
	pub(crate) fn accelerated(&self) -> u64 {
		self.accelerated
	}

	/// Accept pushes without reading first, as a read would.
	pub(crate) fn start(&self) {
		self.shared.read.store(true, Ordering::Relaxed);
	}

	/// Frames played or skipped so far, on the frame clock
	/// [`read_at_frame`](Self::read_at_frame) counts: a writer that maps its
	/// own clock onto this one lines `now` up with it while nothing is queued.
	pub(crate) fn consumed(&self) -> usize {
		self.playhead()
	}

	/// Drop the stretch's history, so no splice reaches back across a gap
	/// before what is pushed next.
	pub(crate) fn forget(&mut self) {
		if let Some(stretch) = &mut self.stretch {
			stretch.forget();
		}
	}

	/// Frames ready to read, or zero before the writer's first push.
	pub(crate) fn available(&self) -> usize {
		if !self.shared.pushed.load(Ordering::Acquire) {
			return 0;
		}
		let buffered = self.ring.occupied_len() / self.channels;
		let cushion = self.resume().map_or(0, |(_, frames)| frames);
		buffered + cushion + self.stretch.as_ref().map_or(0, |stretch| stretch.available())
	}

	/// Advance a live bus channel's fade as if the skipped audio had played.
	/// Snapshot once: a concurrent writer cannot extend the work. Past the
	/// fade's tail even its last two samples are silent.
	pub(crate) fn skip_live(&mut self, frames: usize) {
		self.start();
		let mut take = frames.min(self.available());
		let gap = frames - take;
		let fade = fade::length(self.rate);
		if gap > fade {
			self.discard(take);
			if let Some(fade) = &mut self.fade {
				fade.reset();
			}
		} else {
			// Only the end of what is skipped shapes the fade, so drop the rest
			// unrendered. The first fade length settles any fade the drop cut into,
			// plus the two samples an edge is taken from, and the second plays out
			// any fade begun before those were exact.
			let tail = 2 * (fade + 1);
			if take > tail {
				self.discard(take - tail);
				take = tail;
			}
			// One chunk of scratch holds whole frames of any named bus layout.
			let mut scratch = [0.; CHUNK];
			let chunk = scratch.len() / self.channels;
			while take > 0 {
				let count = take.min(chunk);
				let read = self.fill(&mut scratch[..count * self.channels], 0);
				debug_assert_eq!(read, count * self.channels);
				take -= count;
			}
			let mut left = gap;
			while left > 0 {
				let count = left.min(chunk);
				let quiet = &mut scratch[..count * self.channels];
				quiet.fill(0.);
				self.render(Source::Quiet, quiet);
				left -= count;
			}
		}
	}

	/// Drop up to `frames` queued frames unread, returning how many of them were
	/// pushed rather than the startup silence or a resume's comfort noise.
	pub(crate) fn discard(&mut self, frames: usize) -> usize {
		// Skipped audio leaves `played` behind, so the level drops with it.
		let staged = self.stretch.as_mut().map_or(0, |stretch| stretch.discard(frames));
		let mut pushed = if self.staged == Staged::Prime { 0 } else { staged };
		let mut left = frames - staged;
		if left > 0 {
			// Whatever follows is no longer contiguous with what the stretch held.
			if let Some(stretch) = &mut self.stretch {
				stretch.clear();
			}
		}
		while left > 0 {
			// The ring's length before the resume, as `resume` requires.
			let mut take = left.min(self.ring.occupied_len() / self.channels);
			if let Some((ahead, _)) = self.resume() {
				if ahead == 0 {
					left -= self.cushion(None, left);
					continue;
				}
				take = take.min(ahead);
			}
			if let Some(tags) = &mut self.holes {
				tags.skip(take);
			}
			let skipped = self.ring.skip(take * self.channels) / self.channels;
			if skipped == 0 {
				break;
			}
			let prime = skipped.min(self.prime);
			self.prime -= prime;
			pushed += skipped - prime;
			self.position = self.position.wrapping_add(skipped);
			left -= skipped;
		}
		self.shared.consumed.store(self.playhead(), Ordering::Relaxed);
		self.shared.played.store(self.played, Ordering::Relaxed);
		pushed
	}
}

#[cfg(test)]
pub(crate) mod test;
