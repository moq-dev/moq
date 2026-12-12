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
	allow(dead_code, reason = "only playback flushes a ring or reads its depth")
)]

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
	/// Every frame was queued, behind `frames` of silence padding an underflow.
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
	/// less the frames from [`Producer::base`] to when it is due, as an `i32`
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
	let producer = Producer {
		ring: prod,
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
	let consumer = Consumer {
		ring: cons,
		channels,
		rate: output_rate,
		base,
		now: 0,
		played: 0,
		stretch,
		staged_prime: false,
		refill: false,
		prime: latency,
		demand: 0,
		position: 0,
		cleared: 0,
		cushioned: 0,
		comfort: crate::comfort::Comfort::new(output_rate, channels),
		measure: config.comfort,
		trim,
		padding: false,
		joined: false,
		skips: 0,
		trimmed: 0,
		accelerated: 0,
		shared,
	};
	(producer, consumer)
}

/// The writing end of a queue.
pub(crate) struct Producer {
	ring: HeapProd<f32>,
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

impl Producer {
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
	pub(crate) fn carry(&mut self, from: &Producer) {
		if from.declared {
			self.silence();
		}
		self.resuming = from.resuming;
	}

	/// Queue the comfort noise that starts the next utterance one latency out,
	/// once the reader reaches what is queued now.
	fn schedule(&mut self) {
		// The resampler's tail belongs to the audio before the silence.
		if let Some(convert) = &mut self.convert {
			let before = convert.emitted;
			convert.flush(&mut self.ring);
			self.written = self.written.wrapping_add((convert.emitted - before) as usize);
		}
		self.declared = false;
		let queued = self.written.wrapping_sub(self.shared.consumed.load(Ordering::Relaxed));
		let frames = self.shared.queue().saturating_sub(queued);
		let ends = self.shared.ends.load(Ordering::Relaxed);
		let mut state = self.shared.resume.load(Ordering::Acquire);
		while state & PENDING != 0 {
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
					let samples = self.ring.push_iter(std::iter::repeat_n(0.0, frames * self.channels));
					self.written = self.written.wrapping_add(samples / self.channels);
					return;
				}
				Err(current) => state = current,
			}
		}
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
		self.shared.pushed.store(true, Ordering::Relaxed);
		if !self.shared.read.load(Ordering::Relaxed) {
			return Push::NotReady;
		}
		let push = self.queue(input);
		let level = self.head().wrapping_sub(self.shared.played.load(Ordering::Relaxed));
		self.shared.level.store(level, Ordering::Relaxed);
		push
	}

	fn queue(&mut self, input: &[f32]) -> Push {
		if input.len() >= self.channels && std::mem::take(&mut self.resuming) {
			self.schedule();
		}

		let frames = input.len() / self.channels;
		let input = &input[..frames * self.channels];
		let accepted = match &mut self.convert {
			Some(convert) => {
				let before = convert.emitted;
				let accepted = convert.push(&mut self.ring, input);
				self.written = self.written.wrapping_add((convert.emitted - before) as usize);
				accepted
			}
			None => {
				let accepted = frames.min(self.ring.vacant_len() / self.channels);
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
		let frames = |duration: Duration| (duration.as_secs_f64() * self.rate as f64).round() as usize;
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
		let clock = (self.head().wrapping_sub(at) as isize).clamp(i32::MIN as isize, i32::MAX as isize) as i32;
		let stretch = u32::try_from(stretch).unwrap_or(u32::MAX);
		// Released, so a reader that sees it also sees the target set before it.
		self.shared
			.anchor
			.store(u64::from(stretch) << 32 | u64::from(clock as u32), Ordering::Release);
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
				let flushed = convert.flush(&mut self.ring);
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
		let queued = (self.written as u32).wrapping_sub(drained as u32);
		let now = (now.saturating_duration_since(self.base).as_secs_f64() * self.rate as f64).round() as usize;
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
		let resampler = Async::new_poly(
			output_rate as f64 / input_rate as f64,
			1.0,
			PolynomialDegree::Cubic,
			chunk,
			channels,
			FixedAsync::Input,
		)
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
	fn push(&mut self, ring: &mut HeapProd<f32>, input: &[f32]) -> usize {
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
			self.pending += take;
			accepted += take;

			if self.pending == self.chunk {
				self.convert(ring);
			}
		}
		self.fed += accepted as u64;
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
	fn flush(&mut self, ring: &mut HeapProd<f32>) -> bool {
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
			self.fed += (self.chunk - self.pending) as u64;
			self.convert(ring);
		}
		true
	}

	fn convert(&mut self, ring: &mut HeapProd<f32>) {
		let channels = self.channels;
		let input = InterleavedSlice::new(&self.input, channels, self.chunk).expect("input sized to one chunk");
		let room = self.output.len() / channels;
		let mut output =
			InterleavedSlice::new_mut(&mut self.output, channels, room).expect("output sized to the largest chunk");
		let (_, frames) = self
			.resampler
			.process_into_buffer(&input, &mut output, None)
			.expect("buffers sized at construction");

		let pushed = ring.push_slice(&self.output[..frames * channels]);
		debug_assert_eq!(pushed, frames * channels, "admission reserved room for the chunk");
		self.emitted += frames as u64;
		self.pending = 0;
	}
}

/// The reading end of a queue.
pub(crate) struct Consumer {
	ring: HeapCons<f32>,
	channels: usize,
	rate: u32,
	/// Where both ends count time from.
	base: Instant,
	/// Frames from `base` to the start of the current read.
	now: usize,
	/// See [`Shared::played`].
	played: usize,
	stretch: Option<Box<crate::stretch::Stretch>>,
	/// Whether what the stretch holds is startup cushion rather than received
	/// audio. It holds one or the other, never both.
	staged_prime: bool,
	/// An actual underrun waits for one window of received PCM and the read
	/// that plays it, emitting emergency silence directly rather than putting
	/// it through the stretch.
	refill: bool,
	/// The startup cushion is silence, not received audio to stretch.
	prime: usize,
	/// Frames left in the device's callback as of the current read.
	demand: usize,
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
	/// Times [`Read::Trimmed`] was returned, ever.
	skips: u64,
	/// Received frames [`Read::Trimmed`] discarded, ever.
	trimmed: u64,
	/// Frames the stretch removed by speeding up, ever.
	accelerated: u64,
	shared: Arc<Shared>,
}

impl Consumer {
	/// Note that the device sounds what is read `frames` after the read, which
	/// the target counts and the queue therefore does not hold.
	pub(crate) fn heard(&mut self, frames: usize) {
		self.shared.heard.store(frames, Ordering::Relaxed);
	}

	/// Fill `output` with queued interleaved frames, and silence past them.
	pub(crate) fn read(&mut self, output: &mut [f32]) -> Read {
		let demand = output.len() / self.channels;
		self.read_at(output, host(), demand)
	}

	/// [`read`](Self::read), starting at `now`, with `demand` frames left in
	/// the device's callback from there, which may outlast `output`: a refill
	/// after an underrun waits until they are queued.
	pub(crate) fn read_at(&mut self, output: &mut [f32], now: Instant, demand: usize) -> Read {
		let now = (now.saturating_duration_since(self.base).as_secs_f64() * self.rate as f64).round() as usize;
		self.read_at_frame(output, now, demand)
	}

	/// [`read_at`](Self::read_at) on the frame clock [`Producer::due_frame`] counts.
	pub(crate) fn read_at_frame(&mut self, output: &mut [f32], now: usize, demand: usize) -> Read {
		let read = self.read_frames(output, now, demand);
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
		if !self.shared.pushed.load(Ordering::Relaxed) {
			// A silence declared before any audio, as for a listener joining a muted talker.
			if self.declared() {
				self.comfort.fill(&mut output[..whole]);
				return Read::Comfort { frames: 0 };
			}
			output.fill(0.0);
			return Read::NotReady;
		}

		// Nothing was heard off the clock before a join, so a join snaps onto it
		// past the hop the stretch leaves alone, whichever way it is off.
		let joined = self.joined;
		let skipped = self.skip(joined);
		let padded = self.pad(joined, &mut output[..whole]);
		let read = padded + self.fill(&mut output[padded..whole]);
		if read < whole {
			if self.declared() {
				self.comfort.fill(&mut output[read..whole]);
				return Read::Comfort {
					frames: read / self.channels,
				};
			}
			output[read..whole].fill(0.0);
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
			let clock = anchor as u32 as i32 as isize as usize;
			let lag = clock.wrapping_add(self.now + elapsed).wrapping_sub(playhead) as isize;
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
		self.skips += 1;
		self.trimmed += pushed as u64;
		available - self.available()
	}

	/// Whether the stretch may alter what plays: always, until a clock with a
	/// zero stretch turns it off.
	fn stretching(&self) -> bool {
		!self.shared.clocked.load(Ordering::Acquire) || self.shared.anchor.load(Ordering::Acquire) >> 32 != 0
	}

	/// Pad silence ahead of the queue once the reader is ahead of the clock by
	/// more than its bound, or one window when that is larger, as a target rise
	/// leaves it, until the clock reaches it, returning the samples padded.
	/// Less than that is the stretch's to slow down onto. Before it `joined`,
	/// past one hop. A tail before a declared or finished end is never skipped,
	/// but it still waits for the clock rather than playing early.
	fn pad(&mut self, joined: bool, output: &mut [f32]) -> usize {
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
		if !self.padding {
			return 0;
		}
		let samples = (lead as usize).min(output.len() / self.channels) * self.channels;
		output[..samples].fill(0.0);
		samples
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
			self.played = self.played.wrapping_add(frames);
		}
		self.cushioned += frames;
		if frames == left {
			self.position = self.position.wrapping_add(self.cushioned);
			self.cushioned = 0;
			self.cleared = self.shared.resume.swap(0, Ordering::AcqRel) & !PENDING;
			// The next utterance follows, which no splice reaches back across.
			if let Some(stretch) = &mut self.stretch {
				stretch.forget();
			}
		}
		frames
	}

	/// Fill `output` from the queue, returning the samples written.
	fn fill(&mut self, output: &mut [f32]) -> usize {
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
				let frames = frames.min((output.len() - done) / channels);
				if frames == 0 {
					break;
				}
				let read = self.ring.pop_slice(&mut output[done..done + frames * channels]);
				debug_assert_eq!(read, frames * channels);
				let prime = frames.min(self.prime);
				self.prime -= prime;
				self.join(frames > prime);
				if self.measure {
					self.comfort.played(&output[done + prime * channels..done + read]);
				}
				self.position = self.position.wrapping_add(frames);
				self.played = self.played.wrapping_add(frames);
				done += read;
				continue;
			}

			self.feed((output.len() - done) / channels);
			if self.stretch.as_ref().is_some_and(|stretch| stretch.due()) {
				let decision = self.decision(done / channels);
				let stretch = self.stretch.as_mut().expect("checked above");
				self.accelerated += stretch.next(decision).max(0) as u64;
			}
			let stretch = self.stretch.as_mut().expect("checked above");
			let frames = stretch.read(&mut output[done..]);
			if frames == 0 {
				// What precedes a resume has played, so its comfort noise is next.
				if let Some((0, _)) = self.resume() {
					let room = (output.len() - done) / channels;
					done += self.cushion(Some(&mut output[done..]), room) * channels;
					continue;
				}
				break;
			}
			self.join(!self.staged_prime);
			if self.measure && !self.staged_prime {
				self.comfort.played(&output[done..done + frames * channels]);
			}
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
	fn decision(&self, elapsed: usize) -> crate::stretch::Decision {
		if self.staged_prime || self.shared.finished.load(Ordering::Relaxed) || self.declared() || !self.stretching() {
			return crate::stretch::HOLD;
		}
		let (lag, bound) = self.lag(elapsed);
		crate::stretch::decide(
			self.rate,
			crate::stretch::Inputs {
				lag: lag as f64,
				depth: self.depth() as f64,
				bound: bound as f64,
				read: self.demand as f64,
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
		if primed != self.staged_prime {
			if stretch.available() > 0 {
				return;
			}
			stretch.forget();
			self.staged_prime = primed;
		}
		let want = if stretching { stretch.window } else { need };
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

	/// Times the queue was trimmed back to its latency, ever.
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
		if !self.shared.pushed.load(Ordering::Relaxed) {
			return 0;
		}
		let buffered = self.ring.occupied_len() / self.channels;
		let cushion = self.resume().map_or(0, |(_, frames)| frames);
		buffered + cushion + self.stretch.as_ref().map_or(0, |stretch| stretch.available())
	}

	/// Drop up to `frames` queued frames unread, returning how many of them were
	/// pushed rather than the startup silence or a resume's comfort noise.
	pub(crate) fn discard(&mut self, frames: usize) -> usize {
		// Skipped audio leaves `played` behind, so the level drops with it.
		let staged = self.stretch.as_mut().map_or(0, |stretch| stretch.discard(frames));
		let mut pushed = if self.staged_prime { 0 } else { staged };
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
mod tests {
	use super::*;

	const STEREO: usize = 2;

	/// A read whose device callback is `out` alone.
	fn pull(cons: &mut Consumer, out: &mut [f32], now: Instant) -> Read {
		let frames = out.len() / STEREO;
		cons.read_at(out, now, frames)
	}

	fn queue(input_rate: u32, output_rate: u32, capacity: Duration) -> (Producer, Consumer) {
		let (prod, cons) = channel(
			STEREO,
			input_rate,
			output_rate,
			Config {
				latency: Duration::from_millis(50),
				capacity,
				correction: Correction::Fixed {
					pad: false,
					trim: false,
				},
				comfort: true,
			},
		);
		cons.start();
		(prod, cons)
	}

	/// Output frames the next chunk needs, or one frame when nothing converts.
	fn next_chunk(prod: &Producer) -> usize {
		prod.convert
			.as_ref()
			.map_or(1, |convert| convert.resampler.output_frames_next())
	}

	/// A write far larger than the queue fills it as far as whole chunks fit and
	/// drops the rest, whichever way the rate converts. Counting free output as
	/// input frames gets this wrong one way or the other.
	#[test]
	fn a_large_write_fills_the_queue_in_either_direction() {
		for (input_rate, output_rate) in [(44_100, 48_000), (48_000, 44_100), (8_000, 48_000), (96_000, 48_000)] {
			let (mut prod, _cons) = queue(input_rate, output_rate, Duration::from_secs(1));
			let frames = input_rate as usize * 4;
			let push = prod.push(&vec![0.25; frames * STEREO]);
			let Push::Overflow { accepted } = push else {
				panic!("{input_rate}->{output_rate}: {push:?}");
			};

			let room = prod.ring.vacant_len() / STEREO;
			assert!(
				room < next_chunk(&prod),
				"{input_rate}->{output_rate}: {room} frames left free"
			);
			// The queue holds a second of output, so it admits about a second of
			// input, whatever the input's rate.
			let admitted = accepted as f64 / input_rate as f64;
			assert!(
				(0.9..=1.0).contains(&admitted),
				"{input_rate}->{output_rate}: {admitted} s"
			);
		}
	}

	/// Rates a catalog can declare, far from the reader's, still convert:
	/// one input frame can be a second of output, and a second of output can
	/// take millions of input frames.
	#[test]
	fn extreme_ratios_convert_in_either_direction() {
		for (input_rate, frames) in [(1, 8), (49, 200), (4_000_000_000, 4_000_000)] {
			let (mut prod, mut cons) = queue(input_rate, 48_000, Duration::from_secs(20));
			assert_eq!(prod.push(&vec![0.25; frames * STEREO]), Push::Ok, "{input_rate} Hz");
			assert!(prod.flush(), "{input_rate} Hz");

			// Count frames past half amplitude, where the resampled edges cross,
			// so the count is the input's duration at the output rate.
			let want = frames as u64 * 48_000 / input_rate as u64;
			let mut out = vec![0.0; cons.available() * STEREO];
			assert_eq!(cons.read(&mut out), Read::Ok);
			let heard = out
				.as_chunks::<STEREO>()
				.0
				.iter()
				.filter(|frame| frame[0] > 0.125)
				.count() as u64;
			assert!(
				heard.abs_diff(want) <= 1,
				"{input_rate} Hz: heard {heard} of {want} frames"
			);
		}
	}

	/// A queue shorter than one chunk's output grows to admit it, rather than
	/// dropping every chunk of an input too slow to fill one in 20 ms.
	#[test]
	fn a_chunk_longer_than_the_capacity_is_heard() {
		let (mut prod, mut cons) = channel(
			STEREO,
			1,
			48_000,
			Config {
				latency: Duration::from_millis(50),
				capacity: Duration::from_millis(200),
				correction: Correction::Fixed { pad: false, trim: true },
				comfort: true,
			},
		);
		cons.start();
		// The cubic filter lags its input by a few frames, which at 1 Hz is
		// seconds, so only the last second is past it.
		let mut out = vec![0.0; 48_000 * STEREO];
		for second in 0..6 {
			assert_eq!(prod.push(&[0.25; STEREO]), Push::Ok, "second {second}");
			let read = cons.read(&mut out);
			assert!(!matches!(read, Read::Trimmed { .. }), "second {second}: {read:?}");
		}
		assert!(out.iter().all(|&sample| sample > 0.125), "the last second is silent");
	}

	/// Writes before the reader starts are dropped rather than played late, and
	/// a reader sees silence until the writer starts.
	#[test]
	fn neither_end_queues_for_an_absent_other() {
		let (mut prod, mut cons) = channel(
			STEREO,
			48_000,
			48_000,
			Config {
				latency: Duration::from_millis(10),
				capacity: Duration::from_millis(100),
				correction: Correction::Fixed {
					pad: false,
					trim: false,
				},
				comfort: true,
			},
		);
		assert_eq!(prod.push(&[0.5; 2 * STEREO]), Push::NotReady);
		let mut out = [1.0; 4 * STEREO];
		assert_eq!(cons.read(&mut out), Read::Ok);
		assert_eq!(out, [0.0; 4 * STEREO], "primed with silence");

		let (mut prod, mut cons) = queue(48_000, 48_000, Duration::from_millis(100));
		assert_eq!(cons.available(), 0);
		assert_eq!(cons.read(&mut out), Read::NotReady);
		assert_eq!(prod.push(&[0.5; 2 * STEREO]), Push::Ok);
		assert_eq!(cons.available(), 2400 + 2);
	}

	/// Padding refills a queue that ran low to its latency, and trimming drains
	/// one that ran high back down to it.
	#[test]
	fn corrections_return_to_the_latency() {
		let (mut prod, mut cons) = channel(
			STEREO,
			48_000,
			48_000,
			Config {
				latency: Duration::from_millis(10),
				capacity: Duration::from_millis(100),
				correction: Correction::Fixed { pad: true, trim: true },
				comfort: true,
			},
		);
		cons.start();
		assert_eq!(prod.push(&[]), Push::Ok);
		let mut out = vec![0.0; 400 * STEREO];
		assert_eq!(cons.read(&mut out), Read::Ok);
		assert_eq!(prod.push(&[0.5; STEREO]), Push::Padded { frames: 480 - 81 });
		assert_eq!(cons.available(), 480);

		assert_eq!(prod.push(&vec![0.5; 3800 * STEREO]), Push::Ok);
		assert_eq!(cons.read(&mut out), Read::Trimmed { frames: 3880 - 480 });
		assert_eq!(cons.trimmed(), 3880 - 480);
		assert_eq!(cons.skips(), 1);
		assert_eq!(cons.available(), 480);
	}

	/// A trim that reaches into the startup silence counts only what was pushed.
	#[test]
	fn a_trim_counts_no_startup_silence() {
		let (mut prod, mut cons) = channel(
			STEREO,
			48_000,
			48_000,
			Config {
				latency: Duration::from_millis(10),
				capacity: Duration::from_millis(100),
				correction: Correction::Fixed { pad: false, trim: true },
				comfort: true,
			},
		);
		cons.start();
		assert_eq!(prod.push(&vec![0.5; 4000 * STEREO]), Push::Ok);
		let mut out = vec![0.0; 128 * STEREO];
		// 352 of the 480 startup frames are left behind the 128 read.
		assert_eq!(cons.read(&mut out), Read::Trimmed { frames: 4352 - 480 });
		assert_eq!(cons.trimmed(), 4352 - 480 - 352);
	}

	/// Construction allocates for the reader's rate and the queue's channels,
	/// never for a declared input rate.
	#[test]
	fn allocation_follows_the_output_rate() {
		let second = 48_000 * STEREO * size_of::<f32>();
		let mut baseline = None;
		for input_rate in [44_100, 1, 49, 8_000, 96_000, 4_000_000_000] {
			let (_, stats) = crate::allocation::measure(|| queue(input_rate, 48_000, Duration::from_secs(1)));
			let baseline = *baseline.get_or_insert(stats.bytes);
			// One chunk is at most 20 ms of input, or one frame below 50 Hz, which
			// is at most a second of output: held once to convert into, and twice
			// in the room the queue keeps for it.
			assert!(
				stats.bytes <= baseline + 3 * second,
				"{input_rate} Hz allocated {} bytes, baseline {baseline}",
				stats.bytes
			);
		}
	}

	/// A stretching queue fed 20 ms of a 200 Hz tone every `interval`
	/// microseconds against a 10 ms device period.
	fn tone(rate: u32, latency: Duration) -> (Producer, Consumer, Vec<f32>) {
		let (prod, cons) = channel(
			2,
			rate,
			rate,
			Config {
				latency,
				capacity: Duration::from_secs(3),
				correction: Correction::Stretch,
				comfort: true,
			},
		);
		cons.start();
		let mut pcm = vec![0.0; rate as usize / 50 * 2];
		for (i, frame) in pcm.as_chunks_mut::<2>().0.iter_mut().enumerate() {
			frame.fill((i as f32 * std::f32::consts::TAU * 200.0 / rate as f32).sin() * 0.25);
		}
		(prod, cons, pcm)
	}

	/// Packets on a clock that drifts from the device's, each due one target
	/// after it arrives. The queue plays onto that clock, in either direction
	/// of drift, and onto it again after the target rises (slowing down rather
	/// than parking) or falls (speeding up rather than skipping). Without a
	/// clock, the target alone is where it settles.
	#[test]
	fn stretch_plays_onto_the_clock_through_drift_and_target_changes() {
		for clocked in [true, false] {
			for rate in [8_000, 44_100, 48_000, 96_000] {
				for interval in [19_960u64, 20_040] {
					let (mut prod, mut cons, pcm) = tone(rate, Duration::from_millis(80));
					let base = prod.base;
					let mut out = vec![0.0; rate as usize / 100 * 2];
					let mut arrival = 0;
					let mut target = Duration::from_millis(80);
					for tick in 0..9000u64 {
						if tick == 3000 || tick == 6000 {
							target = Duration::from_millis(if tick == 3000 { 120 } else { 60 });
							assert!(prod.set_latency(target));
						}
						while arrival <= tick * 10_000 {
							assert_eq!(prod.push(&pcm), Push::Ok);
							if clocked {
								prod.due(base + Duration::from_micros(arrival) + target, Duration::from_secs(2));
							}
							arrival += interval;
						}
						let now = base + Duration::from_millis(tick * 10);
						let (status, allocations) = crate::allocation::measure(|| pull(&mut cons, &mut out, now));
						assert_eq!(allocations.operations, 0, "callback allocated");
						assert_eq!(status, Read::Ok, "{rate} Hz, {interval} us, tick {tick}");
						if tick % 3000 > 500 {
							let target = target.as_secs_f64() * 1000.0;
							let buffered = prod.buffered().as_secs_f64() * 1000.0;
							assert!(
								(target - 40.0..=target + 40.0).contains(&buffered),
								"{rate} Hz tick {tick}: {buffered} ms, target {target}"
							);
							if clocked {
								let lag = cons.lag(0).0 as f64 * 1000.0 / rate as f64;
								assert!(
									lag.abs() <= 20.0,
									"{rate} Hz {interval} us tick {tick}: {lag} ms behind"
								);
							}
						}
					}
					assert_eq!(cons.skips(), 0);
				}
			}
		}
	}

	/// A 300 ms stall runs the queue dry. It resumes on one window and a device
	/// period rather than its target, then slows down to rebuild the target,
	/// falling behind the clock without running dry again. Media that keeps
	/// arriving that late leaves it there; media that arrives in a burst once
	/// the stall clears lets it speed back onto the clock.
	#[test]
	fn a_stall_resumes_early_and_catches_up_once_the_buffer_returns() {
		for burst in [false, true] {
			let rate = 48_000;
			let (mut prod, mut cons, pcm) = tone(rate, Duration::from_millis(80));
			let base = prod.base;
			let target = Duration::from_millis(80);
			let mut out = vec![0.0; 480 * 2];
			let mut underruns = Vec::new();
			let mut lag = 0.0;
			let mut sent = 0;
			for tick in 0..1500u64 {
				let now = tick * 10;
				// Packets sent every 20 ms, each due one target after it is sent.
				// From 1000 ms they arrive 300 ms late, or all at 1300 ms and
				// on time after.
				let arrival = |sent: u64| match sent {
					..1000 => sent,
					_ if burst => sent.max(1300),
					_ => sent + 300,
				};
				while arrival(sent) <= now {
					assert_eq!(prod.push(&pcm), Push::Ok);
					prod.due(base + Duration::from_millis(sent) + target, Duration::from_secs(2));
					sent += 20;
				}
				let read = pull(&mut cons, &mut out, base + Duration::from_millis(now));
				if matches!(read, Read::Underflow { .. }) {
					underruns.push(now);
				}
				lag = cons.lag(0).0 as f64 * 1000.0 / rate as f64;
			}
			// Running dry once the buffer drains, until a cushion arrives: two
			// packets rather than the four of the target.
			assert!(
				underruns.iter().all(|&at| (1040..1330).contains(&at)),
				"{burst}: {underruns:?}"
			);
			if burst {
				assert!(lag.abs() <= 20.0, "back on the clock, {lag} ms behind");
			} else {
				assert!(
					(250.0..1000.0).contains(&lag),
					"settled behind the clock, {lag} ms behind"
				);
			}
			assert_eq!(cons.skips(), 0);
		}
	}

	/// Audio trailing the clock by more than its bound skips onto it; less than
	/// that is the stretch's to catch up.
	#[test]
	fn only_audio_past_the_bound_skips() {
		let rate = 48_000;
		let (mut prod, mut cons, pcm) = tone(rate, Duration::from_millis(10));
		let base = prod.base;
		let mut out = vec![0.0; 480 * 2];
		// Two seconds queued behind the 10 ms prime, played on time through the
		// prime and the first 10 ms of audio, which joins the clock.
		for _ in 0..100 {
			assert_eq!(prod.push(&pcm), Push::Ok);
		}
		let bound = Duration::from_millis(300);
		prod.due(base + Duration::from_millis(2010), bound);
		assert_eq!(pull(&mut cons, &mut out, base), Read::Ok);
		assert_eq!(pull(&mut cons, &mut out, base + Duration::from_millis(10)), Read::Ok);
		// Now due 500 ms earlier: the reader trails by 500 ms.
		let due = base + Duration::from_millis(1510);
		prod.due(due, Duration::from_millis(510));
		assert_eq!(pull(&mut cons, &mut out, base + Duration::from_millis(20)), Read::Ok);
		assert_eq!(cons.skips(), 0, "within the bound is the stretch's");
		prod.due(due, Duration::from_millis(490));
		let read = pull(&mut cons, &mut out, base + Duration::from_millis(30));
		let Read::Trimmed { frames } = read else {
			panic!("{read:?}");
		};
		// Onto the clock, not back to the bound.
		assert!((23_520..=24_480).contains(&frames), "{frames} frames trimmed");
		assert!(cons.lag(0).0.abs() <= 480, "lag {}", cons.lag(0).0);
		// A zero stretch has no bound: whatever trails the clock goes, here
		// what is due before the second the end is due at.
		prod.due(base + Duration::from_secs(1), Duration::ZERO);
		let read = pull(&mut cons, &mut out, base + Duration::from_millis(40));
		assert!(matches!(read, Read::Trimmed { .. }), "{read:?}");
		assert!(cons.lag(0).0 <= 0);
		assert_eq!(cons.skips(), 2);
		let left = cons.available() as f64 * 1000.0 / rate as f64;
		assert!((940.0..960.0).contains(&left), "{left} ms left");
	}

	/// Right after a splice repeats audio, the stretch holds more than a window
	/// past the playhead, and the crossfade may still be playing, so a snap past
	/// a short bound can start inside it: it still lands on the clock.
	#[test]
	fn a_snap_lands_on_the_clock_from_inside_a_crossfade() {
		let rate = 48_000;
		let read = 128;
		for jump in 0..150 {
			let (mut prod, mut cons, _) = tone(rate, Duration::from_millis(10));
			// A 50 Hz tone, whose 20 ms period is one packet and where a
			// slowdown splices.
			let pcm: Vec<f32> = (0..960)
				.flat_map(|i| [(i as f32 * std::f32::consts::TAU * 50.0 / rate as f32).sin() * 0.25; 2])
				.collect();
			for _ in 0..100 {
				assert_eq!(prod.push(&pcm), Push::Ok);
			}
			let base = prod.base;
			let bound = Duration::from_millis(30);
			let mut out = vec![0.0; read * 2];
			let mut due = base + Duration::from_millis(2010);
			prod.due(due, bound);
			let mut now = base;
			let step = Duration::from_secs_f64(read as f64 / rate as f64);
			// Through the prime, which joins the clock.
			while now < base + Duration::from_millis(20) {
				assert_eq!(pull(&mut cons, &mut out, now), Read::Ok);
				now += step;
			}
			// 25 ms ahead of the clock: slowing down, under the snap.
			due += Duration::from_millis(25);
			prod.due(due, bound);
			for _ in 0..jump {
				assert_eq!(pull(&mut cons, &mut out, now), Read::Ok);
				now += step;
			}
			// Then 35 ms behind it: past the 30 ms bound and window.
			let lag = cons.lag(0).0;
			due -= Duration::from_secs_f64((35 * rate as i64 / 1000 - lag) as f64 / rate as f64);
			prod.due(due, bound);
			let read = pull(&mut cons, &mut out, now);
			assert!(matches!(read, Read::Trimmed { .. }), "jump {jump}: {read:?}");
			let lag = cons.lag(0).0 + 128;
			assert!(lag.abs() <= 2, "jump {jump}: {lag} frames off the clock");
		}
	}

	/// Without a clock, a level up to a window past the bound is the stretch's
	/// to play down; past that it skips back to the bound, so a writer hovering
	/// at the bound never skips a few frames every callback.
	#[test]
	fn without_a_clock_only_a_window_past_the_bound_skips() {
		let rate = 48_000;
		let (mut prod, mut cons, pcm) = tone(rate, Duration::from_millis(10));
		let base = prod.base;
		let window = cons.stretch.as_ref().unwrap().window;
		let mut out = vec![0.0; 480 * 2];
		// Fill to `lag` frames past the target, in slices of the tone.
		let fill = |prod: &mut Producer, cons: &Consumer, lag: i64| {
			let mut left = (lag - cons.lag(0).0) as usize;
			while left > 0 {
				let frames = left.min(pcm.len() / 2);
				assert_eq!(prod.push(&pcm[..frames * 2]), Push::Ok);
				left -= frames;
			}
		};
		let bound = cons.lag(0).1;
		fill(&mut prod, &cons, bound + window as i64 / 2);
		assert_eq!(pull(&mut cons, &mut out, base), Read::Ok);
		assert_eq!(cons.skips(), 0, "within a window past the bound is the stretch's");

		fill(&mut prod, &cons, bound + 2 * window as i64);
		let read = pull(&mut cons, &mut out, base + Duration::from_millis(10));
		assert!(matches!(read, Read::Trimmed { .. }), "{read:?}");
		assert_eq!(cons.skips(), 1);
		let lag = cons.lag(0).0;
		assert!(
			(bound - 480..=bound).contains(&lag),
			"back to the bound {bound}, at {lag}"
		);
	}

	/// A reader ahead of the clock within its bound is the stretch's to slow
	/// down onto; past it, as a target rise leaves it, it pads silence until the
	/// clock reaches it, dropping nothing.
	#[test]
	fn audio_ahead_past_the_bound_pads_onto_the_clock() {
		let rate = 48_000;
		let (mut prod, mut cons, pcm) = tone(rate, Duration::from_millis(10));
		let base = prod.base;
		let mut out = vec![0.0; 480 * 2];
		for _ in 0..100 {
			assert_eq!(prod.push(&pcm), Push::Ok);
		}
		let bound = Duration::from_millis(200);
		prod.due(base + Duration::from_millis(2010), bound);
		assert_eq!(pull(&mut cons, &mut out, base), Read::Ok);
		assert_eq!(pull(&mut cons, &mut out, base + Duration::from_millis(10)), Read::Ok);
		let mut now = base + Duration::from_millis(20);

		// 100 ms ahead: within the bound, so audio keeps playing.
		prod.due(base + Duration::from_millis(2110), bound);
		assert_eq!(pull(&mut cons, &mut out, now), Read::Ok);
		assert!(out.iter().any(|sample| *sample != 0.0));
		now += Duration::from_millis(10);

		// 300 ms ahead: silence until the clock reaches the reader.
		prod.due(base + Duration::from_millis(2310), bound);
		let available = cons.available();
		let lead = -cons.lag(0).0;
		// The 10 ms it played since add to the 300.
		assert!((14_400..=15_360).contains(&lead), "{lead} frames ahead");
		let mut padded = 0;
		loop {
			assert_eq!(pull(&mut cons, &mut out, now), Read::Ok);
			now += Duration::from_millis(10);
			if out.iter().any(|sample| *sample != 0.0) {
				break;
			}
			padded += 1;
			assert!(padded <= 32, "never caught up");
		}
		assert!(padded >= 30, "padded {padded} reads");
		assert!(cons.available() <= available, "padding plays nothing written");
		assert_eq!(cons.skips(), 0);
		assert!(cons.lag(0).0.abs() <= 480, "lag {}", cons.lag(0).0);
	}

	/// A finished queue plays out its whole tail, but a tail ahead of the clock
	/// still waits for it in silence rather than playing early.
	#[test]
	fn a_finished_tail_ahead_of_the_clock_pads_onto_it() {
		let rate = 48_000;
		let (mut prod, mut cons, pcm) = tone(rate, Duration::from_millis(10));
		let base = prod.base;
		let mut out = vec![0.0; 480 * 2];
		for _ in 0..100 {
			assert_eq!(prod.push(&pcm), Push::Ok);
		}
		prod.flush();
		let bound = Duration::from_millis(200);
		prod.due(base + Duration::from_millis(2010), bound);
		assert_eq!(pull(&mut cons, &mut out, base), Read::Ok);
		let mut now = base + Duration::from_millis(10);

		prod.due(base + Duration::from_millis(2310), bound);
		let mut padded = 0;
		loop {
			assert_eq!(pull(&mut cons, &mut out, now), Read::Ok);
			now += Duration::from_millis(10);
			if out.iter().any(|sample| *sample != 0.0) {
				break;
			}
			padded += 1;
			assert!(padded <= 32, "never caught up");
		}
		assert!(padded >= 29, "padded {padded} reads");
		assert_eq!(cons.skips(), 0);
	}

	/// An underrun leaves a refill pending that a finished queue never runs, so
	/// its final burst must still wait for the clock.
	#[test]
	fn a_finished_tail_after_an_underrun_pads_onto_the_clock() {
		let rate = 48_000;
		let (mut prod, mut cons, pcm) = tone(rate, Duration::from_millis(10));
		let base = prod.base;
		let mut out = vec![0.0; 480 * 2];
		// 20 ms pushes: 600 ms due from 10 ms on.
		for _ in 0..30 {
			assert_eq!(prod.push(&pcm), Push::Ok);
		}
		let bound = Duration::from_millis(200);
		prod.due(base + Duration::from_millis(610), bound);
		let mut now = base;
		let mut underran = false;
		for _ in 0..90 {
			let read = pull(&mut cons, &mut out, now);
			now += Duration::from_millis(10);
			if matches!(read, Read::Underflow { .. }) {
				underran = true;
				break;
			}
		}
		assert!(underran, "never ran dry");

		// The final 600 ms burst starts 300 ms past the reader.
		for _ in 0..30 {
			assert_eq!(prod.push(&pcm), Push::Ok);
		}
		prod.flush();
		prod.due(now + Duration::from_millis(900), bound);
		let mut padded = 0;
		loop {
			pull(&mut cons, &mut out, now);
			now += Duration::from_millis(10);
			if out.iter().any(|sample| *sample != 0.0) {
				break;
			}
			padded += 1;
			assert!(padded <= 40, "never caught up");
		}
		assert!(padded >= 25, "padded {padded} reads");
		assert_eq!(cons.skips(), 0);
	}

	/// A zero stretch plays what was written unaltered: a lag under a window
	/// that the stretch would speed through stays, more skips onto the clock,
	/// and a reader more than a window ahead of it pads silence until the clock
	/// reaches it.
	#[test]
	fn a_zero_stretch_skips_or_pads_onto_the_clock() {
		let rate = 48_000;
		let (mut prod, mut cons, pcm) = tone(rate, Duration::from_millis(10));
		let base = prod.base;
		let mut out = vec![0.0; 480 * 2];
		for _ in 0..100 {
			assert_eq!(prod.push(&pcm), Push::Ok);
		}
		// Two seconds queued on the clock, which the reader joins through the
		// prime, then trailing it by 20 ms: deep enough for the stretch to speed
		// through, short of a window.
		prod.due(base + Duration::from_millis(2010), Duration::ZERO);
		let mut heard = Vec::new();
		let mut now = base;
		for tick in 0..50 {
			if tick == 2 {
				prod.due(base + Duration::from_millis(1990), Duration::ZERO);
			}
			assert_eq!(pull(&mut cons, &mut out, now), Read::Ok);
			heard.extend_from_slice(&out);
			now += Duration::from_millis(10);
		}
		assert_eq!(cons.accelerated(), 0);
		assert_eq!(cons.skips(), 0);
		// The 10 ms prime, then the tone exactly as written.
		assert!(heard[..480 * 2].iter().all(|sample| *sample == 0.0));
		let written = pcm.iter().cycle();
		assert!(
			heard[480 * 2..]
				.iter()
				.zip(written)
				.all(|(heard, written)| heard == written)
		);

		// 100 ms more behind the clock skips onto it, the 20 ms included.
		prod.due(base + Duration::from_millis(1890), Duration::ZERO);
		assert_eq!(pull(&mut cons, &mut out, now), Read::Trimmed { frames: 5760 });
		now += Duration::from_millis(10);

		// 50 ms ahead of it pads silence until the clock reaches the reader.
		prod.due(base + Duration::from_millis(1940), Duration::ZERO);
		let available = cons.available();
		for _ in 0..5 {
			assert_eq!(pull(&mut cons, &mut out, now), Read::Ok);
			assert!(out.iter().all(|sample| *sample == 0.0));
			now += Duration::from_millis(10);
		}
		assert_eq!(cons.available(), available, "padding plays nothing written");
		assert_eq!(pull(&mut cons, &mut out, now), Read::Ok);
		assert!(out.iter().any(|sample| *sample != 0.0));
		assert_eq!((cons.accelerated(), cons.skips()), (0, 1));
	}

	/// A clock moved ahead within the bound, however it moved, is caught up by
	/// speeding up.
	#[test]
	fn a_fallen_target_is_caught_up_by_speeding_up() {
		let rate = 48_000;
		let (mut prod, mut cons, pcm) = tone(rate, Duration::from_millis(200));
		let base = prod.base;
		let mut out = vec![0.0; 480 * 2];
		for _ in 0..100 {
			assert_eq!(prod.push(&pcm), Push::Ok);
		}
		// On time, through the 200 ms prime, which joins the clock.
		let late = Duration::from_secs(2);
		prod.due(base + Duration::from_millis(2200), late);
		let mut now = base;
		for _ in 0..25 {
			assert_eq!(pull(&mut cons, &mut out, now), Read::Ok);
			now += Duration::from_millis(10);
		}
		// The clock moves 100 ms ahead as the target falls.
		assert!(prod.set_latency(Duration::from_millis(100)));
		prod.due(base + Duration::from_millis(2100), late);
		assert_eq!(pull(&mut cons, &mut out, now), Read::Ok);
		let lag = cons.lag(0).0 as f64 * 1000.0 / rate as f64;
		assert!(lag >= 90.0, "{lag} ms behind");
		for _ in 0..50 {
			now += Duration::from_millis(10);
			assert_eq!(pull(&mut cons, &mut out, now), Read::Ok);
		}
		assert_eq!(cons.skips(), 0);
		assert!(cons.accelerated() > 0);
	}

	/// A refill after an underrun waits for the whole device callback, not
	/// the slice of it one read fills.
	#[test]
	fn a_refill_waits_for_the_whole_callback() {
		let rate = 48_000;
		let (mut prod, mut cons, pcm) = tone(rate, Duration::from_millis(100));
		let mut out = vec![0.0; 1024 * 2];
		let callback = 4096;
		assert_eq!(prod.push(&pcm), Push::Ok);
		let now = host();
		while !matches!(cons.read_at(&mut out, now, callback), Read::Underflow { .. }) {}
		// 60 ms covers one window and a slice, but not the 85 ms callback.
		for _ in 0..3 {
			assert_eq!(prod.push(&pcm), Push::Ok);
		}
		assert_eq!(cons.read_at(&mut out, now, callback), Read::Underflow { frames: 0 });
		for _ in 0..2 {
			assert_eq!(prod.push(&pcm), Push::Ok);
		}
		assert_eq!(cons.read_at(&mut out, now, callback), Read::Ok);
	}

	/// Nothing trailing the clock was heard before the first audio plays on
	/// it, so a join lands on the clock past a backlog the bound would keep.
	#[test]
	fn a_join_lands_on_the_clock() {
		let rate = 48_000;
		let (mut prod, mut cons, pcm) = tone(rate, Duration::from_millis(10));
		let base = prod.base;
		let mut out = vec![0.0; 480 * 2];
		for _ in 0..100 {
			assert_eq!(prod.push(&pcm), Push::Ok);
		}
		// All due at 10 ms, inside a 1970 ms bound.
		prod.due(base + Duration::from_millis(10), Duration::from_millis(1970));
		let read = pull(&mut cons, &mut out, base);
		assert!(matches!(read, Read::Trimmed { .. }), "{read:?}");
		assert_eq!(cons.skips(), 1);
		assert!(cons.lag(0).0 <= 0);
	}

	/// A join that snaps through the prime plays received audio in that same
	/// read, so a lag the next read finds is the stretch's: snapping again would
	/// jump over audio just heard, a click right after onset.
	#[test]
	fn a_join_snaps_once() {
		let rate = 48_000;
		let (mut prod, mut cons, pcm) = tone(rate, Duration::from_millis(10));
		let base = prod.base;
		let mut out = vec![0.0; 480 * 2];
		for _ in 0..100 {
			assert_eq!(prod.push(&pcm), Push::Ok);
		}
		let bound = Duration::from_millis(1970);
		// Two seconds queued, the last due in one: a join a second behind.
		prod.due(base + Duration::from_secs(1), bound);
		let read = pull(&mut cons, &mut out, base);
		assert!(matches!(read, Read::Trimmed { .. }), "{read:?}");
		assert!(out.iter().any(|&sample| sample != 0.0), "the join played no audio");
		// The writer's next anchor has the reader trailing by 16 ms, past a hop
		// but well inside the bound.
		prod.due(base + Duration::from_millis(984), bound);
		assert!(cons.lag(480).0 > crate::stretch::hop(rate) as i64);
		assert_eq!(pull(&mut cons, &mut out, base + Duration::from_millis(10)), Read::Ok);
		assert_eq!(cons.skips(), 1, "snapped again over audio already heard");
	}

	/// A join that snaps through every received frame leaves nothing to play,
	/// yet still lands on the clock: audio that keeps arriving a little late is
	/// the stretch's to catch up, not snapped away packet after packet.
	#[test]
	fn a_join_that_drains_the_queue_still_joins() {
		let rate = 48_000;
		let (mut prod, mut cons, pcm) = tone(rate, Duration::from_millis(10));
		let base = prod.base;
		let bound = Duration::from_millis(100);
		let mut out = vec![0.0; 480 * 2];
		// A 20 ms packet that ended 20 ms ago: the join discards all of it.
		assert_eq!(prod.push(&pcm), Push::Ok);
		prod.due(base - Duration::from_millis(20), bound);
		pull(&mut cons, &mut out, base);
		assert_eq!(cons.skips(), 1);
		// The next packet trails by 30 ms when read: past a window, inside the bound.
		assert_eq!(prod.push(&pcm), Push::Ok);
		prod.due(base, bound);
		pull(&mut cons, &mut out, base + Duration::from_millis(10));
		assert_eq!(cons.skips(), 1, "snapped away a packet inside the bound");
		assert!(
			out.iter().any(|&sample| sample != 0.0),
			"the late packet played nothing"
		);
	}

	/// Reads are placed where they sound, so the queue holds the target less
	/// the device's delay, though never less than the callback being read.
	#[test]
	fn the_device_delay_comes_off_the_target_the_queue_holds() {
		let rate = 48_000;
		let (mut prod, mut cons, pcm) = tone(rate, Duration::from_millis(100));
		let base = prod.base;
		assert_eq!(prod.push(&pcm), Push::Ok);
		let mut out = vec![0.0; 480 * 2];
		// The unclocked bound is three quarters of the headroom above the target.
		let capacity = cons.ring.capacity().get() / 2;
		cons.heard(1_440);
		pull(&mut cons, &mut out, base);
		assert_eq!(cons.lag(0).1, ((capacity - (4_800 - 1_440)) * 3 / 4) as i64);
		// A resume tops the queue up to as much, so the next utterance sounds one target out.
		assert_eq!(prod.shared.queue(), 4_800 - 1_440);
		cons.heard(48_000);
		pull(&mut cons, &mut out, base);
		assert_eq!(cons.lag(0).1, ((capacity - 480) * 3 / 4) as i64);
	}

	#[test]
	fn staged_audio_is_buffered_and_finish_drains_it() {
		let (mut prod, mut cons) = channel(
			2,
			48_000,
			48_000,
			Config {
				latency: Duration::from_millis(50),
				capacity: Duration::from_secs(1),
				correction: Correction::Stretch,
				comfort: true,
			},
		);
		cons.start();
		assert_eq!(prod.push(&vec![0.25; 4800 * 2]), Push::Ok);
		let mut out = [0.0; 128 * 2];
		assert_eq!(cons.read(&mut out), Read::Ok);
		assert_eq!(
			prod.buffered(),
			Duration::from_secs_f64(cons.available() as f64 / 48_000.0)
		);
		assert!(prod.flush());
		let mut frames = 0;
		while cons.available() > 0 {
			let before = cons.available();
			cons.read(&mut out);
			frames += before - cons.available();
		}
		assert_eq!(frames, 7200 - 128, "finish never extends the tail");
		assert_eq!(cons.read(&mut out), Read::Underflow { frames: 0 });
	}

	#[test]
	fn a_declared_end_drains_its_tail_unstretched() {
		let (mut prod, mut cons) = channel(
			2,
			48_000,
			48_000,
			Config {
				latency: Duration::from_millis(50),
				capacity: Duration::from_secs(1),
				correction: Correction::Stretch,
				comfort: true,
			},
		);
		cons.start();
		// Twice the target, so the tail drains through it: without the end it
		// would expand there, toward a target nothing will refill.
		assert_eq!(prod.push(&vec![0.25; 4800 * 2]), Push::Ok);
		prod.silence();
		let mut out = [0.0; 128 * 2];
		let mut reads = 0;
		while cons.available() > 0 {
			cons.read(&mut out);
			reads += 1;
		}
		assert_eq!(reads, 7200usize.div_ceil(128), "a declared end never extends the tail");
	}

	#[test]
	fn recovery_waits_for_received_pcm_without_stretching_padding() {
		let (mut prod, mut cons) = channel(
			2,
			48_000,
			48_000,
			Config {
				latency: Duration::from_millis(50),
				capacity: Duration::from_secs(1),
				correction: Correction::Stretch,
				comfort: true,
			},
		);
		cons.start();
		assert_eq!(prod.push(&[]), Push::Ok);
		let mut out = vec![1.0; 4800 * 2];
		assert_eq!(cons.read(&mut out), Read::Underflow { frames: 2400 });
		// One 30 ms window and the 128-frame read, not the 50 ms target: 1568 frames.
		assert_eq!(
			prod.push(&[0.25; 1567 * 2]),
			Push::Ok,
			"no padding inserted in the ring"
		);
		assert_eq!(cons.read(&mut out[..128 * 2]), Read::Underflow { frames: 0 });
		assert!(out[..128 * 2].iter().all(|&sample| sample == 0.0));
		assert_eq!(prod.push(&[0.25; 2]), Push::Ok);
		assert_eq!(cons.read(&mut out[..128 * 2]), Read::Ok);
		assert!(out[..128 * 2].iter().all(|&sample| sample == 0.25));
		// A final short input must not wait forever to reach the cushion.
		assert!(prod.flush());
		while cons.available() > 0 {
			cons.read(&mut out);
		}
		assert_eq!(cons.read(&mut out), Read::Underflow { frames: 0 });
	}

	#[test]
	fn a_target_near_capacity_still_has_emergency_headroom() {
		let (mut prod, mut cons) = channel(
			2,
			48_000,
			48_000,
			Config {
				latency: Duration::from_millis(50),
				capacity: Duration::from_millis(3050),
				correction: Correction::Stretch,
				comfort: true,
			},
		);
		cons.start();
		assert!(prod.set_latency(Duration::from_secs(3)));
		// A 200 Hz tone, so a splice has a period to remove.
		let mut pcm = vec![0.0; 146_600 * 2];
		for (i, frame) in pcm.as_chunks_mut::<2>().0.iter_mut().enumerate() {
			frame.fill((i as f32 * std::f32::consts::TAU * 200.0 / 48_000.0).sin() * 0.25);
		}
		let (first, rest) = pcm.split_at(143_000 * 2);
		let (cushion, second) = rest.split_at(1_000 * 2);
		// Play out the 50 ms prime below the trim watermark, then top the queue
		// up to the target.
		assert_eq!(prod.push(first), Push::Ok);
		let mut out = [0.0; 480 * 2];
		for _ in 0..5 {
			assert_eq!(cons.read(&mut out), Read::Ok);
		}
		assert_eq!(prod.push(cushion), Push::Ok);
		for _ in 0..3 {
			assert_eq!(cons.read(&mut out), Read::Ok);
		}
		// Past the target by more than half a hop but under the trim watermark
		// (three quarters of the 50 ms headroom).
		assert_eq!(prod.push(second), Push::Ok);
		let target = 144_000;
		let queued = cons.available();
		assert!((target + 960..target + 1800).contains(&queued), "{queued}");
		for _ in 0..100 {
			assert_eq!(
				cons.read(&mut out),
				Read::Ok,
				"ordinary target overshoot must stretch, not trim"
			);
		}
		let removed = queued - cons.available() - 100 * 480;
		assert!(removed > 0, "speeds up onto the target");
		assert_eq!(cons.accelerated(), removed as u64, "the shed is counted");
		assert_eq!(cons.trimmed(), 0, "and is no trim");
		assert_eq!(
			prod.buffered(),
			Duration::from_secs_f64(cons.available() as f64 / 48_000.0)
		);
	}

	/// The plain queue's 50 ms, in frames.
	const LATENCY: usize = 2400;

	/// A queue that has played its primed silence and all but `tail` frames of a
	/// quiet background, then declared an end.
	fn ended(tail: usize) -> (Producer, Consumer) {
		let (mut prod, mut cons) = queue(48_000, 48_000, Duration::from_secs(1));
		assert_eq!(prod.push(&[0.0002; 4800 * STEREO]), Push::Ok);
		let mut out = vec![0.0; (LATENCY + 4800 - tail) * STEREO];
		assert_eq!(cons.read(&mut out), Read::Ok);
		prod.silence();
		(prod, cons)
	}

	fn noise(samples: &[f32]) -> bool {
		samples
			.iter()
			.all(|&sample| sample != 0.0 && sample.abs() <= 0.0002 * 3f32.sqrt() * 1.0001)
	}

	/// A declared end plays comfort noise once the queue runs dry, and the next
	/// utterance plays one latency after its first push.
	#[test]
	fn a_declared_silence_is_comfort_noise_until_the_next_utterance() {
		let (mut prod, mut cons) = ended(0);
		let mut out = vec![0.0; 1000 * STEREO];
		assert_eq!(cons.read(&mut out), Read::Comfort { frames: 0 });
		assert!(noise(&out));

		prod.resume();
		assert_eq!(prod.push(&[0.5; 960 * STEREO]), Push::Ok);
		let mut out = vec![0.0; (LATENCY + 960) * STEREO];
		assert_eq!(cons.read(&mut out), Read::Ok);
		assert!(noise(&out[..LATENCY * STEREO]));
		assert!(out[LATENCY * STEREO..].iter().all(|&sample| sample == 0.5));
		// Running dry after the next utterance is an underflow again.
		assert_eq!(cons.read(&mut out), Read::Underflow { frames: 0 });
	}

	/// A queue that measures nothing fills a declared silence with plain silence.
	#[test]
	fn an_unmeasured_declared_silence_is_silent() {
		let (mut prod, mut cons) = channel(
			STEREO,
			48_000,
			48_000,
			Config {
				latency: Duration::from_millis(50),
				capacity: Duration::from_secs(1),
				correction: Correction::Fixed {
					pad: false,
					trim: false,
				},
				comfort: false,
			},
		);
		cons.start();
		assert_eq!(prod.push(&[0.0002; 4800 * STEREO]), Push::Ok);
		let mut out = vec![0.0; (LATENCY + 4800) * STEREO];
		assert_eq!(cons.read(&mut out), Read::Ok);
		prod.silence();
		let mut out = vec![1.0; 1000 * STEREO];
		assert_eq!(cons.read(&mut out), Read::Comfort { frames: 0 });
		assert!(out.iter().all(|&sample| sample == 0.0));
	}

	/// The last frame written is heard after what is queued and the part of
	/// the last read still sounding, which shrinks until the next read.
	#[test]
	fn the_last_write_is_heard_behind_the_read_still_sounding() {
		let (mut prod, mut cons) = queue(48_000, 48_000, Duration::from_secs(1));
		let base = prod.base;
		let millis = |at: Duration| (at.as_secs_f64() * 1000.0).round() as u64;
		assert_eq!(prod.push(&[0.1; 4800 * STEREO]), Push::Ok);
		// The 50 ms opening cushion and 100 ms written, before any read.
		assert_eq!(millis(prod.heard_in(base)), 150);

		// A 10 ms read the device sounds 20 ms after `base`.
		let mut out = vec![0.0; 480 * STEREO];
		pull(&mut cons, &mut out, base + Duration::from_millis(20));
		assert_eq!(millis(prod.heard_in(base)), 170);
		assert_eq!(millis(prod.heard_in(base + Duration::from_millis(25))), 145);
		assert_eq!(millis(prod.heard_in(base + Duration::from_millis(30))), 140);
		// Past the read's end, only the queue is left.
		assert_eq!(millis(prod.heard_in(base + Duration::from_millis(40))), 140);
	}

	/// A next utterance pushed while the end's tail still plays waits behind it,
	/// with comfort noise topping the wait up to one latency.
	#[test]
	fn a_resume_behind_a_queued_tail_starts_one_latency_out() {
		let (mut prod, mut cons) = ended(1200);
		prod.resume();
		assert_eq!(prod.push(&[0.5; 960 * STEREO]), Push::Ok);
		assert_eq!(prod.buffered(), Duration::from_millis(70));
		let mut out = vec![0.0; (LATENCY + 960) * STEREO];
		assert_eq!(cons.read(&mut out), Read::Ok);
		assert!(out[..1200 * STEREO].iter().all(|&sample| sample == 0.0002));
		assert!(noise(&out[1200 * STEREO..LATENCY * STEREO]));
		assert!(out[LATENCY * STEREO..].iter().all(|&sample| sample == 0.5));
	}

	/// A second silence declared before the reader reaches the first resume is
	/// cleared by it: the first already topped the queue up to the latency.
	#[test]
	fn a_second_silence_within_one_latency_clears_with_the_first() {
		let (mut prod, mut cons) = ended(600);
		prod.resume();
		assert_eq!(prod.push(&[0.5; 240 * STEREO]), Push::Ok);
		prod.silence();
		prod.resume();
		assert_eq!(prod.push(&[0.25; 240 * STEREO]), Push::Ok);
		let mut out = vec![0.0; (LATENCY + 480) * STEREO];
		assert_eq!(cons.read(&mut out), Read::Ok);
		assert!(out[(LATENCY + 240) * STEREO..].iter().all(|&sample| sample == 0.25));
		assert_eq!(cons.read(&mut out), Read::Underflow { frames: 0 });
	}

	/// An end before any audio, such as a listener joining a muted talker, is a
	/// declared silence already, with nothing measured to fill it with.
	#[test]
	fn an_end_before_any_audio_is_a_silence() {
		let (mut prod, mut cons) = queue(48_000, 48_000, Duration::from_secs(1));
		prod.silence();
		let mut out = vec![1.0; 128 * STEREO];
		assert_eq!(cons.read(&mut out), Read::Comfort { frames: 0 });
		assert!(out.iter().all(|&sample| sample == 0.0));
		prod.resume();
		assert_eq!(prod.push(&[0.5; 960 * STEREO]), Push::Ok);
		let mut out = vec![0.0; (LATENCY + 960) * STEREO];
		assert_eq!(cons.read(&mut out), Read::Ok);
		assert!(out[LATENCY * STEREO..].iter().all(|&sample| sample == 0.5));
		assert_eq!(cons.read(&mut out), Read::Underflow { frames: 0 });
	}

	/// A trim across a resume skips its comfort noise like any other queued audio.
	#[test]
	fn a_discard_crosses_a_resume() {
		let (mut prod, mut cons) = ended(1200);
		prod.resume();
		assert_eq!(prod.push(&[0.5; 960 * STEREO]), Push::Ok);
		cons.discard(1800);
		assert_eq!(cons.available(), 600 + 960);
		let mut out = vec![0.0; (600 + 960) * STEREO];
		assert_eq!(cons.read(&mut out), Read::Ok);
		assert!(noise(&out[..600 * STEREO]));
		assert!(out[600 * STEREO..].iter().all(|&sample| sample == 0.5));
		assert_eq!(cons.read(&mut out), Read::Underflow { frames: 0 });
	}

	/// Each resume flushes the resampler, and a later flush still owes the next
	/// utterance's whole tail rather than counting the earlier padding against it.
	#[test]
	fn every_utterance_through_the_resampler_is_heard() {
		let (mut prod, mut cons) = queue(44_100, 48_000, Duration::from_secs(1));
		let mut out = vec![0.0; 48_000 * STEREO];
		// The first flush pads nearly a whole chunk, more than the second leaves pending.
		for (sample, frames) in [(0.25f32, CHUNK + 1), (0.5, CHUNK + 100)] {
			prod.silence();
			prod.resume();
			assert_eq!(prod.push(&vec![sample; frames * STEREO]), Push::Ok);
		}
		assert!(prod.flush());
		let _ = cons.read(&mut out);
		// Past half amplitude, where the resampled edges cross.
		let heard = out.iter().step_by(STEREO).filter(|&&sample| sample > 0.375).count();
		let want = (CHUNK + 100) * 48_000 / 44_100;
		assert!(heard.abs_diff(want) <= 1, "heard {heard}, want {want}");
	}

	/// A tail stuck short of an emergency refill when its end is declared plays
	/// out, rather than waiting through the silence for audio that is not coming.
	#[test]
	fn a_declared_end_releases_an_emergency_refill() {
		let (mut prod, mut cons) = channel(
			STEREO,
			48_000,
			48_000,
			Config {
				latency: Duration::from_millis(50),
				capacity: Duration::from_secs(1),
				correction: Correction::Stretch,
				comfort: true,
			},
		);
		cons.start();
		assert_eq!(prod.push(&[]), Push::Ok);
		let mut out = vec![0.0; LATENCY * STEREO];
		assert_eq!(cons.read(&mut out), Read::Ok);
		assert_eq!(cons.read(&mut out[..128 * STEREO]), Read::Underflow { frames: 0 });
		assert_eq!(prod.push(&[0.25; 960 * STEREO]), Push::Ok);
		assert_eq!(cons.read(&mut out[..128 * STEREO]), Read::Underflow { frames: 0 });
		prod.silence();
		let mut out = vec![0.0; 1000 * STEREO];
		assert_eq!(cons.read(&mut out), Read::Comfort { frames: 960 });
		assert!(out[..960 * STEREO].iter().all(|&sample| sample == 0.25));
	}
}
