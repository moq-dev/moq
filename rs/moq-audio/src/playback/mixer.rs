//! The output callback: sum every registered sink into one device buffer.
//!
//! Everything here runs on the OS audio thread, so it must not allocate, free,
//! lock, or log. That shapes the whole module:
//!
//! - Buffers and the entry list are sized once, at construction. [`MAX_SINKS`]
//!   is what makes that possible: the driver refuses to register more, so the
//!   entry list never has to grow.
//! - Commands arrive over a bounded channel, whose slots are also allocated up
//!   front, so draining it never touches the allocator.
//! - A removed sink owns a heap-backed `ring::Consumer`, so it is handed back to
//!   the driver to drop rather than dropped here.

use std::sync::Arc;
use std::sync::atomic::{AtomicU32, AtomicU64, Ordering};
use std::sync::mpsc::{Receiver, SyncSender, TryRecvError, TrySendError};
use std::time::Duration;

use super::observe::{self, Ledger};
use crate::dynamics::LimiterStage;
#[cfg(all(feature = "capture", feature = "playback"))]
use crate::resample::Remix;
use crate::ring::{self, Read};
use crate::{Error, Layout};

/// Frames mixed per pass. The callback buffer is chunked to this so the scratch
/// buffers stay a fixed size no matter what period the device asks for.
const CHUNK: usize = 1024;

/// How long a gain change takes to apply. Long enough that a step change is
/// inaudible as a click, short enough to feel instant.
const RAMP: f32 = 0.003;

/// The echo reference is the mix downmixed to stereo, whatever layout the
/// device plays, so the canceller's model survives a device switch.
#[cfg(all(feature = "capture", feature = "playback"))]
pub(crate) const REFERENCE_CHANNELS: usize = 2;

/// Sinks one device will mix. The entry list is allocated to this up front and
/// never grows, which is what keeps registration off the allocator.
///
/// Far more than a call mixes client-side in practice, and a caller that hits it
/// gets an error from [`Engine::sink`](super::Engine::sink) rather than silence.
pub(super) const MAX_SINKS: usize = 64;

/// The volume and level of one sink, shared between the caller and the audio
/// thread.
///
/// Both fields hold an `f32` via [`f32::to_bits`], since there is no atomic
/// float. `Relaxed` throughout: these are independent scalars, not a
/// publication of other memory.
#[derive(Debug)]
pub(super) struct Gain {
	/// Contiguous playout gaps, read by [`Sink::stats`](super::Sink::stats).
	underruns: AtomicU64,
	/// Nanoseconds of audio the stretch removed, read by [`Sink::stats`](super::Sink::stats).
	accelerated: AtomicU64,
	/// Volume the audio thread ramps toward.
	target: AtomicU32,
	/// Loudest sample this sink contributed since the last [`Gain::peak`].
	peak: AtomicU32,
}

impl Gain {
	pub(super) fn new() -> Self {
		Self {
			underruns: AtomicU64::new(0),
			accelerated: AtomicU64::new(0),
			target: AtomicU32::new(1.0f32.to_bits()),
			peak: AtomicU32::new(0),
		}
	}

	/// Contiguous playout gaps counted so far.
	pub(super) fn underruns(&self) -> u64 {
		self.underruns.load(Ordering::Relaxed)
	}

	/// The audio the stretch removed so far.
	pub(super) fn accelerated(&self) -> Duration {
		Duration::from_nanos(self.accelerated.load(Ordering::Relaxed))
	}

	pub(super) fn set_volume(&self, volume: f32) {
		// `clamp` propagates NaN rather than clamping it, and the ramp below
		// would then carry it into `applied`, which never recovers: every sample
		// this sink contributes is NaN for the life of the stream. A non-finite
		// request leaves the volume where it was.
		if !volume.is_finite() {
			return;
		}

		self.target.store(volume.clamp(0.0, 1.0).to_bits(), Ordering::Relaxed);
	}

	pub(super) fn volume(&self) -> f32 {
		f32::from_bits(self.target.load(Ordering::Relaxed))
	}

	/// The peak since the previous call, resetting it.
	pub(super) fn peak(&self) -> f32 {
		f32::from_bits(self.peak.swap(0, Ordering::Relaxed))
	}

	/// Raise the peak from the audio thread. A plain load/store rather than a
	/// compare-exchange loop: a reader swapping concurrently can lose one update,
	/// which costs a meter one frame of accuracy and is not worth spinning the
	/// realtime thread for.
	fn record(&self, peak: f32) {
		let current = f32::from_bits(self.peak.load(Ordering::Relaxed));
		if peak > current {
			self.peak.store(peak.to_bits(), Ordering::Relaxed);
		}
	}
}

/// Sink registration, sent from the driver to the audio thread.
pub(super) enum Command {
	/// Start mixing a sink.
	Add {
		id: u64,
		cons: Box<ring::Consumer>,
		gain: Arc<Gain>,
		completion: Arc<super::sink::Completion>,
	},
	/// Stop mixing a sink, because it was dropped or is being rebuilt for a new
	/// device.
	Remove { id: u64 },
	/// Copy the mix into an echo-cancellation reference, or stop with `None`.
	#[cfg(all(feature = "capture", feature = "playback"))]
	Reference(Option<ring::Producer>),
}

