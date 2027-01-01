//! Acoustic echo cancellation: keep the speaker out of the microphone.
//!
//! Without this, anyone on a laptop without a headset sends the rest of the call
//! back to itself. [`Processor`] accepts interleaved playback and microphone PCM
//! from any audio stack. With both `capture` and `playback`, `Control` also wires
//! a `playback::Engine` directly to `capture::Config`:
//!
//! ```no_run
//! # async fn example() -> Result<(), moq_audio::Error> {
//! use moq_audio::{aec, Layout};
//!
//! let mut processor = aec::Processor::new(
//!     aec::Config::default(),
//!     aec::Stream::new(48_000, Layout::Stereo),
//!     aec::Stream::new(48_000, Layout::Mono),
//! )?;
//! processor.process_render(&[0.0; 960])?;
//! let mut microphone = [0.0; 480];
//! processor.process_capture(&mut microphone)?;
//! # Ok(())
//! # }
//! ```
//!
//! One device control owns one adaptive filter and one playback reference. Its clones
//! can toggle that filter, but only one live microphone can attach to it. A
//! second capture fails explicitly until the first releases its attachment.
//!
//! With the built-in devices, the work happens in the microphone callback, on
//! 10 ms frames, which adds up to 10 ms of latency to the capture path. Both the
//! echo reference and the microphone are processed there, in that order, which
//! is the ordering the echo model needs.

#[cfg(all(feature = "capture", feature = "playback"))]
use std::fmt;
#[cfg(all(feature = "capture", feature = "playback"))]
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
#[cfg(all(feature = "capture", feature = "playback"))]
use std::sync::{Arc, Mutex, Weak};
#[cfg(all(feature = "capture", feature = "playback"))]
use std::time::Duration;

#[cfg(all(feature = "capture", feature = "playback"))]
use crate::Error;
#[cfg(all(feature = "capture", feature = "playback"))]
use crate::playback::{self, REFERENCE_CHANNELS};
#[cfg(all(feature = "capture", feature = "playback"))]
use crate::ring;
use sonora::config::{EchoCanceller, GainController2, NoiseSuppression, NoiseSuppressionLevel};

mod processor;
pub use processor::{Processor, Stats, Stream};

/// Sample rate the echo reference is resampled to on its way out of the mixer.
///
/// Fixed rather than the device's, so switching to a 44.1 kHz output doesn't
/// invalidate an adaptive filter that spent seconds converging. Devices run at
/// 48 kHz far more often than not, in which case this resamples nothing.
#[cfg(all(feature = "capture", feature = "playback"))]
const REFERENCE_RATE: u32 = 48_000;

/// Slack between the output callback and the microphone callback, for the
/// jitter between two independently scheduled threads.
///
/// Not a target depth. The microphone callback drains this queue every pass, so
/// what it holds is only what the output callback has produced since, and the
/// reference keeps the full head start the output hardware's own buffering
/// gives it. A standing queue here would be subtracted from that head start,
/// and a device that buffers less than the queue holds would see its echo
/// arrive before the reference describing it, which is a reference the model
/// cannot use at all.
#[cfg(all(feature = "capture", feature = "playback"))]
const REFERENCE_LATENCY: Duration = Duration::from_millis(10);

/// Ceiling on that queue, bounding what a closed microphone can pin.
#[cfg(all(feature = "capture", feature = "playback"))]
const REFERENCE_CAPACITY: Duration = Duration::from_millis(200);

/// Samples per channel in one 10 ms reference frame.
#[cfg(all(feature = "capture", feature = "playback"))]
const REFERENCE_FRAME: usize = REFERENCE_RATE as usize / 100;

/// Echo cancellation settings.
///
/// `#[non_exhaustive]`: construct via [`Config::default`] and set fields, so new
/// options can be added without breaking callers.
#[derive(Clone, Debug)]
#[non_exhaustive]
pub struct Config {
	/// Also suppress steady background noise: fans, hum, street noise.
	///
	/// On by default, matching what a browser gives a call. Turn it off to
	/// capture music, or anything else where "steady" doesn't mean "unwanted".
	pub noise_suppression: bool,

	/// Also level the microphone toward a consistent loudness.
	///
	/// On by default, again matching the browser. Turn it off when the input
	/// level is already managed, e.g. by an audio interface.
	pub auto_gain: bool,

	/// Also estimate the likelihood that echo remains after processing.
	///
	/// Off by default because it adds work and is only needed when
	/// [`Stats::residual_echo_likelihood`] is observed.
	pub residual_echo_detection: bool,
}

impl Default for Config {
	fn default() -> Self {
		Self {
			noise_suppression: true,
			auto_gain: true,
			residual_echo_detection: false,
		}
	}
}

impl Config {
	/// The settings sonora takes.
	fn build(&self) -> sonora::Config {
		sonora::Config {
			echo_canceller: Some(EchoCanceller::default()),
			noise_suppression: self.noise_suppression.then(|| NoiseSuppression {
				level: NoiseSuppressionLevel::High,
				..Default::default()
			}),
			gain_controller2: self.auto_gain.then(GainController2::default),
			..Default::default()
		}
	}
}