/// One sink being mixed, owned by the audio thread until it is retired.
pub(super) struct Entry {
	id: u64,
	cons: Box<ring::Consumer>,
	gain: Arc<Gain>,
	completion: Arc<super::sink::Completion>,
	/// Device deadline of the last period containing this sink's samples.
	played_at: Duration,
	underrun: bool,
	/// Gain actually applied, chasing [`Gain::target`] a step at a time.
	applied: f32,
	/// [`ring::Consumer::comfort`] as of the last read.
	comfort: u64,
	/// [`ring::Consumer::skips`] as of the last read.
	skips: u64,
	/// [`ring::Consumer::trimmed`] as of the last read.
	trimmed: u64,
	/// [`ring::Consumer::accelerated`] as of the last read.
	accelerated: u64,
}

/// Something the audio thread is done with and must not free itself.
///
/// Nothing reads these payloads, which is the point: they exist so the driver
/// thread is the one that drops them.
#[expect(
	dead_code,
	reason = "nothing reads the payloads; they exist so the driver thread drops them"
)]
pub(super) enum Retired {
	/// A sink that was removed or rebuilt.
	Sink(Entry),
	/// The echo reference a canceller replaced or gave up.
	#[cfg(all(feature = "capture", feature = "playback"))]
	Reference(ring::Producer),
}

/// The state behind the output callback.
pub(super) struct Mixer {
	entries: Vec<Entry>,
	commands: Receiver<Command>,
	/// Where anything the mixer is done with goes to be dropped, since dropping
	/// it here would free on the audio thread.
	retired: SyncSender<Retired>,
	/// Channels the device takes, which is also the bus layout's: every sink
	/// remixes into it on its way here.
	channels: usize,
	/// The device's rate, which every sink is resampled to.
	rate: u32,
	/// Per-frame gain step, so any change spans [`RAMP`] regardless of rate.
	step: f32,
	/// Accumulator for one chunk, in the device's layout.
	bus: Vec<f32>,
	/// Peak limiter on the summed playback bus.
	limiter: LimiterStage,
	/// Sum of the remaining fades of removed sinks, independent of registration slots.
	tail: Vec<f32>,
	/// Scratch for the sink being read, in the device's layout.
	scratch: Vec<f32>,
	/// Counts what the mix played, for an [`Observer`](super::Observer).
	ledger: Ledger,
	/// Frames from a sink read to the speaker, including the limiter.
	heard: usize,
	/// Where echo cancellation reads what was played. Fed the limited mix, since
	/// that is the signal the speaker gets and therefore the one the microphone
	/// hears back.
	#[cfg(all(feature = "capture", feature = "playback"))]
	reference: Option<ring::Producer>,
	/// Downmixes the bus to the reference's stereo.
	#[cfg(all(feature = "capture", feature = "playback"))]
	downmix: Remix,
	/// Stereo scratch for the downmixed reference.
	#[cfg(all(feature = "capture", feature = "playback"))]
	stereo: Vec<f32>,
}

impl Mixer {
	/// `rate` and `layout` describe the device, not the sinks: each sink
	/// resamples and remixes into the bus on its way here.
	pub(super) fn new(
		commands: Receiver<Command>,
		retired: SyncSender<Retired>,
		rate: u32,
		layout: Layout,
		observe: Arc<observe::Shared>,
	) -> Result<Self, Error> {
		// Sinks remix by speaker position, so a bus without any has nothing to
		// remix into.
		if layout.speakers().is_none() {
			return Err(Error::Unsupported(format!(
				"cannot mix into an output without speaker positions ({layout:?})"
			)));
		}

		let channels = layout.channels() as usize;
		Ok(Self {
			entries: Vec::with_capacity(MAX_SINKS),
			commands,
			retired,
			channels,
			rate,
			step: 1.0 / (rate as f32 * RAMP),
			bus: vec![0.0; CHUNK * channels],
			limiter: LimiterStage::playback(rate, channels),
			scratch: vec![0.0; CHUNK * channels],
			tail: vec![0.; ring::fade::length(rate) * channels],
			ledger: Ledger::new(observe, rate),
			heard: 0,
			#[cfg(all(feature = "capture", feature = "playback"))]
			reference: None,
			#[cfg(all(feature = "capture", feature = "playback"))]
			downmix: Remix::new(layout, Layout::Stereo)?,
			#[cfg(all(feature = "capture", feature = "playback"))]
			stereo: vec![0.0; CHUNK * REFERENCE_CHANNELS],
		})
	}

	/// Hand something the mixer is done with back to the driver to drop.
	///
	/// The channel holds one slot per command a pass can drain, and the driver
	/// empties it on every sync, so filling it takes a driver that has stopped
	/// running entirely. Dropping in place then costs one free on the audio
	/// thread, which beats leaking the item for the life of the stream.
	fn retire(&mut self, item: Retired) {
		if let Err(err) = self.retired.try_send(item) {
			let (TrySendError::Full(item) | TrySendError::Disconnected(item)) = err;
			drop(item);
		}
	}

	/// Complete sinks whose final playback deadline the callback clock has reached.
	pub(super) fn complete(&self, now: Duration) {
		// A device can queue several periods ahead of the speaker. The callback
		// clock, rather than an empty ring, proves the final period has played.
		for entry in &self.entries {
			if now >= entry.played_at {
				entry.completion.played(&entry.cons);
			}
		}
	}

	/// Report the delay from reading a sink to hearing its first frame. Even
	/// when the host delay is unknown, schedule reads with the limiter's delay.
	pub(super) fn latency(&mut self, host: Option<Duration>, frames: usize) -> Duration {
		let delay = Duration::from_secs_f64(self.limiter.latency() as f64 / self.rate as f64);
		let ahead = host.unwrap_or_default().saturating_add(delay);
		self.ledger.latency(host.map(|_| ahead), frames);
		self.heard = (ahead.as_secs_f64() * self.rate as f64).round() as usize;
		ahead
	}

	/// Fill one device buffer, interleaved at the device's channel count and in
	/// its sample format. The first frame read from the sinks sounds at `start`
	/// on the host clock and the last by `played_at` on the callback clock.
	///
	/// The whole buffer in one call, converting as each chunk goes out, so a
	/// buffer of any size is read against one clock reading rather than one per
	/// staging pass.
	pub(super) fn fill<T: cpal::Sample + cpal::FromSample<f32>>(
		&mut self,
		out: &mut [T],
		played_at: Duration,
		start: ring::Instant,
	) {
		loop {
			match self.commands.try_recv() {
				Ok(Command::Add {
					id,
					cons,
					gain,
					completion,
				}) => {
					// Start silent and ramp up, so a sink joining mid-playback
					// doesn't click.
					let entry = Entry {
						id,
						comfort: cons.comfort(),
						skips: cons.skips(),
						trimmed: cons.trimmed(),
						accelerated: cons.accelerated(),
						cons,
						gain,
						completion,
						played_at: Duration::ZERO,
						underrun: false,
						applied: 0.0,
					};

					// The driver caps registrations at MAX_SINKS, so this is
					// unreachable. Retire rather than push anyway: growing the
					// list would allocate right here on the audio thread.
					debug_assert!(self.entries.len() < MAX_SINKS, "more sinks than the driver allows");
					if self.entries.len() < MAX_SINKS {
						self.entries.push(entry);
					} else {
						self.retire(Retired::Sink(entry));
					}
				}
				Ok(Command::Remove { id }) => {
					if let Some(index) = self.entries.iter().position(|e| e.id == id) {
						let entry = self.entries.swap_remove(index);
						if let Some(fade) = &entry.cons.fade {
							fade.remove(&mut self.tail, entry.applied);
						}
						self.retire(Retired::Sink(entry));
					}
				}
				#[cfg(all(feature = "capture", feature = "playback"))]
				Ok(Command::Reference(reference)) => {
					// The old tap owns a heap ring, so it leaves the same way a
					// removed sink does rather than being freed here.
					if let Some(previous) = std::mem::replace(&mut self.reference, reference) {
						self.retire(Retired::Reference(previous));
					}
				}
				Err(TryRecvError::Empty | TryRecvError::Disconnected) => break,
			}
		}

		// Split the borrow so the per-sink loop can hold the scratch buffers.
		let Self {
			entries,
			channels,
			rate,
			step,
			bus,
			limiter,
			scratch,
			ledger,
			heard,
			#[cfg(all(feature = "capture", feature = "playback"))]
			reference,
			#[cfg(all(feature = "capture", feature = "playback"))]
			downmix,
			#[cfg(all(feature = "capture", feature = "playback"))]
			stereo,
			..
		} = self;
		let channels = *channels;

		let total = out.len() / channels;
		// Each chunk starts as many frames past the callback's start as precede
		// it, so a later chunk is not read as ahead of the clock by the chunks
		// before it.
		let mut done = 0;
		while done < total {
			let frames = (total - done).min(CHUNK);
			let samples = frames * channels;
			let now = start + Duration::from_secs_f64(done as f64 / *rate as f64);

			let fading = samples.min(self.tail.len());
			bus[..fading].copy_from_slice(&self.tail[..fading]);
			bus[fading..samples].fill(0.);
			self.tail.copy_within(fading.., 0);
			let remaining = self.tail.len() - fading;
			self.tail[remaining..].fill(0.);

			// What the observer counts: frames every sink still being written
			// supplied, and whether any of them is readable at all. A finished
			// sink plays its tail, which carries the mix while nothing written
			// is readable yet (a rendition switch), but it running out is the
			// tail ending, not a gap.
			let mut supplied = frames;
			let mut playing = false;
			let mut tail = 0;
			// The most comfort noise any sink still being written played.
			let mut comfort = 0;
			// What those sinks discarded, summed.
			let (mut skips, mut trimmed, mut accelerated) = (0, 0, 0);

			for entry in entries.iter_mut() {
				// Read even at zero volume: this is live audio, so a muted sink
				// stays on the timeline instead of queueing up and jumping when
				// it unmutes. The status only reports under/overflow, which the
				// channel has already corrected for.
				entry.cons.heard(*heard);
				let status = entry.cons.read_at(&mut scratch[..samples], now, total - done, total);
				if !matches!(status, Read::NotReady | Read::Underflow { frames: 0 }) {
					entry.played_at = played_at;
				}
				let read = match status {
					Read::NotReady => None,
					Read::Underflow { frames: read } => Some(read),
					// A declared silence is played on purpose, so it is no gap.
					Read::Ok | Read::Trimmed { .. } | Read::Comfort { .. } => Some(frames),
				};
				let missing = read
					.filter(|_| entry.completion.writing())
					.map_or(0, |read| frames - read);
				if missing > 0 && !entry.underrun {
					entry.gain.underruns.fetch_add(1, Ordering::Relaxed);
				}
				entry.underrun = missing > 0;
				let comforted = entry.cons.comfort();
				let filled = comforted - std::mem::replace(&mut entry.comfort, comforted);
				let jumps = entry.cons.skips();
				let jumps = jumps - std::mem::replace(&mut entry.skips, jumps);
				let cut = entry.cons.trimmed();
				let cut = cut - std::mem::replace(&mut entry.trimmed, cut);
				let sped = entry.cons.accelerated();
				let sped = sped - std::mem::replace(&mut entry.accelerated, sped);
				if entry.completion.writing() {
					skips += jumps;
					trimmed += cut as usize;
					accelerated += sped as usize;
					if sped > 0 {
						// In time, since a rebuilt device may run at another rate.
						let nanos = (sped as f64 * 1e9 / *rate as f64).round() as u64;
						entry.gain.accelerated.fetch_add(nanos, Ordering::Relaxed);
					}
				}
				match read {
					Some(read) if entry.completion.writing() => {
						playing = true;
						supplied = supplied.min(read);
						comfort = comfort.max(filled as usize);
					}
					Some(read) => tail = tail.max(read),
					None => {}
				}

				let target = entry.gain.volume();
				let mut applied = entry.applied;
				let mut peak = 0.0f32;

				for (input, mixed) in scratch[..samples]
					.chunks_exact(channels)
					.zip(bus[..samples].chunks_exact_mut(channels))
				{
					applied += (target - applied).clamp(-*step, *step);
					for (input, mixed) in input.iter().zip(mixed) {
						let sample = input * applied;
						peak = peak.max(sample.abs());
						*mixed += sample;
					}
				}

				entry.applied = applied;
				entry.gain.record(peak);
			}

			// Summing sinks can exceed full scale. Look ahead and reduce the mix
			// before it reaches either the speaker or the echo reference.
			limiter.process(&mut bus[..samples]);
			if !playing && tail > 0 {
				(playing, supplied) = (true, tail);
			}
			ledger.add(&bus[..samples], channels, supplied, playing, comfort);
			ledger.shed(skips, trimmed, accelerated);

			// Tap the mix on its way out. Overflow means the microphone stopped
			// draining, which the canceller notices on its own; there is nothing
			// useful to do about it from here and nothing may be logged.
			#[cfg(all(feature = "capture", feature = "playback"))]
			if let Some(reference) = reference.as_mut() {
				let stereo = &mut stereo[..frames * REFERENCE_CHANNELS];
				downmix.apply(&bus[..samples], stereo);
				reference.push(stereo);
			}

			for (out, sample) in out[done * channels..(done + frames) * channels]
				.iter_mut()
				.zip(&bus[..samples])
			{
				*out = T::from_sample(*sample);
			}

			done += frames;
		}
	}
}