/// Controls echo cancellation between one [`playback::Engine`] and microphone.
///
/// Built by [`Engine::canceller`](playback::Engine::canceller) and handed to
/// [`capture::Config::aec`](crate::capture::Config::aec), which is the whole of
/// the usual surface.
///
/// Cheap to clone. Every clone can toggle the same adaptive filter, but capture
/// acquires an exclusive attachment before opening a microphone, so clones
/// cannot run that state against two inputs. The playback reference goes away
/// when the last control and attachment drop.
#[cfg(all(feature = "capture", feature = "playback"))]
#[derive(Clone)]
pub struct Control {
	inner: Arc<Inner>,
}

#[cfg(all(feature = "capture", feature = "playback"))]
impl Control {
	/// Register echo cancellation against a running engine.
	///
	/// `pub(crate)`: [`Engine::canceller`](playback::Engine::canceller) is the
	/// entry point, so a control cannot exist without the reference it needs.
	pub(crate) fn new(shared: Arc<playback::Shared>, config: Config) -> Result<Self, Error> {
		static NEXT_ID: AtomicU64 = AtomicU64::new(0);

		let inner = Arc::new(Inner {
			id: NEXT_ID.fetch_add(1, Ordering::Relaxed),
			enabled: AtomicBool::new(true),
			attached: AtomicBool::new(false),
			discontinuous: AtomicBool::new(false),
			config,
			state: Arc::new(Mutex::new(State::default())),
			shared: shared.clone(),
		});

		shared.set_reference(Reference {
			id: inner.id,
			alive: Arc::downgrade(&inner),
			state: inner.state.clone(),
			pending: None,
		})?;

		Ok(Self { inner })
	}

	/// Turn cancellation on or off without reopening any device.
	///
	/// Off is a straight passthrough, so the 10 ms of latency goes with it. The
	/// adaptive filter stops adapting while off and needs a moment to
	/// re-converge once it comes back.
	pub fn set_enabled(&self, enabled: bool) {
		self.inner.enabled.store(enabled, Ordering::Relaxed);
	}

	/// Whether cancellation is running. Starts out `true`.
	pub fn enabled(&self) -> bool {
		self.inner.enabled.load(Ordering::Relaxed)
	}

	/// Attach the adaptive state to a microphone with this format.
	///
	/// Called when `capture` opens a device, so the allocation lands there
	/// rather than in the first callback. This runs again every time capture
	/// reopens after a stop or device failure: the adaptive filter survives that as long as the format hasn't
	/// changed, since it is still the same room.
	pub(crate) fn attach(&self, sample_rate: u32, channels: u32) -> Result<Attachment, Error> {
		let capture = Stream::new(sample_rate, crate::Layout::from_channels(channels)?);
		// Built outside the lock: this allocates, and the microphone callback
		// takes the same lock. Processor construction also rejects unsupported
		// formats while there is still a caller to hand an error to.
		let processor = Processor::new(
			self.inner.config.clone(),
			Stream::new(REFERENCE_RATE, crate::Layout::Stereo),
			capture,
		)?;

		if self
			.inner
			.attached
			.compare_exchange(false, true, Ordering::Acquire, Ordering::Relaxed)
			.is_err()
		{
			return Err(Error::Busy("echo canceller is attached to another microphone".into()));
		}

		let mut state = match self.inner.state.lock() {
			Ok(state) => state,
			Err(poisoned) => {
				self.inner.state.clear_poison();
				let mut state = poisoned.into_inner();
				state.processor = None;
				state.running = false;
				state
			}
		};
		let same_capture = state
			.processor
			.as_ref()
			.is_some_and(|processor| processor.capture() == capture);
		if !same_capture {
			state.processor = Some(processor);
		} else {
			state.reset();
		}

		// Nothing drained the tap while the microphone was closed, so it holds
		// whatever was playing back then. Feeding that in as if it were current
		// would put the echo model seconds out.
		if let Some(reference) = &mut state.reference {
			reference.discard(reference.available());
		}

		drop(state);
		Ok(Attachment {
			inner: self.inner.clone(),
		})
	}

	/// Number of microphone samples waiting for a complete AEC frame.
	#[cfg(test)]
	pub(crate) fn pending_samples(&self) -> usize {
		self.inner
			.state
			.lock()
			.unwrap()
			.processor
			.as_ref()
			.map_or(0, Processor::pending_samples)
	}
}

#[cfg(all(feature = "capture", feature = "playback"))]
impl fmt::Debug for Control {
	fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
		f.debug_struct("Control")
			.field("enabled", &self.enabled())
			.finish_non_exhaustive()
	}
}

/// The exclusive microphone-side attachment to an echo canceller.
///
/// Capture owns this for exactly one live stream. Dropping it releases the
/// adaptive state for a later microphone while cloned [`Control`] handles stay
/// valid for UI toggles.
#[cfg(all(feature = "capture", feature = "playback"))]
pub(crate) struct Attachment {
	inner: Arc<Inner>,
}

#[cfg(all(feature = "capture", feature = "playback"))]
impl Attachment {
	/// Replace the microphone samples in `buf` with the same span, minus the
	/// echo.
	///
	/// Interleaved at the format passed to [`Control::attach`]. Runs on the
	/// microphone callback thread, so it never waits for the playback driver.
	/// Contention during a reference switch passes this buffer through; the
	/// next callback resumes cancellation.
	///
	/// Returns how many interleaved samples the output trails the input by: the
	/// canceller holds back a partial 10 ms frame, so `buf`'s first sample was
	/// captured that long before the input's.
	pub(crate) fn process(&self, buf: &mut [f32]) -> usize {
		let enabled = self.inner.enabled.load(Ordering::Relaxed);
		let Ok(mut state) = self.inner.state.try_lock() else {
			self.mark_discontinuous();
			return 0;
		};
		if self.inner.discontinuous.swap(false, Ordering::Relaxed) {
			state.reset();
		}
		state.process(buf, enabled)
	}

	/// Discard partial frames before processing the next capture buffer.
	pub(crate) fn mark_discontinuous(&self) {
		self.inner.discontinuous.store(true, Ordering::Relaxed);
	}
}

#[cfg(all(feature = "capture", feature = "playback"))]
impl Drop for Attachment {
	fn drop(&mut self) {
		let mut state = match self.inner.state.lock() {
			Ok(state) => state,
			Err(poisoned) => {
				self.inner.state.clear_poison();
				let mut state = poisoned.into_inner();
				state.processor = None;
				state
			}
		};
		state.reset();
		if let Some(reference) = &mut state.reference {
			reference.discard(reference.available());
		}
		drop(state);
		self.inner.attached.store(false, Ordering::Release);
	}
}

/// The shared half: what the microphone callback locks, and what the playback
/// driver swaps a new reference into.
#[cfg(all(feature = "capture", feature = "playback"))]
struct Inner {
	/// Distinguishes this canceller from a later one built on the same engine,
	/// so dropping the first doesn't take the second's tap with it.
	id: u64,
	enabled: AtomicBool,
	/// Whether a live capture stream owns the adaptive state.
	attached: AtomicBool,
	/// Whether capture continuity broke since the last processed callback.
	discontinuous: AtomicBool,
	config: Config,
	/// Behind its own `Arc` so the playback driver can reach it without holding
	/// a handle on this `Inner`. Dropping such a handle from inside the driver's
	/// own lock would re-enter it through [`Inner::drop`] below.
	state: Arc<Mutex<State>>,
	/// The engine's registry, so dropping the last clone removes the tap.
	shared: Arc<playback::Shared>,
}

#[cfg(all(feature = "capture", feature = "playback"))]
impl Drop for Inner {
	fn drop(&mut self) {
		self.shared.clear_reference(self.id);
	}
}

/// Everything the microphone callback accesses while it holds the lock.
///
/// Only the playback driver on a reference switch contends, and the callback
/// passes that buffer through rather than waiting.
#[cfg(all(feature = "capture", feature = "playback"))]
struct State {
	/// `None` until a microphone opens and reports its format.
	processor: Option<Processor>,
	/// Reference from the output mixer, replaced whenever the output stream is
	/// rebuilt and `None` while none is running.
	reference: Option<ring::Consumer>,

	/// Whether the last callback cancelled, so a toggle can drop the buffers
	/// that no longer line up.
	running: bool,
	/// One interleaved reference frame, read from [`State::reference`].
	reference_frame: Vec<f32>,
}

#[cfg(all(feature = "capture", feature = "playback"))]
impl Default for State {
	fn default() -> Self {
		Self {
			processor: None,
			reference: None,
			running: false,
			reference_frame: vec![0.0; REFERENCE_FRAME * REFERENCE_CHANNELS],
		}
	}
}

#[cfg(all(feature = "capture", feature = "playback"))]
impl State {
	/// Forget the samples in flight, because the stream they belong to is gone.
	fn reset(&mut self) {
		if let Some(processor) = &mut self.processor {
			processor.clear_buffers();
		}
		self.running = false;
	}