#[cfg(test)]
mod tests {
	use std::sync::mpsc::{Receiver, SyncSender, sync_channel};

	use crate::ring::Push;

	use super::*;

	const RATE: u32 = 48_000;

	/// The bus most tests mix into.
	const STEREO: usize = 2;

	/// Frames pushed per test: a tenth of a second, far more than any `fill`
	/// below drains, so a short read never starves by accident.
	const FRAMES: usize = RATE as usize / 10;

	struct Harness {
		mixer: Mixer,
		commands: SyncSender<Command>,
		/// Sinks the mixer has finished with. A test asserts on this rather than
		/// on the absence of a `free`, since the point of retirement is that the
		/// audio thread never drops one.
		retired: Receiver<Retired>,
		next: u64,
		channels: usize,
		observe: Arc<observe::Shared>,
	}

	impl Harness {
		fn new(layout: Layout) -> Self {
			Self::with_depth(layout, 8)
		}

		fn with_depth(layout: Layout, depth: usize) -> Self {
			let (commands, rx) = sync_channel(depth);
			let (retired_tx, retired) = sync_channel(MAX_SINKS);
			let observe = Arc::new(observe::Shared::default());
			Self {
				mixer: Mixer::new(rx, retired_tx, RATE, layout, observe.clone()).unwrap(),
				commands,
				retired,
				next: 0,
				channels: layout.channels() as usize,
				observe,
			}
		}

		/// Register a sink and return its id plus the producer feeding it.
		///
		/// The channel runs at the device rate so no resampling sits between the
		/// pushed samples and the assertions.
		fn add(&mut self, gain: Arc<Gain>) -> (u64, ring::Producer) {
			self.add_corrected(gain, ring::Correction::Fixed { pad: true, trim: true })
		}

		/// [`add`](Self::add) a sink corrected as `correction` says.
		fn add_corrected(&mut self, gain: Arc<Gain>, correction: ring::Correction) -> (u64, ring::Producer) {
			let (prod, mut cons) = ring::channel(
				self.channels,
				RATE,
				RATE,
				ring::Config {
					latency: Duration::from_millis(10),
					capacity: Duration::from_secs(1),
					correction,
					comfort: true,
				},
			);

			cons.smooth();
			let id = self.next;
			self.next += 1;
			self.commands
				.send(Command::Add {
					id,
					cons: Box::new(cons),
					gain,
					completion: Arc::new(super::super::sink::Completion::new(
						super::super::driver::Commands::default(),
					)),
				})
				.unwrap();
			(id, prod)
		}

		/// Run one pass, which drains pending commands and reads every sink.
		///
		/// The first pass after [`add`](Self::add) is also what marks the channel's
		/// output side ready: `push` discards samples until the
		/// consumer has read once, exactly as it does for the real device before
		/// its first callback.
		fn fill(&mut self, out: &mut [f32]) {
			self.mixer.complete(Duration::ZERO);
			self.mixer.fill(out, Duration::ZERO, ring::host());
		}

		/// Fill twice and hand back the buffer, so assertions look at gain that has
		/// finished ramping in from zero.
		fn settle(&mut self, out: &mut [f32]) {
			self.fill(out);
			self.fill(out);
		}
	}