	/// Cancel the echo in `buf`, returning the interleaved samples its output trails it by.
	fn process(&mut self, buf: &mut [f32], enabled: bool) -> usize {
		let Self {
			processor,
			reference,
			running,
			reference_frame,
			..
		} = self;

		// No microphone has been opened against this canceller, so there is
		// nothing to line the reference up against.
		let Some(processor) = processor else { return 0 };

		if !enabled {
			// Passthrough. Drop the partial frames that would otherwise
			// resurface out of order when it is switched back on.
			if *running {
				processor.clear_buffers();
				*running = false;
			}
			// Keep the tap empty anyway, so a toggle seconds from now starts on
			// what is playing then rather than on what filled the queue while
			// nobody was reading it.
			if let Some(reference) = reference {
				reference.discard(reference.available());
			}
			return 0;
		}
		*running = true;

		// The reference first: the echo model has to be told what was played
		// before it is asked to find it in the microphone.
		//
		// Everything the mixer has produced goes in, rather than one frame per
		// microphone frame. Pacing it against capture would leave whatever the
		// queue starts out holding in it forever, as a fixed delay on top of the
		// hardware's, and a reference that trails its own echo is one the model
		// cannot subtract. Draining instead means the reference is never older
		// than the last output callback, so it leads the echo by however much
		// the output device buffers, however little that is.
		if let Some(reference) = reference {
			// The mixer's writes are discarded until this side is marked read.
			// Waiting for a whole frame to read first never ends on a resampled
			// tap: the resampler's delay leaves the priming silence a few samples
			// short of one, and nothing is ever written to make up the rest.
			reference.start();
			while reference.available() >= REFERENCE_FRAME {
				reference.read(reference_frame);
				// Preserve the reference timeline even when the mix contains an
				// invalid sample, just as the microphone path does below.
				for sample in &mut *reference_frame {
					if !sample.is_finite() {
						*sample = 0.0;
					}
				}
				if let Err(err) = processor.process_render(reference_frame) {
					tracing::warn!(%err, "AEC render processing failed; passing microphone through");
					processor.clear_buffers();
					*running = false;
					return 0;
				}
			}
		}

		// Replace individual invalid samples rather than drop a callback and
		// shift the microphone timeline against the echo reference.
		for sample in &mut *buf {
			if !sample.is_finite() {
				*sample = 0.0;
			}
		}

		if let Err(err) = processor.process_capture(buf) {
			tracing::warn!(%err, "AEC capture processing failed; passing microphone through");
			processor.clear_buffers();
			*running = false;
			return 0;
		}
		processor.capture_delay()
	}
}

/// The echo reference as the playback driver sees it: enough to rebuild the tap
/// when the output device changes underneath it.
///
/// The mirror image of a sink's registration, rebuilt at the same points. The
/// producer goes to the mixer and the consumer to the canceller.
#[cfg(all(feature = "capture", feature = "playback"))]
pub(crate) struct Reference {
	/// The canceller this belongs to, matched on removal.
	id: u64,
	/// Whether that canceller still exists. Never upgraded: this is held inside
	/// the driver's lock, and the last handle to an `Inner` dropping there would
	/// re-enter that lock.
	alive: Weak<Inner>,
	/// Where a rebuilt consumer is left for the microphone callback to pick up.
	state: Arc<Mutex<State>>,
	/// The producer waiting to be handed to a mixer, refilled by
	/// [`rebuild`](Self::rebuild).
	pending: Option<ring::Producer>,
}

#[cfg(all(feature = "capture", feature = "playback"))]
impl Reference {
	/// Whether this tap belongs to the canceller with this id.
	pub(crate) fn owned_by(&self, id: u64) -> bool {
		self.id == id
	}

	/// Whether the mixer has the producer, i.e. there is nothing left to retry.
	pub(crate) fn attached(&self) -> bool {
		self.pending.is_none()
	}

	/// The producer to hand to a running mixer, or `None` if one is already
	/// there.
	pub(crate) fn take(&mut self) -> Option<ring::Producer> {
		self.pending.take()
	}

	/// Put back a producer the mixer refused, so the next attach retries.
	pub(crate) fn restore(&mut self, prod: ring::Producer) {
		self.pending = Some(prod);
	}

	/// Re-create the tap for an output stream now running at `rate`, handing the
	/// canceller the new consumer.
	///
	/// Returns whether the canceller is still around; the driver drops the
	/// registration when it isn't.
	pub(crate) fn rebuild(&mut self, rate: u32) -> bool {
		if self.alive.strong_count() == 0 {
			return false;
		}

		let (prod, cons) = channel(rate);
		let mut state = match self.state.lock() {
			Ok(state) => state,
			Err(poisoned) => {
				self.state.clear_poison();
				let mut state = poisoned.into_inner();
				state.reset();
				state
			}
		};
		state.reference = Some(cons);
		self.pending = Some(prod);
		true
	}
}

/// The tap itself: the mixer pushes the device's mix in at `rate` and the
/// canceller reads it back at [`REFERENCE_RATE`].
#[cfg(all(feature = "capture", feature = "playback"))]
fn channel(rate: u32) -> (ring::Producer, ring::Consumer) {
	ring::channel(
		REFERENCE_CHANNELS,
		rate,
		REFERENCE_RATE,
		ring::Config {
			latency: REFERENCE_LATENCY,
			capacity: REFERENCE_CAPACITY,
			// A near-empty queue is the normal state here, not an underflow to
			// correct: the microphone callback drains it every pass. Padding it
			// back up to the target depth with silence the speaker never played
			// would be both a fabricated reference and the standing delay this
			// is shaped to avoid.
			correction: ring::Correction::Fixed { pad: false, trim: true },
			comfort: false,
		},
	)
}

#[cfg(all(test, feature = "capture", feature = "playback"))]
mod tests {
	use std::collections::VecDeque;

	use super::*;

	/// Samples per channel in one 10 ms frame at `rate`.
	const fn frame(rate: u32) -> usize {
		rate as usize / 100
	}