	/// Measurement-only harness: no device and no timing acceptance threshold.
	#[test]
	#[ignore = "release benchmark, run by nightly"]
	#[expect(
		clippy::disallowed_methods,
		clippy::disallowed_types,
		reason = "the benchmark measures mixer callbacks on the host clock"
	)]
	fn benchmark_mixer_callbacks() {
		println!("stretch,sinks,frames,ns_per_callback");
		for stretch in [false, true] {
			for sinks in [1, 8, 32, MAX_SINKS] {
				for frames in [128, 480, 1024, 2048] {
					let mut harness = Harness::with_depth(Layout::Stereo, MAX_SINKS);
					let correction = if stretch {
						ring::Correction::Stretch
					} else {
						ring::Correction::Fixed { pad: true, trim: true }
					};
					let mut prods: Vec<_> = (0..sinks)
						.map(|_| harness.add_corrected(Arc::new(Gain::new()), correction).1)
						.collect();
					let mut out = vec![0.0; frames * STEREO];
					harness.fill(&mut out);
					let pcm = vec![0.25 / sinks as f32; frames * STEREO];
					for prod in &mut prods {
						prod.push(&vec![0.25 / sinks as f32; 4800 * STEREO]);
					}
					let mut elapsed = std::time::Duration::ZERO;
					for iteration in 0..1000 {
						// Exercise convergence in both directions, not only cheap holds.
						let target = Duration::from_millis(if iteration % 200 < 100 { 60 } else { 120 });
						for prod in &mut prods {
							assert!(prod.set_latency(target));
							prod.push(&pcm);
						}
						let start = std::time::Instant::now();
						harness.fill(std::hint::black_box(&mut out));
						elapsed += start.elapsed();
						std::hint::black_box(&out);
					}
					println!("{stretch},{sinks},{frames},{:.1}", elapsed.as_nanos() as f64 / 1000.0);
				}
			}
		}
	}

	/// Push `frames` stereo frames of a constant sample.
	fn push(prod: &mut ring::Producer, value: f32, frames: usize) {
		prod.push(&vec![value; frames * STEREO]);
	}

	/// A callback longer than a chunk reads each chunk where it starts, so a
	/// stretched sink anchored exactly on its clock stays there with nothing
	/// to correct, rather than reading every later chunk as ahead of it.
	#[test]
	fn each_chunk_of_a_callback_reads_the_clock_where_it_starts() {
		let mut harness = Harness::new(Layout::Stereo);
		let (mut prod, cons) = ring::channel(
			STEREO,
			RATE,
			RATE,
			ring::Config {
				latency: Duration::from_millis(10),
				capacity: Duration::from_secs(2),
				correction: ring::Correction::Stretch,
				comfort: true,
			},
		);
		harness
			.commands
			.send(Command::Add {
				id: 0,
				cons: Box::new(cons),
				gain: Arc::new(Gain::new()),
				completion: Arc::new(super::super::sink::Completion::new(
					super::super::driver::Commands::default(),
				)),
			})
			.unwrap();

		// One read marks the sink ready, then a second of tone is due exactly
		// as it would play from the next callback on.
		let start = ring::host();
		harness.mixer.fill(&mut [0.0; 128 * STEREO], Duration::ZERO, start);
		let tone: Vec<f32> = (0..RATE as usize)
			.flat_map(|i| [(i as f32 * std::f32::consts::TAU * 200.0 / RATE as f32).sin() * 0.25; STEREO])
			.collect();
		assert_eq!(prod.push(&tone), Push::Ok);
		// Four chunks to a callback, in a format the mixer converts to as it
		// goes, so none of them restarts the clock.
		let callback = 4 * CHUNK;
		let mut now = start + Duration::from_millis(10);
		prod.due(now + prod.buffered(), Duration::from_secs(2));

		let period = Duration::from_secs_f64(callback as f64 / RATE as f64);
		let mut out = vec![0i16; callback * STEREO];
		for _ in 0..10 {
			harness.mixer.fill(&mut out, Duration::ZERO, now);
			now += period;
		}
		let entry = &harness.mixer.entries[0];
		assert_eq!(entry.cons.accelerated(), 0);
		assert_eq!(entry.cons.skips(), 0);
	}

	/// What a sink's stretch removes reaches its own count as well as the device's.
	#[test]
	fn a_sink_counts_what_it_sped_up() {
		let mut harness = Harness::new(Layout::Stereo);
		let gain = Arc::new(Gain::new());
		let (_, mut prod) = harness.add_corrected(gain.clone(), ring::Correction::Stretch);
		let mut observer = observe::Observer::new(harness.observe.clone()).unwrap();
		let mut now = ring::host();
		let mut out = [0.0; 480 * STEREO];
		harness.mixer.fill(&mut out, Duration::ZERO, now);
		let tone: Vec<f32> = (0..RATE as usize / 2)
			.flat_map(|i| [(i as f32 * std::f32::consts::TAU * 200.0 / RATE as f32).sin() * 0.25; STEREO])
			.collect();
		assert_eq!(prod.push(&tone), Push::Ok);
		// Due as it would play, then, once it plays, 100 ms sooner: within the stretch.
		let end = now + prod.buffered();
		for early in [Duration::ZERO, Duration::from_millis(100)] {
			prod.due(end - early, Duration::from_secs(1));
			for _ in 0..15 {
				harness.mixer.fill(&mut out, Duration::ZERO, now);
				now += Duration::from_millis(10);
			}
		}
		assert!(gain.accelerated() > Duration::ZERO);
		assert_eq!(gain.accelerated(), observer.read().unwrap().accelerated);
	}

	#[test]
	fn discards_writes_until_the_device_reads() {
		let mut harness = Harness::new(Layout::Stereo);
		let (_, mut prod) = harness.add(Arc::new(Gain::new()));

		// Nothing has read yet, so these samples are dropped rather than queued
		// to play late.
		assert_eq!(prod.push(&[1.0; 64]), Push::NotReady);

		let mut out = vec![0.0f32; 512];
		harness.fill(&mut out);
		assert!(out.iter().all(|s| *s == 0.0));

		// Now that the mixer has read once, writes land.
		assert_ne!(prod.push(&[1.0; 64]), Push::NotReady);
	}

	#[test]
	fn sums_sinks_through_the_limiter() {
		let mut harness = Harness::new(Layout::Stereo);
		let (_, mut a) = harness.add(Arc::new(Gain::new()));
		let (_, mut b) = harness.add(Arc::new(Gain::new()));
		let mut out = vec![0.0; CHUNK * STEREO];
		harness.fill(&mut out);

		let peak = [0.5, 0.5].repeat(FRAMES);
		assert_eq!(a.push(&peak), Push::Ok);
		assert_eq!(b.push(&peak), Push::Ok);
		harness.fill(&mut out);
		harness.fill(&mut out);
		let ceiling = 10f32.powf(-1.0 / 20.0);
		let tail = &out[out.len() - 64..];
		assert!(tail.iter().all(|sample| (*sample - ceiling).abs() < 1e-5));
		assert!(out.iter().all(|sample| sample.abs() <= ceiling));
	}

	#[test]
	fn latency_includes_the_actual_lookahead() {
		let mut harness = Harness::new(Layout::Stereo);
		let mut observer = observe::Observer::new(harness.observe.clone()).unwrap();
		let delay = Duration::from_secs_f64(239.0 / RATE as f64);
		let host = Duration::from_millis(10);
		let period = Duration::from_millis(5);
		assert_eq!(harness.mixer.latency(Some(host), 240), host + delay);
		assert_eq!(harness.mixer.heard, 480 + 239);
		assert_eq!(observer.read().unwrap().latency, Some(host + delay));
		assert_eq!(harness.observe.output(), Some(host + delay + period));

		assert_eq!(harness.mixer.latency(None, 240), delay);
		assert_eq!(harness.mixer.heard, 239);
		assert_eq!(observer.read().unwrap().latency, None);
		assert_eq!(harness.observe.output(), None);
	}

	#[test]
	fn limiting_never_allocates_even_on_the_first_callback() {
		let mut harness = Harness::new(Layout::Stereo);
		let (_, mut a) = harness.add(Arc::new(Gain::new()));
		let (_, mut b) = harness.add(Arc::new(Gain::new()));
		let mut out = vec![0.0; 2 * CHUNK * STEREO];
		let (_, stats) = crate::allocation::measure(|| harness.fill(&mut out));
		assert_eq!(stats.operations, 0);

		// Falling peaks above full scale fill the entire sliding minimum queue.
		let pcm: Vec<_> = (0..FRAMES)
			.flat_map(|i| [1.0 - 0.5 * i as f32 / FRAMES as f32; STEREO])
			.collect();
		assert_eq!(a.push(&pcm), Push::Ok);
		assert_eq!(b.push(&pcm), Push::Ok);
		let (_, stats) = crate::allocation::measure(|| harness.fill(&mut out));
		assert_eq!(stats.operations, 0);
		assert!(out.iter().any(|s| *s > 0.8));
	}

	#[test]
	fn volume_ramps_instead_of_stepping() {
		let mut harness = Harness::new(Layout::Stereo);
		let mut out = vec![0.0f32; 2048];

		let gain = Arc::new(Gain::new());
		let (_, mut prod) = harness.add(gain.clone());
		harness.fill(&mut out);
		push(&mut prod, 1.0, FRAMES);

		harness.settle(&mut out);
		assert!(
			(out[out.len() - 1] - 0.8912509).abs() < 1e-5,
			"gain never reached unity"
		);

		// A step to silence must not land on one sample.
		gain.set_volume(0.0);
		harness.fill(&mut out);
		assert!(out[0] > 0.8, "gain jumped: {}", out[0]);
		assert!(out[out.len() - 1].abs() < 1e-5, "gain never reached zero");

		// The whole ramp is monotonic, not just its endpoints.
		let ramp = (RATE as f32 * RAMP) as usize;
		assert!(ramp < out.len() / 2, "test buffer is shorter than the ramp");
		let start = harness.mixer.limiter.latency() * STEREO;
		for frame in out[start..start + ramp * STEREO]
			.as_chunks::<STEREO>()
			.0
			.iter()
			.collect::<Vec<_>>()
			.windows(2)
		{
			assert!(frame[1][0] <= frame[0][0] + 1e-6, "ramp was not monotonic");
		}
	}

	/// `f32::clamp` propagates NaN, so an unguarded setter would put NaN into
	/// the ramp, where it never washes out.
	#[test]
	fn a_non_finite_volume_is_ignored() {
		let gain = Gain::new();

		for bad in [f32::NAN, f32::INFINITY, f32::NEG_INFINITY] {
			gain.set_volume(bad);
			assert_eq!(gain.volume(), 1.0, "{bad} changed the volume");
		}

		gain.set_volume(0.5);
		gain.set_volume(f32::NAN);
		assert_eq!(gain.volume(), 0.5, "NaN clobbered a good volume");
	}

	/// The whole point of the guard: a poisoned gain would silently turn the
	/// device buffer into NaN.
	#[test]
	fn output_stays_finite_after_a_non_finite_volume() {
		let mut harness = Harness::new(Layout::Stereo);
		let mut out = vec![0.0f32; 2048];

		let gain = Arc::new(Gain::new());
		let (_, mut prod) = harness.add(gain.clone());
		harness.fill(&mut out);
		push(&mut prod, 0.5, FRAMES);

		gain.set_volume(f32::NAN);
		harness.settle(&mut out);

		assert!(out.iter().all(|s| s.is_finite()), "NaN reached the device buffer");
	}

	#[test]
	fn peak_reports_the_loudest_sample_then_resets() {
		let mut harness = Harness::new(Layout::Stereo);
		let mut out = vec![0.0f32; 2048];

		let gain = Arc::new(Gain::new());
		let (_, mut prod) = harness.add(gain.clone());
		harness.fill(&mut out);
		push(&mut prod, 0.25, FRAMES);

		harness.settle(&mut out);

		let peak = gain.peak();
		assert!((peak - 0.25).abs() < 1e-3, "peak was {peak}");
		assert_eq!(gain.peak(), 0.0, "peak did not reset");
	}

	#[test]
	fn removed_sinks_stop_mixing() {
		let mut harness = Harness::new(Layout::Stereo);
		let mut out = vec![0.0f32; 2048];

		let (id, mut prod) = harness.add(Arc::new(Gain::new()));
		harness.fill(&mut out);
		push(&mut prod, 1.0, FRAMES);

		harness.settle(&mut out);
		assert!(out[out.len() - 1] > 0.8);

		harness.commands.send(Command::Remove { id }).unwrap();
		harness.fill(&mut out);
		assert!(out[0] > 0.8);
		assert!(out.windows(2).all(|pair| pair[0] >= pair[1]));
		let end = harness.mixer.limiter.latency() + ring::fade::length(RATE) - 1;
		assert!(out[(end - 1) * STEREO] > 0.0);
		assert!(out[end * STEREO..].iter().all(|s| *s == 0.0));
		assert!(harness.mixer.entries.is_empty());
	}

	/// A removed sink owns a heap-backed ring buffer. Dropping it in the
	/// callback would free on the audio thread, so it goes back to the driver.
	#[test]
	fn removed_sinks_are_handed_back_rather_than_dropped() {
		let mut harness = Harness::new(Layout::Stereo);
		let mut out = vec![0.0f32; 512];

		let (id, _prod) = harness.add(Arc::new(Gain::new()));
		harness.fill(&mut out);

		harness.commands.send(Command::Remove { id }).unwrap();
		harness.fill(&mut out);

		let retired = harness
			.retired
			.try_recv()
			.expect("the removed sink was dropped in the callback");
		match retired {
			Retired::Sink(entry) => assert_eq!(entry.id, id),
			#[cfg(all(feature = "capture", feature = "playback"))]
			Retired::Reference(_) => panic!("the mixer retired the echo reference instead"),
		}
	}

	/// Echo cancellation reads what the speaker was given, so the tap has to see
	/// the summed and limited mix rather than any one sink.
	#[cfg(all(feature = "capture", feature = "playback"))]
	#[test]
	fn the_echo_reference_gets_the_limited_mix() {
		let mut harness = Harness::new(Layout::Stereo);
		let mut out = vec![0.0f32; 2048];
		let (reference, mut tap) = reference_channel();
		harness.commands.send(Command::Reference(Some(reference))).unwrap();
		let mut prods: Vec<_> = (0..3).map(|_| harness.add(Arc::new(Gain::new())).1).collect();
		harness.fill(&mut out);
		let mut heard = vec![0.0f32; 2048 * REFERENCE_CHANNELS];
		tap.read(&mut heard);
		for prod in &mut prods {
			push(prod, 0.5, FRAMES);
		}
		harness.settle(&mut out);
		tap.read(&mut heard);
		let ceiling = 10f32.powf(-1.0 / 20.0);
		let tail = &heard[heard.len() - 64..];
		assert!(
			tail.iter().all(|sample| (*sample - ceiling).abs() < 1e-5),
			"the tap saw {:?}, not the limited mix",
			&tail[..4]
		);
	}

	/// The tap owns a heap ring, so replacing or clearing it must leave by the
	/// same route a removed sink does.
	#[cfg(all(feature = "capture", feature = "playback"))]
	#[test]
	fn a_replaced_echo_reference_is_handed_back() {
		let mut harness = Harness::new(Layout::Stereo);
		let mut out = vec![0.0f32; 512];

		harness
			.commands
			.send(Command::Reference(Some(reference_channel().0)))
			.unwrap();
		harness.fill(&mut out);
		assert!(harness.retired.try_recv().is_err(), "nothing to retire yet");

		harness
			.commands
			.send(Command::Reference(Some(reference_channel().0)))
			.unwrap();
		harness.fill(&mut out);
		assert!(
			matches!(harness.retired.try_recv(), Ok(Retired::Reference(_))),
			"the replaced tap was dropped in the callback"
		);

		harness.commands.send(Command::Reference(None)).unwrap();
		harness.fill(&mut out);
		assert!(
			matches!(harness.retired.try_recv(), Ok(Retired::Reference(_))),
			"the cleared tap was dropped in the callback"
		);
	}

	/// A tap running at the device rate, so the assertions see the mix untouched
	/// by resampling.
	#[cfg(all(feature = "capture", feature = "playback"))]
	fn reference_channel() -> (ring::Producer, ring::Consumer) {
		ring::channel(
			REFERENCE_CHANNELS,
			RATE,
			RATE,
			ring::Config {
				latency: Duration::from_millis(20),
				capacity: Duration::from_millis(200),
				correction: ring::Correction::Fixed { pad: true, trim: true },
				comfort: true,
			},
		)
	}

	/// The entry list is allocated once. Growing it would allocate on the audio
	/// thread, which is why the driver caps registrations at MAX_SINKS.
	#[test]
	fn the_entry_list_never_grows() {
		let mut harness = Harness::with_depth(Layout::Stereo, MAX_SINKS);
		let mut out = vec![0.0f32; 512];

		let capacity = harness.mixer.entries.capacity();
		assert_eq!(capacity, MAX_SINKS);

		let _prods: Vec<_> = (0..MAX_SINKS).map(|_| harness.add(Arc::new(Gain::new())).1).collect();
		harness.fill(&mut out);

		assert_eq!(harness.mixer.entries.len(), MAX_SINKS);
		assert_eq!(harness.mixer.entries.capacity(), capacity, "the entry list reallocated");
	}

	#[test]
	fn silence_when_no_sink_is_registered() {
		let mut harness = Harness::new(Layout::Stereo);
		let mut out = vec![1.0f32; 512];
		harness.fill(&mut out);
		assert!(out.iter().all(|s| *s == 0.0), "callback buffer was not overwritten");
	}

	/// The bus is the device's own layout, so every speaker of a surround device
	/// carries what the sinks put there rather than silence past the front pair.
	#[test]
	fn a_surround_bus_mixes_every_speaker() {
		let mut harness = Harness::new(Layout::FivePointOne);
		let mut out = vec![0.0f32; 6 * 512];

		let (_, mut prod) = harness.add(Arc::new(Gain::new()));
		harness.fill(&mut out);
		let frame = [0.1, 0.2, 0.3, 0.4, 0.5, 0.6];
		prod.push(&frame.repeat(FRAMES));

		harness.settle(&mut out);

		let last = &out[out.len() - 6..];
		for (got, want) in last.iter().zip(frame) {
			assert!((got - want).abs() < 1e-5, "got {last:?}");
		}
	}

	/// The canceller models a stereo reference whatever the device plays, so a
	/// surround bus reaches it downmixed rather than cut to its front pair.
	#[cfg(all(feature = "capture", feature = "playback"))]
	#[test]
	fn the_echo_reference_downmixes_a_surround_bus() {
		let mut harness = Harness::new(Layout::FivePointOne);
		let mut out = vec![0.0f32; 6 * 2048];

		let (reference, mut tap) = reference_channel();
		harness.commands.send(Command::Reference(Some(reference))).unwrap();
		let (_, mut prod) = harness.add(Arc::new(Gain::new()));
		harness.fill(&mut out);

		let mut heard = vec![0.0f32; 2048 * REFERENCE_CHANNELS];
		tap.read(&mut heard);

		// Center only, which a stereo downmix splits evenly at -3 dB.
		prod.push(&[0.0, 0.0, 0.5, 0.0, 0.0, 0.0].repeat(FRAMES));
		harness.settle(&mut out);
		tap.read(&mut heard);

		let want = 0.5 * std::f32::consts::FRAC_1_SQRT_2;
		let tail = &heard[heard.len() - 64..];
		assert!(
			tail.iter().all(|s| (*s - want).abs() < 1e-5),
			"the tap saw {:?}, not the downmix",
			&tail[..4]
		);
	}

	#[test]
	fn underflow_reads_as_silence_rather_than_stale_samples() {
		let mut harness = Harness::new(Layout::Stereo);
		let mut out = vec![0.0f32; 8192];

		let (_, mut prod) = harness.add(Arc::new(Gain::new()));
		harness.fill(&mut out);
		// Far less than one pass drains, so the channel runs dry mid-buffer.
		push(&mut prod, 1.0, 64);

		harness.settle(&mut out);
		assert!(
			out[out.len() - 1].abs() < 1e-5,
			"expected silence after underflow, got {}",
			out[out.len() - 1]
		);
	}

	/// A declared silence plays as comfort noise, which the observer times
	/// apart from received audio and never counts as a gap.
	#[test]
	fn a_declared_silence_is_timed_as_comfort_noise() {
		let mut harness = Harness::new(Layout::Stereo);
		let mut observer = observe::Observer::new(harness.observe.clone()).unwrap();
		let mut out = vec![0.0f32; 4096 * STEREO];

		let (_, mut prod) = harness.add(Arc::new(Gain::new()));
		harness.fill(&mut out[..STEREO]);
		push(&mut prod, 0.5, 960);
		prod.silence();
		// The opening silence, the 960 pushed, then comfort noise.
		harness.fill(&mut out);

		let observation = observer.read().unwrap();
		assert!(observation.gaps.is_empty(), "{observation:?}");
		// Noise starts under the outgoing fade.
		let played = 4096 - (RATE as usize / 100 + 960);
		let expected = played as f64 / RATE as f64;
		assert!(
			(observation.comfort.as_secs_f64() - expected).abs() < 1e-6,
			"{:?}, want {played} frames",
			observation.comfort
		);
	}

	/// A queue trimmed back to its latency is reported as discarded audio,
	/// distinct from what the stretch sheds.
	#[test]
	fn a_trim_is_timed_as_discarded_audio() {
		let mut harness = Harness::new(Layout::Stereo);
		let mut observer = observe::Observer::new(harness.observe.clone()).unwrap();
		let mut out = vec![0.0f32; 512 * STEREO];

		let (_, mut prod) = harness.add(Arc::new(Gain::new()));
		harness.fill(&mut out[..STEREO]);
		// Past three quarters of the second of headroom above the 10 ms latency.
		push(&mut prod, 0.5, 40_000);
		harness.fill(&mut out);

		let observation = observer.read().unwrap();
		// The 10 ms prime and the push, less the buffer read and the latency kept.
		let trimmed = 480 + 40_000 - 512 - 480;
		assert_eq!(
			observation.trimmed,
			Duration::from_secs_f64(trimmed as f64 / RATE as f64)
		);
		assert_eq!(observation.skips, 1);
		assert_eq!(observation.accelerated, Duration::ZERO);
	}
}