	/// A canceller registered against an engine that never opened a device, so
	/// the frame arithmetic can be tested without hardware.
	fn detached() -> Control {
		Control::new(Arc::new(playback::Shared::default()), Config::default()).unwrap()
	}

	fn opened(sample_rate: u32, channels: u32) -> Attachment {
		detached().attach(sample_rate, channels).unwrap()
	}

	/// Give `canceller` a tap and hand back the end the mixer would push into,
	/// built exactly as the driver builds it so the two can't drift.
	fn tap(canceller: &Attachment) -> ring::Producer {
		let (prod, cons) = channel(REFERENCE_RATE);
		canceller.inner.state.lock().unwrap().reference = Some(cons);
		prod
	}

	/// Push one 10 ms stereo frame of `value` into the tap.
	fn play(prod: &mut ring::Producer, value: f32) {
		prod.push(&vec![value; REFERENCE_FRAME * REFERENCE_CHANNELS]);
	}

	#[test]
	fn rejects_formats_the_processor_cannot_take() {
		let canceller = detached();
		assert!(matches!(canceller.attach(4_000, 1), Err(Error::Unsupported(_))));
		assert!(matches!(canceller.attach(48_000, 0), Err(Error::Unsupported(_))));
		assert!(matches!(canceller.attach(48_000, 6), Err(Error::Unsupported(_))));
		drop(canceller.attach(48_000, 1).unwrap());
		drop(canceller.attach(16_000, 2).unwrap());
	}

	#[test]
	fn returns_exactly_what_it_was_given() {
		let canceller = opened(48_000, 2);
		for frames in [64, 480, 512, 4096] {
			let mut buf = vec![0.25f32; frames * 2];
			canceller.process(&mut buf);
			assert_eq!(buf.len(), frames * 2, "{frames} frames");
		}
	}

	/// A device whose callback is a whole number of 10 ms frames pays no
	/// latency: the frame is complete the moment it arrives.
	#[test]
	fn whole_frames_are_not_delayed() {
		let canceller = opened(48_000, 1);
		let frame = frame(48_000);

		// Nothing is playing, so there is no echo to remove and a steady tone
		// has to survive.
		let mut loud = false;
		for _ in 0..20 {
			let mut buf = vec![0.5f32; frame];
			canceller.process(&mut buf);
			loud |= buf.iter().any(|s| s.abs() > 0.01);
		}
		assert!(loud, "the microphone came back silent");
	}

	/// A callback that straddles a frame boundary is short by the leftover, once,
	/// which is where the latency comes from.
	#[test]
	fn partial_frames_cost_the_leftover_once() {
		let canceller = opened(48_000, 1);
		let frame = frame(48_000);

		let mut first = vec![0.5f32; frame * 3 / 2];
		canceller.process(&mut first);
		let silent = first.iter().rev().take_while(|s| **s == 0.0).count();
		assert_eq!(silent, frame / 2, "expected the leftover half-frame to be held back");

		let mut second = vec![0.5f32; frame * 3 / 2];
		canceller.process(&mut second);
		assert_ne!(second.last(), Some(&0.0), "the leftover was never made up");
	}

	#[test]
	fn device_path_sanitizes_non_finite_samples_without_resetting() {
		let canceller = opened(48_000, 1);
		let mut prod = tap(&canceller);
		let frame = frame(48_000);

		let mut first = vec![0.5f32; frame + 32];
		canceller.process(&mut first);
		play(&mut prod, f32::NAN);
		let mut invalid = vec![f32::NAN; frame - 32];
		canceller.process(&mut invalid);

		assert!(invalid.iter().all(|sample| sample.is_finite()));
		assert_eq!(
			canceller
				.inner
				.state
				.lock()
				.unwrap()
				.processor
				.as_ref()
				.unwrap()
				.pending_samples(),
			0,
			"the invalid callback reset a partial frame instead of completing it"
		);
	}

	/// Callback sizes that don't divide evenly into 10 ms must not lose samples:
	/// the residual carries into the next call rather than being dropped.
	#[test]
	fn keeps_up_with_callbacks_that_straddle_frames() {
		let canceller = opened(48_000, 1);
		let chunk = frame(48_000) * 3 / 2;

		let mut short = 0;
		for round in 0..20 {
			let mut buf = vec![0.5f32; chunk];
			canceller.process(&mut buf);
			// Past the first couple of rounds the pipeline is primed, so every
			// callback has to come back full.
			if round > 2 {
				short += buf.iter().rev().take_while(|s| **s == 0.0).count();
			}
		}

		assert_eq!(short, 0, "samples went missing after the pipeline filled");
	}

	#[test]
	fn control_clones_toggle_one_attachment() {
		let control = detached();
		let ui = control.clone();
		let canceller = control.attach(48_000, 2).unwrap();
		ui.set_enabled(false);
		assert!(!control.enabled());
		assert!(matches!(ui.attach(48_000, 2), Err(Error::Busy(_))));

		let mut buf = vec![0.5f32; 960 * 2];
		canceller.process(&mut buf);
		assert!(buf.iter().all(|s| *s == 0.5), "passthrough altered the samples");
	}

	/// Also the proof that the callback never waits on the reference lock:
	/// `process` runs on the thread holding it, which would deadlock otherwise.
	#[test]
	fn reference_switch_contention_discards_partial_frames() {
		let canceller = opened(48_000, 1);
		let frame = frame(48_000);

		let mut first = vec![0.5f32; frame + 32];
		canceller.process(&mut first);
		assert_eq!(
			canceller
				.inner
				.state
				.lock()
				.unwrap()
				.processor
				.as_ref()
				.unwrap()
				.pending_samples(),
			32
		);

		let locked = canceller.inner.state.lock().unwrap();
		let mut bypassed = vec![0.25f32; frame + 32];
		canceller.process(&mut bypassed);
		drop(locked);
		assert!(bypassed.iter().all(|sample| *sample == 0.25));

		let mut resumed = vec![0.75f32; frame - 32];
		canceller.process(&mut resumed);
		assert_eq!(
			canceller
				.inner
				.state
				.lock()
				.unwrap()
				.processor
				.as_ref()
				.unwrap()
				.pending_samples(),
			frame - 32,
			"samples buffered before contention leaked across the passthrough"
		);
	}

	/// Turning it off must drop the partial frame that was in flight, which would
	/// otherwise resurface seconds later in the middle of a live stream.
	#[test]
	fn toggling_off_drops_buffered_samples() {
		let control = detached();
		let canceller = control.attach(48_000, 1).unwrap();
		let frame = frame(48_000);

		let mut buf = vec![0.5f32; frame * 3 / 2];
		canceller.process(&mut buf);
		assert_ne!(
			canceller
				.inner
				.state
				.lock()
				.unwrap()
				.processor
				.as_ref()
				.unwrap()
				.pending_samples(),
			0
		);

		control.set_enabled(false);
		let mut buf = vec![0.5f32; frame / 2];
		canceller.process(&mut buf);
		assert!(buf.iter().all(|s| *s == 0.5), "passthrough altered the samples");

		let state = canceller.inner.state.lock().unwrap();
		let processor = state.processor.as_ref().unwrap();
		assert_eq!(processor.pending_samples(), 0, "a partial frame survived the toggle");
		assert_eq!(
			processor.processed_samples(),
			0,
			"processed samples survived the toggle"
		);
	}

	#[test]
	fn engine_refuses_a_second_reference_until_the_first_drops() {
		let shared = Arc::new(playback::Shared::default());

		let first = Control::new(shared.clone(), Config::default()).unwrap();
		assert!(matches!(
			Control::new(shared.clone(), Config::default()),
			Err(Error::Busy(_))
		));
		assert!(shared.has_reference());

		drop(first);
		assert!(!shared.has_reference(), "the first reference outlived its controls");

		let second = Control::new(shared.clone(), Config::default()).unwrap();
		assert!(shared.has_reference(), "the released slot rejected a replacement");
		drop(second);
		assert!(!shared.has_reference(), "the second reference outlived its controls");
	}

	#[test]
	fn one_control_attaches_to_one_microphone() {
		let control = detached();
		let first = control.attach(48_000, 1).unwrap();
		assert!(matches!(control.attach(48_000, 1), Err(Error::Busy(_))));

		drop(first);
		let second = control.attach(16_000, 2).expect("drop releases the attachment");
		drop(second);
	}

	/// Dropping capture resets its buffers before another microphone can claim
	/// the state, even if teardown overlaps the callback's processing lock.
	#[test]
	fn teardown_while_processing_releases_after_the_callback() {
		let control = detached();
		let attachment = control.attach(48_000, 1).unwrap();
		let mut partial = vec![0.5f32; 32];
		attachment.process(&mut partial);
		assert_eq!(control.pending_samples(), 32);

		let inner = attachment.inner.clone();
		let processing = inner.state.lock().unwrap();
		let teardown = std::thread::spawn(move || drop(attachment));

		assert!(matches!(control.attach(48_000, 1), Err(Error::Busy(_))));

		drop(processing);
		teardown.join().unwrap();
		assert_eq!(control.pending_samples(), 0, "teardown skipped the reset");
		drop(control.attach(48_000, 1).expect("teardown releases the state"));
	}

	#[test]
	fn poisoned_state_can_drop_and_attach_again() {
		let control = detached();
		let attachment = control.attach(48_000, 1).unwrap();
		let state = attachment.inner.state.clone();
		let _ = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
			let _guard = state.lock().unwrap();
			panic!("poison the AEC state");
		}));
		drop(attachment);
		drop(
			control
				.attach(48_000, 1)
				.expect("poison recovery should release the attachment"),
		);
	}

	/// Anything left queued in the tap is delay added on top of the hardware's,
	/// and once it exceeds what the output device buffers, the echo reaches the
	/// microphone before the reference describing it and cancellation is no
	/// longer possible at all. So a pass has to take everything, not one frame
	/// per microphone frame.
	#[test]
	fn a_pass_drains_the_whole_tap() {
		let canceller = opened(48_000, 1);
		let mut prod = tap(&canceller);
		let frame = frame(48_000);

		// The tap discards until the canceller has read once, so prime it.
		canceller.process(&mut vec![0.0f32; frame]);
		play(&mut prod, 0.5);
		canceller.process(&mut vec![0.0f32; frame]);

		// Ten frames of output against one frame of microphone, which is what a
		// device with a long period against a short one looks like.
		for _ in 0..10 {
			play(&mut prod, 0.5);
		}
		canceller.process(&mut vec![0.0f32; frame]);

		let queued = canceller
			.inner
			.state
			.lock()
			.unwrap()
			.reference
			.as_ref()
			.map_or(0, |r| r.available());
		assert!(
			queued < REFERENCE_FRAME,
			"{queued} reference frames were left queued as standing delay"
		);
	}

	/// A 44.1 kHz output's tap resamples, which leaves its priming silence short
	/// of one reference frame; the first pass must still open it to the mixer.
	#[test]
	fn a_resampled_tap_starts_flowing() {
		let canceller = opened(48_000, 1);
		let (mut prod, cons) = channel(44_100);
		canceller.inner.state.lock().unwrap().reference = Some(cons);
		let played = vec![0.5f32; frame(44_100) * REFERENCE_CHANNELS];

		canceller.process(&mut vec![0.0f32; frame(48_000)]);
		prod.push(&played);
		canceller.process(&mut vec![0.0f32; frame(48_000)]);

		assert_ne!(
			prod.push(&played),
			ring::Push::NotReady,
			"the mixer's reference is still being discarded"
		);
	}

	/// A canceller that never sees a reference still has to hand the microphone
	/// back, since the output device may simply not be open yet.
	#[test]
	fn survives_a_missing_reference() {
		let canceller = opened(48_000, 2);
		assert!(canceller.inner.state.lock().unwrap().reference.is_none());

		let mut buf = vec![0.5f32; frame(48_000) * 2 * 2];
		canceller.process(&mut buf);
		canceller.process(&mut buf);
		assert!(buf.iter().any(|s| s.abs() > 0.01), "audio was dropped");
	}

	/// A synthetic speaker-to-microphone path, since a real one needs hardware:
	/// the reference is noise and the microphone hears that same noise
	/// attenuated and delayed, with nobody talking over it.
	struct Room {
		canceller: Attachment,
		prod: ring::Producer,
		noise: Noise,
		/// Frames played, newest last, so the delay can move mid-run.
		history: VecDeque<Vec<f32>>,
		delay: usize,
		frame: usize,
	}

	/// The most speaker-to-microphone delay [`Room`] can hold, in 10 ms frames.
	const MAX_DELAY: usize = 12;

	/// What a laptop lid does to its own speaker on the way to its own
	/// microphone.
	const ATTENUATION: f32 = 0.5;

	impl Room {
		/// The echo canceller on its own. Noise suppression would also attenuate
		/// noise, and gain control would move the level under the measurement.
		fn new(delay: usize) -> Self {
			let control = Control::new(
				Arc::new(playback::Shared::default()),
				Config {
					noise_suppression: false,
					auto_gain: false,
					..Default::default()
				},
			)
			.unwrap();
			let canceller = control.attach(48_000, 1).unwrap();

			let prod = tap(&canceller);
			Self {
				canceller,
				prod,
				noise: Noise::default(),
				history: VecDeque::with_capacity(MAX_DELAY + 1),
				delay,
				frame: frame(48_000),
			}
		}

		/// Play 10 ms of noise, hear its echo, and report the energy the
		/// microphone picked up against what came back out of the canceller.
		fn round(&mut self) -> (f64, f64) {
			let played: Vec<f32> = (0..self.frame).map(|_| self.noise.next()).collect();

			let mut reference = vec![0.0f32; self.frame * REFERENCE_CHANNELS];
			for (i, sample) in played.iter().enumerate() {
				reference[i * REFERENCE_CHANNELS] = *sample;
				reference[i * REFERENCE_CHANNELS + 1] = *sample;
			}
			self.prod.push(&reference);

			self.history.push_back(played);
			if self.history.len() > MAX_DELAY + 1 {
				self.history.pop_front();
			}

			let echo = self.history.len().saturating_sub(1 + self.delay);
			let mut heard: Vec<f32> = self.history[echo].iter().map(|s| s * ATTENUATION).collect();

			let before = energy(&heard);
			self.canceller.process(&mut heard);
			(before, energy(&heard))
		}
	}

	fn energy(samples: &[f32]) -> f64 {
		samples.iter().map(|s| (*s as f64).powi(2)).sum()
	}

	/// The point of the whole module: audio played out the speaker and picked up
	/// by the microphone has to come back quieter than it went in.
	#[test]
	fn cancels_the_echo_of_what_was_played() {
		let mut room = Room::new(2);
		let (mut heard, mut left, mut measured) = (0.0f64, 0.0f64, 0);

		// Two seconds: the adaptive filter needs a moment before its output means
		// anything, so only the last half second is measured.
		for round in 0..200 {
			let (before, after) = room.round();
			if round >= 150 {
				heard += before;
				left += after;
				measured += 1;
			}
		}

		assert!(measured > 0);
		let attenuation = 10.0 * (heard / left.max(f64::MIN_POSITIVE)).log10();
		assert!(attenuation > 20.0, "echo was only attenuated by {attenuation:.1} dB");
	}

	/// A call where the echo path changes length, which is what a device switch,
	/// an output stall, or somebody picking the laptop up looks like.
	///
	/// Reaching the end *is* the assertion. The adaptive filter grows to cover a
	/// long delay and has to shrink again when it shortens, and until sonora
	/// 0.2.0 that shrink indexed a slice backwards and panicked
	/// (dignifiedquire/sonora#14, `slice index starts at 13 but ends at 12`).
	/// Here that surfaces as a test failure.
	#[test]
	fn survives_a_moving_echo_delay() {
		let mut room = Room::new(MAX_DELAY - 4);

		// Long enough for the filter to grow past the size it starts at.
		for _ in 0..400 {
			room.round();
		}

		// Then the path shortens, and keeps changing, so the estimate has to
		// keep moving rather than settling once.
		for delay in [1, MAX_DELAY - 4, 2, MAX_DELAY - 2, 1] {
			room.delay = delay;
			for _ in 0..200 {
				room.round();
			}
		}

		// Still cancelling, so the filter recovered rather than merely surviving.
		let (mut heard, mut left) = (0.0f64, 0.0f64);
		for _ in 0..100 {
			let (before, after) = room.round();
			heard += before;
			left += after;
		}
		let attenuation = 10.0 * (heard / left.max(f64::MIN_POSITIVE)).log10();
		assert!(attenuation > 10.0, "the filter never re-converged: {attenuation:.1} dB");
	}

	/// Deterministic white-ish noise, so the test above measures the same room
	/// every run. xorshift, because `rand` is not a dependency and this is not
	/// cryptography.
	#[derive(Default)]
	struct Noise(u32);

	impl Noise {
		fn next(&mut self) -> f32 {
			if self.0 == 0 {
				self.0 = 0x1234_5678;
			}
			self.0 ^= self.0 << 13;
			self.0 ^= self.0 >> 17;
			self.0 ^= self.0 << 5;
			// Half scale, leaving headroom for the attenuated echo.
			self.0 as f32 / u32::MAX as f32 - 0.5
		}
	}

	/// The half of this that only a real device can prove: what a
	/// [`playback::Engine`] plays reaches the tap.
	///
	/// Ignored by default, like the rest of the device round trips, which
	/// nightly runs against a null sink with `just rs audio-devices`. Whether the
	/// microphone then stops hearing the speaker is an acoustic question about
	/// the room, not something a test can assert. Real time, since the device
	/// drains the sink on its own clock.
	#[tokio::test]
	#[ignore = "needs an output device; run by just rs audio-devices"]
	async fn taps_a_real_output_device() {
		let engine = playback::Engine::open(playback::Config::default())
			.await
			.expect("an output device");
		let control = engine.canceller(Config::default()).expect("one echo reference");
		let canceller = control.attach(48_000, 1).expect("a mono microphone");

		let mut sink = engine
			.sink(playback::Input {
				sample_rate: 48_000,
				layout: crate::Layout::Stereo,
				..Default::default()
			})
			.expect("a sink");

		// A 440 Hz tone at half scale, as the interleaved `f32` bytes a decoder
		// would hand over.
		let frames = 48_000 / 10;
		let mut tone = Vec::with_capacity(frames * 2 * 4);
		for frame in 0..frames {
			let value = (std::f32::consts::TAU * 440.0 * frame as f32 / 48_000.0).sin() * 0.5;
			for _ in 0..REFERENCE_CHANNELS {
				tone.extend_from_slice(&value.to_le_bytes());
			}
		}

		let mut energy = 0.0f64;
		let mut buf = vec![0.0f32; REFERENCE_FRAME * REFERENCE_CHANNELS];

		// Until the tap hears it rather than for a fixed count: writes are dropped
		// until the device first reads, and a device can take seconds to start
		// (PulseAudio's idle null sink renders two seconds ahead).
		let deadline = kio::clock::Instant::now().saturating_add(std::time::Duration::from_secs(10));
		while energy <= 1.0 && kio::clock::Instant::now() < deadline {
			let _ = sink.write(&tone).expect("write");
			kio::clock::sleep(std::time::Duration::from_millis(100)).await;

			// Drain the tap the way the microphone callback would, and add up
			// what the speaker was given.
			let mut state = canceller.inner.state.lock().unwrap();
			let Some(reference) = state.reference.as_mut() else {
				continue;
			};
			reference.start();
			while reference.available() >= REFERENCE_FRAME {
				reference.read(&mut buf);
				energy += buf.iter().map(|s| (*s as f64).powi(2)).sum::<f64>();
			}
		}

		assert!(energy > 1.0, "the mix never reached the echo reference");
	}
}
