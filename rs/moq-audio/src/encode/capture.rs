//! Publish a capture consumer as an encoded audio track.

use std::fmt;
use std::sync::Arc;
use std::task::{Poll, ready};

use moq_mux::rate::{Grant, Policy, Target};
use moq_net::bandwidth::Rate;
use moq_net::clock::Instant;

use moq_mux::catalog::hang::CatalogExt;

use super::{Clock, Options, Producer};
use crate::capture;
use crate::{Error, Frame, Level};

/// Capture and encode settings for [`publish_capture`].
///
/// Samples are stamped on the catalog's [`clock`](moq_mux::catalog::Producer::clock), the one
/// its consumers are told about, so a concurrent video capture on the same catalog stays aligned.
/// A microphone or Windows loopback buffer is placed at the capture instant of its first sample,
/// mapped through the catalog clock's own correlation. A source with no usable capture time, such
/// as macOS system audio, places the buffer to end when the source received it, which runs late
/// by its delivery delay.
///
/// The device counts samples on its own clock, so the encode resamples by up to 2000 ppm to keep
/// each buffer at its capture instant rather than drift from it by the sample count. Stamps that
/// stay over 100 ms behind for a second, such as after a suspended host, re-anchor the timeline so
/// the gap lands in the PTS; over 100 ms ahead, input is dropped until they catch up.
///
/// [`Publication::set_muted`] stops publishing without ending the track, and
/// [`Publication::finish`] ends it cleanly.
///
/// `#[non_exhaustive]`: construct via [`Capture::new`] and set
/// fields, so new publication settings can be added without changing
/// [`publish_capture`].
#[derive(Clone, Debug)]
#[non_exhaustive]
pub struct Capture {
	/// An independent reader from the shared capture producer.
	pub capture: capture::Consumer,
	/// The track's stable codec and encode settings. [`publish_capture`] uses
	/// [`Clock::Host`] when [`Options::clock`] is `None` and rejects
	/// [`Clock::Samples`] explicitly.
	pub encode: Options,
	/// Encode only while a subscriber wants the track, retaining raw audio up to its `max_age`
	/// meanwhile.
	///
	/// On by default; `false` encodes continuously for the whole publish. On, capture stays open (unlike
	/// `moq_video`'s `on_demand`, which closes the camera between viewers), and a
	/// subscriber encodes the retained past before continuing live, so it reaches the same history
	/// for less work while nobody listens. Tracks with an unlimited `max_age` keep 30 seconds, the
	/// default media max age.
	pub on_demand: bool,
}

impl Capture {
	/// Publish samples from this independent capture consumer.
	pub fn new(capture: capture::Consumer) -> Self {
		Self {
			capture,
			encode: Options::default(),
			on_demand: true,
		}
	}
}

/// The capture publication's current lifecycle state.
#[derive(Clone, Debug)]
#[non_exhaustive]
pub enum Status {
	/// Raw audio is retained until a subscriber needs encoding.
	Waiting,
	/// The [`Driver`] has not started yet.
	Starting,
	/// Post-processing samples are being encoded and published.
	Live,
	/// The source failed, or the driver ended with a conversion, encoding, or
	/// publishing error. Either drops the track unfinished, discarding any retained history.
	Failed(Error),
	/// The MoQ track ended, by [`Publication::finish`] or because it closed, so the driver has
	/// stopped.
	Ended,
	/// The [`Driver`] or its [`run`](Driver::run) future was dropped before it
	/// finished, dropping the track unfinished.
	Cancelled,
}

/// A snapshot of a capture publication's lifecycle.
///
/// Levels are deliberately not here: they change every buffer, so they would
/// drown out the transitions [`Publication::changed`] exists to report. Read
/// them with [`Publication::level`] instead.
#[derive(Clone, Debug)]
pub struct State {
	status: Status,
	source: capture::Source,
	device: Option<capture::Device>,
}

impl State {
	/// The publication's current lifecycle state.
	pub fn status(&self) -> &Status {
		&self.status
	}

	/// The selected source, including an unresolved default microphone.
	pub fn source(&self) -> &capture::Source {
		&self.source
	}

	/// The concrete microphone in use, or the last one that failed while live.
	///
	/// This is `None` for system and application audio capture.
	pub fn device(&self) -> Option<&capture::Device> {
		self.device.as_ref()
	}
}

/// What a capture [`Publication`] has read and encoded, cumulative for its life.
#[derive(Clone, Debug, Default, PartialEq)]
#[non_exhaustive]
pub struct Stats {
	/// Capture buffers read, including ones a mute kept unpublished.
	pub buffers: u64,
	/// Codec packets written to the track.
	pub frames: u64,
	/// Payload bytes of those packets.
	pub bytes: u64,
	/// Interleaved input samples lost before encoding: ones the capture dropped before this
	/// publication read them, such as while it fell behind, and ones a gap or clock jump made the
	/// encode discard, such as the partial frame it cut off. Audio a mute or on-demand expiry skips
	/// is not lost.
	pub dropped_samples: u64,
	/// The newest packet written, once one was.
	pub last_write: Option<PacketWrite>,
}

/// A packet a capture publication wrote: its media timestamp and the wall time it was written.
///
/// The sender's side of [`decode::Stats::arrival`](crate::decode::Stats::arrival): pairing the
/// two for one timestamp estimates delivery time, given synchronized wall clocks, and mapping
/// `wall` onto the broadcast clock estimates how old the audio was when written, which includes
/// the age of retained audio replayed to a late subscriber.
#[derive(Clone, Debug, PartialEq)]
#[non_exhaustive]
pub struct PacketWrite {
	/// The media timestamp the packet was stamped with, on the broadcast clock.
	pub timestamp: moq_net::Timestamp,
	/// The wall time the packet was written to the track.
	pub wall: kio::clock::Wall,
}

#[derive(Clone, Debug)]
struct Published {
	state: State,
	revision: u64,
}

/// Capture audio and publish it as an encoded MoQ track.
///
/// Registers the rendition before any samples are read, and returns a handle
/// that observes the publication plus the [`Driver`] that encodes it.
pub fn publish_capture<E: CatalogExt>(
	broadcast: moq_net::broadcast::Producer,
	catalog: moq_mux::catalog::Producer<E>,
	mut options: Capture,
) -> Result<(Publication, Driver), Error> {
	// A capture must follow the host clock so it stays aligned with video.
	match options.encode.clock {
		Some(Clock::Samples) => {
			return Err(Error::Unsupported(
				"publish_capture requires Clock::Host, but options.encode.clock explicitly requested Clock::Samples"
					.into(),
			));
		}
		None | Some(Clock::Host) => options.encode.clock = Some(Clock::Host),
	}
	let clock = catalog.clock();
	let input = options.capture.input().clone();
	let mut producer = Producer::new(&broadcast, catalog, input, &options.encode)?;
	let stats = kio::Producer::new(Stats::default());
	producer.record(stats.clone());
	let track_name: Arc<str> = producer.track_name().into();
	let ceiling = producer.bitrate();
	let reservation = options.encode.bandwidth.reserve(&producer.demand(), ceiling);
	let config = &options.encode.config;
	let policy = (config.codec == super::Codec::Opus).then(|| {
		let mut policy = Policy::new(ceiling);
		// Preserve 16 kbps for speech and twice that for music or unclassified stereo.
		let floor = match config.kind {
			Some(super::Kind::Voice) => 16_000,
			None if config.layout.channels() == 1 => 16_000,
			_ => 32_000,
		};
		policy.min = Rate::from_bps(floor).min(ceiling);
		policy
	});
	let state = kio::Producer::new(Published {
		state: State {
			status: Status::Starting,
			source: options.capture.source().clone(),
			device: options.capture.device().cloned(),
		},
		revision: 0,
	});
	let level = kio::Producer::new(Level::default());
	let control = kio::Producer::new(Control::default());
	let publication = Publication {
		state: state.consume(),
		level: level.consume(),
		stats: stats.consume(),
		control: control.clone(),
		observed: 0,
		track_name,
	};
	let driver = Driver {
		_broadcast: broadcast,
		_allocator: options.encode.bandwidth,
		reservation,
		policy,
		producer: Some(producer),
		capture: options.capture,
		on_demand: options.on_demand,
		clock,
		state,
		level,
		stats,
		control: Controls {
			requested: control.consume(),
			applied: Control::default(),
		},
	};
	Ok((publication, driver))
}

/// A handle that observes, mutes, and finishes a capture publication.
///
/// Clones observe and control the same MoQ track. Dropping it changes nothing: the
/// [`Driver`] owns the publication, and a mute stays as the last handle set it.
pub struct Publication {
	state: kio::Consumer<Published>,
	level: kio::Consumer<Level>,
	stats: kio::Consumer<Stats>,
	control: kio::Producer<Control>,
	observed: u64,
	track_name: Arc<str>,
}

impl Clone for Publication {
	fn clone(&self) -> Self {
		Self {
			state: self.state.clone(),
			level: self.level.clone(),
			stats: self.stats.clone(),
			control: self.control.clone(),
			observed: self.state.read().revision,
			track_name: self.track_name.clone(),
		}
	}
}

impl fmt::Debug for Publication {
	fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
		f.debug_struct("Publication")
			.field("track_name", &self.track_name)
			.field("state", &self.state.read().state)
			.finish_non_exhaustive()
	}
}

impl Publication {
	/// The stable track name registered for this publication.
	pub fn track_name(&self) -> &str {
		&self.track_name
	}

	/// Return the latest state without waiting.
	pub fn state(&self) -> State {
		self.state.read().state.clone()
	}

	/// The post-processing level of the most recent capture buffer.
	///
	/// Measured after the capture processing chain, so it is what a local meter
	/// or an active-speaker check wants. Zero while the input is closed.
	///
	/// A mute leaves it measuring the input, so a UI can tell a muted talker they
	/// are speaking. A meter that should read zero while muted checks
	/// [`muted`](Self::muted) first.
	pub fn level(&self) -> Level {
		*self.level.read()
	}

	/// Stop or resume publishing the captured audio, without ending the track.
	///
	/// A mute ends the published audio where it stands, as a voice encode does when its talker
	/// falls silent: subscribers stay subscribed, decoders read
	/// [`Read::End`](crate::decode::Read::End), and players fill the pause with comfort noise.
	/// Nothing captured while muted is encoded or retained for a later subscriber, including
	/// buffers the capture still holds when the unmute lands. Unmuting resumes with the first
	/// buffer captured after it, stamped at its capture instant like every other,
	/// so the audio stays on the clock its video uses across the pause.
	///
	/// A buffer is judged by its first sample's capture instant, so one that straddles the
	/// unmute is skipped whole. That instant is an estimate that can run late, and a buffer
	/// that passes can open with up to that much audio captured just before the unmute: cpal's
	/// timestamps are placed on the monotonic clock by the earliest arrival the stream predicts,
	/// which still trails capture by the shortest delay a callback was delivered with, and where
	/// the host gives no usable capture time (macOS system audio, a cpal callback whose
	/// timestamp can't be placed, a WASAPI timestamp error), the source places the buffer to
	/// end when it received it, late by its whole delivery delay.
	///
	/// The capture keeps reading and [`level`](Self::level) keeps measuring. A mute set before
	/// the [`Driver`] runs publishes nothing until unmuted.
	pub fn set_muted(&self, muted: bool) {
		if let Ok(mut current) = self.control.write()
			&& current.muted != muted
		{
			current.muted = muted;
			match muted {
				true => current.mutes += 1,
				false => current.unmuted = Some(Instant::now()),
			}
		}
	}

	/// Whether the publication is muted, as [`set_muted`](Self::set_muted) last set it.
	pub fn muted(&self) -> bool {
		self.control.read().muted
	}

	/// End the track cleanly, so subscribers read its end rather than an error.
	///
	/// The [`Driver`] stops reading capture buffers, publishes what it still holds, including any
	/// retained history, finishes the track, and [`run`](Driver::run) returns `Ok(())` with the
	/// status [`Ended`](Status::Ended). The shared capture and its other consumers keep running.
	/// Repeating it, from any clone or after the driver exited, changes nothing.
	pub fn finish(&self) {
		if let Ok(mut current) = self.control.write()
			&& !current.finished
		{
			current.finished = true;
		}
	}

	/// What the publication has read and encoded so far.
	pub fn stats(&self) -> Stats {
		self.stats.read().clone()
	}

	/// Wait for a lifecycle change, or return `None` after the driver exits.
	///
	/// Only [`State`] transitions wake this; a level change does not.
	pub async fn changed(&mut self) -> Option<State> {
		let observed = self.observed;
		let published = self
			.state
			.wait(move |published| {
				if published.revision != observed {
					Poll::Ready((**published).clone())
				} else {
					Poll::Pending
				}
			})
			.await
			.ok()?;
		self.observed = published.revision;
		Some(published.state)
	}

	/// Whether the driver has exited.
	pub fn is_finished(&self) -> bool {
		self.state.is_closed()
	}
}

/// Publishing a consumer can be spawned independently of the device's platform affinity.
#[expect(dead_code, reason = "a compile-time `Send` assertion, never called")]
fn assert_driver_send(driver: Driver) {
	fn is_send<T: Send>(_: &T) {}
	is_send(&driver.run());
}

/// The task that encodes one consumer without owning its capture device.
///
/// Dropping it, or its [`run`](Self::run) future, cancels the track and leaves the
/// shared capture and its other consumers running.
pub struct Driver {
	_broadcast: moq_net::broadcast::Producer,
	// A reservation holds only a weak reference to its registry.
	_allocator: moq_net::bandwidth::Allocator,
	reservation: moq_net::bandwidth::Reservation,
	policy: Option<Policy>,
	producer: Option<Producer>,
	capture: capture::Consumer,
	on_demand: bool,
	clock: moq_mux::Clock,
	state: kio::Producer<Published>,
	level: kio::Producer<Level>,
	stats: kio::Producer<Stats>,
	control: Controls,
}

impl fmt::Debug for Driver {
	fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
		f.debug_struct("Driver").finish_non_exhaustive()
	}
}

impl Drop for Driver {
	fn drop(&mut self) {
		// Dropped before `run` finished, e.g. a sibling task failed: the track drops unfinished
		// before observers learn of the cancellation.
		drop(self.producer.take());
		// A no-op once `run` closed the state on its own terminal status.
		publish_state(&self.state, Status::Cancelled);
		publish_level(&self.level, Level::default());
	}
}

/// Why [`Driver::drive`] stopped without an encoding or publishing error.
enum End {
	/// The track closed, or [`Publication::finish`] asked to end it.
	Closed,
	/// The source failed.
	Failed(Error),
}

impl Driver {
	/// Encode until the track closes, [`Publication::finish`] is called, or the source fails, then
	/// end the track.
	///
	/// A source failure drops the track unfinished, discarding any retained history, and returns
	/// the failure.
	pub async fn run(mut self) -> Result<(), Error> {
		let end = self.drive().await;
		let mut producer = self.producer.take().unwrap();
		let now = self.clock.now();
		// Held until the state closes, so the track outlives its terminal status.
		let mut finished = None;
		let result = match end {
			Ok(End::Failed(failure)) => {
				drop(producer);
				// The meter goes quiet before observers learn of the failure.
				self.publish_level(Level::default());
				self.update(Status::Failed(failure.clone()));
				Err(failure)
			}
			// The track closed, or encoding or publishing failed.
			end => {
				let ended = match end.and_then(|_| producer.set_active(false, now)) {
					// A finish that fails drops the track unfinished itself.
					Ok(()) => producer.finish().map(|track| finished = Some(track)),
					Err(err) => {
						drop(producer);
						Err(err)
					}
				};
				match ended {
					Ok(()) => {
						self.update(Status::Ended);
						Ok(())
					}
					Err(err) => {
						self.update(Status::Failed(err.clone()));
						Err(err)
					}
				}
			}
		};
		self.publish_level(Level::default());
		let _ = self.state.close();
		drop(finished);
		result
	}

	async fn drive(&mut self) -> Result<End, Error> {
		let producer = self.producer.as_mut().unwrap();
		let track = producer.track()?.clone();
		let mut retention = Retention {
			track: track.clone(),
			on_demand: self.on_demand,
			clock: self.clock.clone(),
			state: &self.state,
			level: &self.level,
		};
		let reader = &mut self.capture;
		let control = &mut self.control;
		let stats = &self.stats;
		let mut grant = self
			.policy
			.take()
			.map(|policy| Grant::new(self.reservation.consume(), policy));
		let mut lost_remainder = 0;
		// Whether a mute ended the audio since the last buffer published, so a loss reported now
		// falls inside the end it declared rather than in published audio.
		let mut paused = false;
		retention.refresh(producer)?;
		loop {
			tokio::select! {
				biased;
				_ = track.closed() => return Ok(End::Closed),
				// Ahead of the read, so a buffer waiting when the mute or finish lands is not
				// published.
				ended = control.changed() => {
					if control.finished() {
						return Ok(End::Closed);
					}
					if ended {
						producer.discontinuity()?;
						paused = true;
					}
				},
				target = kio::wait(|waiter| match &mut grant {
					Some(grant) => grant.poll_next(waiter),
					None => Poll::Pending,
				}) => match target {
					Ok(Target::Enabled(rate)) => producer.adapt_bitrate(rate)?,
					Ok(Target::Disabled) => unreachable!("audio has no lower rendition"),
					// The allocator went away permanently. Hold the last applied rate.
					Err(_) => grant = None,
				},
				samples = reader.read() => {
					let samples = match samples {
						Ok(samples) => samples,
						Err(error) => return Ok(End::Failed(error)),
					};
					// A mute or finish that landed while this buffer was read applies before it.
					let ended = control.check();
					if control.finished() {
						return Ok(End::Closed);
					}
					if ended {
						producer.discontinuity()?;
						paused = true;
					}
					let dropped = if samples.gap { reader.dropped_samples() } else { 0 };
					if let Ok(mut stats) = stats.write() {
						stats.buffers += 1;
						stats.dropped_samples += dropped;
					}
					// Unmuting needs nothing more: the anchor the mute dropped is taken from the
					// first buffer published after it.
					let muted = control.skips(samples.captured);
					paused |= muted;
					// While muted nothing is published to lose, and the mute already dropped the anchor.
					if samples.gap && !muted {
						if !paused {
							producer.report_capture_loss(dropped, &mut lost_remainder);
						}
						producer.reanchor_lost();
					}
					if samples.data.is_empty() { continue; }
					retention.level(Level::measure(&samples.data));
					retention.refresh(producer)?;
					if muted { continue; }
					paused = false;
					let timestamp = stamp(&retention.clock, samples.captured)?;
					producer.write(&frame(&samples.data, timestamp)?)?;
				}
				changed = retention.changed(producer) => changed?,
			}
		}
	}

	fn update(&self, status: Status) {
		publish_state(&self.state, status);
	}

	fn publish_level(&self, level: Level) {
		publish_level(&self.level, level);
	}
}

/// Publish a lifecycle transition, skipping one that changes nothing.
///
/// Levels and repeated capture states must not wake lifecycle-only observers.
fn publish_state(state: &kio::Producer<Published>, status: Status) {
	let Ok(mut published) = state.write() else { return };
	// A repeated status changes nothing an observer can see; a failure always carries news.
	if !matches!(status, Status::Failed(_))
		&& std::mem::discriminant(&published.state.status) == std::mem::discriminant(&status)
	{
		return;
	}
	published.state.status = status;
	published.revision = published.revision.wrapping_add(1);
}

/// Levels ride their own channel: they change every buffer, so folding them
/// into [`State`] would wake every [`Publication::changed`] waiter at the
/// capture rate and rebuild the whole snapshot to do it.
fn publish_level(level: &kio::Producer<Level>, now: Level) {
	let Ok(mut published) = level.write() else { return };
	if *published != now {
		*published = now;
	}
}

/// The mute and finish a [`Publication`] requests.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
struct Control {
	muted: bool,
	/// How many mutes were requested, so the [`Driver`] still ends the audio for a mute it
	/// never saw applied, one undone before it looked.
	mutes: u64,
	/// When the last unmute was requested. A buffer captured before it may hold muted audio,
	/// even one the capture queued or delivered after it.
	unmuted: Option<Instant>,
	/// Whether [`Publication::finish`] asked to end the track. Never undone.
	finished: bool,
}

/// The [`Driver`]'s side of the control: the requested one, and the one it applied last.
struct Controls {
	requested: kio::Consumer<Control>,
	applied: Control,
}

impl Controls {
	/// Applies `requested`, returning whether a mute landed since the last one applied while
	/// the audio was still going, which ends it.
	fn apply(&mut self, requested: Control) -> bool {
		let ended = !self.applied.muted && requested.mutes != self.applied.mutes;
		self.applied = requested;
		ended
	}

	/// Whether the applied control asks to finish the track.
	fn finished(&self) -> bool {
		self.applied.finished
	}

	/// Applies the requested control without waiting, returning whether a mute ends the audio.
	fn check(&mut self) -> bool {
		let requested = *self.requested.read();
		self.apply(requested)
	}

	/// Whether a buffer captured at `captured` stays unpublished under the applied mute: one
	/// captured while muted, or before the last unmute, even if only its first sample was. The
	/// source's estimate of `captured` can run late, so a buffer that passes can open with up
	/// to that much audio from before the unmute (see [`Publication::set_muted`]).
	fn skips(&self, captured: Instant) -> bool {
		self.applied.muted || self.applied.unmuted.is_some_and(|unmuted| captured < unmuted)
	}

	/// Waits until the requested control differs from the applied one, applies it, and resolves
	/// to whether a mute ends the audio. Once every [`Publication`] is gone nothing can change it,
	/// so this stays pending.
	#[kio::wrapper]
	fn poll_changed(&mut self, waiter: &kio::Waiter) -> Poll<bool> {
		let applied = self.applied;
		// The closed channel's guard borrows the request, so it goes before the apply.
		let requested = ready!(self.requested.poll(waiter, |requested| match **requested != applied {
			true => Poll::Ready(**requested),
			false => Poll::Pending,
		}))
		.ok();
		match requested {
			Some(requested) => Poll::Ready(self.apply(requested)),
			None => Poll::Pending,
		}
	}
}

/// The capture instant `captured` on `clock`, in microseconds.
fn stamp(clock: &moq_mux::Clock, captured: Instant) -> Result<u64, Error> {
	// Clamp to the nearest instant the clock can name: a host can stamp a
	// chunk after now, or a newly created clock can begin after capture.
	let timestamp = match clock.capture(captured) {
		Err(moq_mux::Error::InvalidCapture) => {
			let now = clock.now();
			let ago = Instant::now().saturating_duration_since(captured).as_micros();
			if ago > now.as_micros().expect("the broadcast clock is scaled") {
				moq_net::Timestamp::ZERO
			} else {
				now
			}
		}
		timestamp => timestamp?,
	};
	Ok(timestamp.as_micros()? as u64)
}

/// Encodes retained history while a subscriber wants it, and expires it otherwise.
/// Publishes whether the track is live or waiting.
struct Retention<'a> {
	/// Watched for a live subscription: only one states how far back it reaches, which sizes
	/// the replay. Other demand, such as a relay's TRACK ahead of its SUBSCRIBE or a fetch,
	/// keeps the audio retained for the subscription that follows rather than replaying all of it.
	track: moq_net::track::Producer,
	on_demand: bool,
	clock: moq_mux::Clock,
	state: &'a kio::Producer<Published>,
	level: &'a kio::Producer<Level>,
}

impl Retention<'_> {
	/// Expire retained history, then encode one retained frame if wanted.
	fn refresh(&self, producer: &mut Producer) -> Result<(), Error> {
		let active = !self.on_demand || self.track.subscription().is_some();
		producer.set_active(active, self.clock.now())?;
		publish_state(self.state, if active { Status::Live } else { Status::Waiting });
		Ok(())
	}

	/// Wait for a change in subscription, the next expiry, or the next retained frame to encode,
	/// then [`refresh`](Self::refresh).
	async fn changed(&mut self, producer: &mut Producer) -> Result<(), Error> {
		if producer.backlog_ready() {
			// Keep the microphone queue moving between codec frames during a long catch-up.
			tokio::task::yield_now().await;
			return self.refresh(producer);
		}
		let delay = producer
			.backlog_deadline()
			.map(|at| at.saturating_sub(self.clock.now().try_into().expect("the broadcast clock is scaled")));

		tokio::select! {
			changed = self.track.subscription_changed() => { changed?; }
			_ = async {
				match delay { Some(delay) => kio::clock::sleep(delay).await, None => std::future::pending().await }
			} => {}
		}
		self.refresh(producer)
	}

	fn level(&self, level: Level) {
		publish_level(self.level, level);
	}
}

/// Pack interleaved `f32` samples into a timestamped [`Frame`] of little-endian
/// bytes (i.e. [`crate::Format::F32`]).
fn frame(samples: &[f32], timestamp_us: u64) -> Result<Frame, Error> {
	let mut bytes = Vec::with_capacity(std::mem::size_of_val(samples));
	for sample in samples {
		bytes.extend_from_slice(&sample.to_le_bytes());
	}
	Ok(Frame::new(moq_net::Timestamp::from_micros(timestamp_us)?, bytes.into()))
}

#[cfg(test)]
mod tests {
	use super::*;
	use crate::bus::{Bus, Config as BusConfig, Strip};
	use crate::capture::Samples;
	use crate::encode::Codec;
	use moq_mux::catalog::Stream;
	use moq_mux::container::{Consumer as Track, Kind, Read, legacy::Wire};
	use std::time::Duration;

	#[tokio::test(start_paused = true)]
	async fn capture_follows_grants_without_republishing() {
		use crate::encode::Kind::{Music, Voice};
		use moq_net::bandwidth;

		for (codec, kind, requested, floor) in [
			(Codec::Opus, Some(Voice), Some(64_000), 16_000),
			(Codec::Opus, Some(Music), Some(64_000), 32_000),
			(Codec::Opus, None, None, 32_000),
			(Codec::Opus, Some(Voice), Some(12_000), 12_000),
			(Codec::Pcm, None, None, 48_000 * 2 * 32),
		] {
			let (capture, _samples) = capture::test_source();
			let mut broadcast = moq_net::broadcast::Info::new().produce();
			let consumer = broadcast.consume();
			let catalog = moq_mux::catalog::Producer::new(&mut broadcast, moq_mux::catalog::Config::default()).unwrap();
			let estimate = bandwidth::Producer::new();
			let allocator = bandwidth::Allocator::new(estimate.consume());
			let mut options = Capture::new(capture.consume());
			options.encode.track = Some("audio".into());
			options.encode.bandwidth = allocator;
			options.encode.config.codec = codec;
			options.encode.config.kind = kind;
			options.encode.config.bitrate = requested.map(Rate::from_bps);
			let (publication, driver) = publish_capture(broadcast, catalog.clone(), options).unwrap();
			let _track = subscribe(&consumer, MAX).await;
			let mut revisions = catalog.consume().unwrap();
			revisions.next().await.unwrap().unwrap();
			let ceiling = catalog.snapshot().audio.renditions["audio"].bitrate.unwrap();
			let reported = || catalog.stats()["audio"].bitrate.unwrap();
			assert_eq!(reported(), ceiling);
			let share = driver.reservation.consume();
			let mut run = std::pin::pin!(driver.run());
			let noop = kio::Waiter::noop();
			let mut check = |bps: Option<u64>| {
				estimate.set(bps.map(Rate::from_bps)).unwrap();
				assert!(noop.poll_future(run.as_mut()).is_pending());
				assert_eq!(catalog.snapshot().audio.renditions["audio"].bitrate, Some(ceiling));
				assert!(revisions.poll_next(&noop).is_pending());
				reported()
			};
			let middle = (ceiling + floor) / 2;
			assert_eq!(check(Some(middle)), middle);
			assert_eq!(check(Some(middle - 1)), middle);
			assert_eq!(check(None), middle);
			assert_eq!(check(Some(0)), floor);
			assert_eq!(check(Some(ceiling * 2)), floor);
			assert_eq!(share.peek(), Some(Rate::from_bps(ceiling)));
			tokio::time::advance(Duration::from_secs(1)).await;
			assert_eq!(check(Some(ceiling * 2)), (floor + floor / 4).min(ceiling));
			// One doubling per four seconds of ramp allowance, even with no new estimate.
			tokio::time::advance(Duration::from_secs(16)).await;
			assert_eq!(check(Some(ceiling * 2)), ceiling);
			publication.finish();
			run.await.unwrap();
		}
	}

	struct Fixture {
		capture: capture::Producer,
		samples: kio::Queue<Result<Samples, Error>>,
		publication: Publication,
		driver: Driver,
		broadcast: moq_net::broadcast::Consumer,
		catalog: moq_mux::catalog::Producer,
		epoch: Instant,
	}

	fn fixture(on_demand: bool) -> Fixture {
		fixture_codec(on_demand, Codec::Pcm)
	}

	fn fixture_codec(on_demand: bool, codec: Codec) -> Fixture {
		fixture_rate(on_demand, codec, 48_000)
	}

	/// A stereo capture at `sample_rate`.
	fn fixture_rate(on_demand: bool, codec: Codec, sample_rate: u32) -> Fixture {
		let (capture, samples) = capture::test_source_with(sample_rate, 2);
		let mut broadcast = moq_net::broadcast::Info::new().produce();
		let consumer = broadcast.consume();
		let epoch = Instant::now().saturating_sub(Duration::from_secs(1));
		let clock = moq_mux::Clock::at(epoch, kio::clock::wall()).unwrap();
		let catalog = moq_mux::catalog::Producer::new(
			&mut broadcast,
			moq_mux::catalog::Config::default()
				.with_clock(clock)
				.with_max_age(Duration::from_secs(30)),
		)
		.unwrap();
		let mut options = Capture::new(capture.consume());
		options.encode.track = Some("audio".into());
		options.encode.config.codec = codec;
		options.on_demand = on_demand;
		let (publication, driver) = publish_capture(broadcast, catalog.clone(), options).unwrap();
		Fixture {
			capture,
			samples,
			publication,
			driver,
			broadcast: consumer,
			catalog,
			epoch,
		}
	}

	/// Subscribe with a `max` delay, which bounds how much retained history the encoder replays.
	async fn subscribe(broadcast: &moq_net::broadcast::Consumer, max: Duration) -> Track<Wire> {
		let subscription = moq_net::track::Subscription::default().with_ranges([moq_net::track::Range::from(
			moq_net::track::Start::Live {
				min: None,
				max: Some(max),
			},
		)]);
		let subscriber = broadcast.track("audio").unwrap().subscribe(subscription).await.unwrap();
		Track::new(subscriber, Wire(Kind::Audio))
	}

	async fn packet(track: &mut Track<Wire>) -> moq_mux::container::Frame {
		loop {
			if let Some(Read::Frame { frame, .. }) = track.read().await.unwrap() {
				return frame;
			}
		}
	}

	/// A live subscription's reach that keeps a mute's end: one at zero skips to the newest group
	/// and past the marker before it.
	const MAX: Duration = Duration::from_secs(30);

	/// The next frame, and how many ends came before it.
	async fn next_frame(track: &mut Track<Wire>) -> (usize, moq_mux::container::Frame) {
		let mut ends = 0;
		loop {
			match track.read().await.unwrap() {
				Some(Read::Frame { frame, .. }) => return (ends, frame),
				Some(Read::End { .. }) => ends += 1,
				Some(_) => {}
				None => panic!("the track ended"),
			}
		}
	}

	/// Push a stereo block of `value` captured `at` past the epoch, and wait until the capture
	/// fans it out.
	async fn push(
		samples: &kio::Queue<Result<Samples, Error>>,
		observer: &mut capture::Consumer,
		epoch: Instant,
		at: Duration,
		value: f32,
	) {
		let mut block = Samples::plain(vec![value; 1920], false, 0);
		block.captured = epoch.saturating_add(at);
		samples.try_push(Ok(block)).unwrap();
		observer.read().await.unwrap();
	}

	/// Unmute `at` past the epoch, moving the paused clock there first, so a buffer captured
	/// from then on is published and one captured before it is not.
	async fn unmute(publication: &Publication, epoch: Instant, at: Duration) {
		let ahead = epoch.saturating_add(at).saturating_duration_since(Instant::now());
		tokio::time::advance(ahead).await;
		assert_eq!(
			Instant::now(),
			epoch.saturating_add(at),
			"the clock is already past the unmute"
		);
		publication.set_muted(false);
	}

	/// Wait until the driver has read a block of `value`, which publishes its level.
	async fn measured(publication: &Publication, value: f32) {
		let level = Level::measure(&[value; 1920]);
		while publication.level() != level {
			tokio::task::yield_now().await;
		}
	}

	fn values(frame: &moq_mux::container::Frame) -> Vec<f32> {
		crate::Format::F32
			.as_interleaved_f32(&frame.payload, 2)
			.unwrap()
			.into_owned()
	}

	async fn status(publication: &mut Publication, reached: impl Fn(&Status) -> bool) {
		while !reached(publication.state().status()) {
			publication.changed().await.expect("driver still alive");
		}
	}

	/// Wait until the driver has read and retained a buffer, which publishes its level.
	async fn retained(publication: &Publication) {
		while publication.level() == Level::default() {
			tokio::task::yield_now().await;
		}
	}

	/// An HLS-only viewer of an on-demand capture, as a default `moq import capture` publishes,
	/// starts it and gets a playlist listing both renditions. The export holds every media track
	/// wanted while the catalog declares no join interval, so the capture produces the media the
	/// interval is measured from, and the video, captured only while wanted too, follows.
	#[tokio::test(start_paused = true)]
	async fn an_hls_viewer_starts_an_on_demand_capture() {
		tokio::task::LocalSet::new()
			.run_until(async {
				let (capture, samples) = capture::test_source();
				let (origin, origin_driver) = moq_net::origin::Producer::new(Default::default());
				tokio::spawn(moq_net::clock::run(origin_driver));
				let publication = origin.route("live", moq_net::origin::RouteOptions::hidden()).unwrap();
				publication.announce().unwrap();
				let mut broadcast = publication.broadcast().clone();
				let catalog =
					moq_mux::catalog::Producer::new(&mut broadcast, moq_mux::catalog::Config::default()).unwrap();

				// Video captured only while wanted, its GOP declared as the encoder does.
				let net = broadcast
					.create_track("video", catalog.track_info(hang::catalog::PRIORITY.video))
					.unwrap();
				let mut config = hang::catalog::VideoConfig::new(hang::catalog::VideoCodec::VP8);
				config.coded_width = Some(320);
				config.coded_height = Some(240);
				let mut video = catalog
					.reserve()
					.with_interval(Duration::from_secs(2))
					.video(
						net,
						moq_mux::catalog::hang::Wire::legacy(moq_mux::container::Kind::Video),
						config,
					)
					.unwrap();
				let wanted = video.demand();

				// On demand, audio retains its PCM until wanted.
				let mut options = Capture::new(capture.consume());
				options.encode.track = Some("audio".into());
				assert!(options.on_demand, "on demand by default");
				let (_publication, driver) = publish_capture(broadcast.clone(), catalog.clone(), options).unwrap();
				let capture_task = tokio::task::spawn_local(capture.run());
				let encode_task = tokio::spawn(driver.run());

				let remote = origin
					.consume()
					.follow("live", None)
					.unwrap()
					.available()
					.await
					.unwrap()
					.unwrap();
				let source = moq_mux::Source::new(origin.consume(), remote);
				let (broadcaster, export) =
					moq_hls::export::Broadcaster::new(source, moq_hls::export::Config::default());
				tokio::spawn(export.run());

				// The capture runs on, writing video only while the export wants it.
				let listed = |kind, name| {
					broadcaster.rendition(kind, name).is_some_and(|rendition| {
						rendition.media_playlist(None).is_ok_and(|playlist| playlist.is_some())
					})
				};
				let mut frame = 0u64;
				while !(listed(moq_hls::export::Kind::Video, "video") && listed(moq_hls::export::Kind::Audio, "audio"))
				{
					assert!(frame < 1_000, "the viewer never got both renditions listed");
					samples
						.try_push(Ok(Samples::plain(vec![0.25; 1920], false, 0)))
						.unwrap();
					if frame.is_multiple_of(5) && wanted.wanted() {
						// A 2s GOP, opening with a keyframe once the capture starts.
						let keyframe = video.needs_keyframe() || frame.is_multiple_of(100);
						let payload: &[u8] = match keyframe {
							true => &[0x10, 0x00, 0x00, 0x9d, 0x01, 0x2a, 0x40, 0x01, 0xf0, 0x00],
							false => &[0x31, 0x00, 0x00],
						};
						video
							.write(
								moq_mux::container::Frame::new(
									catalog.timestamp(None).unwrap(),
									bytes::Bytes::copy_from_slice(payload),
								)
								.with_keyframe(keyframe),
							)
							.unwrap();
					}
					kio::clock::sleep(Duration::from_millis(20)).await;
					frame += 1;
				}
				assert!(
					catalog.snapshot().sync.interval.is_some(),
					"the capture declared its interval"
				);

				drop(broadcaster);
				encode_task.abort();
				capture_task.abort();
			})
			.await;
	}

	#[tokio::test(start_paused = true)]
	async fn one_capture_feeds_a_bus_and_encoder_and_losing_the_bus_does_not_stop_encoding() {
		tokio::task::LocalSet::new()
			.run_until(async {
				let Fixture {
					capture,
					samples,
					driver,
					broadcast,
					catalog: _catalog,
					epoch,
					..
				} = fixture(false);
				let mut observer = capture.consume();
				let (bus, mut bus_driver) = Bus::new(BusConfig::default()).unwrap();
				let strip = Strip::default();
				let program = bus.mix();
				program.route(&strip);
				let mut program = program.reader();
				let mut mix = |frames: usize| {
					bus_driver.advance(frames);
					match program.poll_read(&kio::Waiter::noop()) {
						Poll::Ready(Some(block)) => block.data,
						_ => panic!("the program mix is live"),
					}
				};
				let mut bus_run = Box::pin(bus.capture(capture.consume(), strip).unwrap().run());
				// Register the bus channel and park its reader before the first mix read.
				assert!(
					std::future::poll_fn(|cx| Poll::Ready(std::future::Future::poll(bus_run.as_mut(), cx)))
						.await
						.is_pending()
				);
				let mut bus_pcm = Vec::new();
				let mut expected = Vec::new();
				mix(960);
				let capture_task = tokio::task::spawn_local(capture.run());
				let encode_task = tokio::spawn(driver.run());
				let mut track = subscribe(&broadcast, Duration::ZERO).await;
				for (index, gap) in [false, true, false].into_iter().enumerate() {
					let captured = epoch.saturating_add(Duration::from_millis([100, 200, 220][index]));
					let value = (index + 1) as f32 / 8.0;
					let mut block = Samples::plain(vec![value; 1920], gap, 0);
					block.captured = captured;
					samples.try_push(Ok(block)).unwrap();
					let observed = observer.read().await.unwrap();
					assert_eq!(observed.captured, captured);
					assert_eq!(observed.gap, gap);
					assert!(
						std::future::poll_fn(|cx| Poll::Ready(std::future::Future::poll(bus_run.as_mut(), cx)))
							.await
							.is_pending()
					);
					let encoded = packet(&mut track).await;
					assert_eq!(
						encoded.timestamp.as_micros().unwrap(),
						captured.duration_since(epoch).as_micros()
					);
					assert_eq!(
						crate::Format::F32
							.as_interleaved_f32(&encoded.payload, 2)
							.unwrap()
							.as_ref(),
						&*observed.data
					);
					bus_pcm.extend_from_slice(&mix(960));
					expected.extend_from_slice(&observed.data);
				}
				// The bus primes 50 ms of silence, then fades in the first 3 ms
				// of stereo PCM. All subsequent samples play unchanged.
				bus_pcm.extend_from_slice(&mix(2400));
				assert!(bus_pcm[..4800].iter().all(|&sample| sample == 0.));
				let ramp = crate::ring::fade::length(48_000);
				for (i, frame) in expected.as_chunks_mut::<2>().0.iter_mut().take(ramp).enumerate() {
					let left = (ramp - i - 1) as f32 / ramp as f32;
					let gain = 1. - left * left * (3. - 2. * left);
					for sample in frame {
						*sample *= gain;
					}
				}
				assert_eq!(&bus_pcm[4800..], expected);
				drop(bus_run);
				let captured = epoch.saturating_add(Duration::from_millis(240));
				let mut block = Samples::plain(vec![0.625; 1920], false, 0);
				block.captured = captured;
				samples.try_push(Ok(block)).unwrap();
				observer.read().await.unwrap();
				assert_eq!(packet(&mut track).await.timestamp.as_micros().unwrap(), 240_000);
				encode_task.abort();
				assert!(encode_task.await.unwrap_err().is_cancelled());
				// The capture and independent observer remain live after the encoder goes away too.
				samples
					.try_push(Ok(Samples::plain(vec![0.75; 1920], false, 0)))
					.unwrap();
				assert_eq!(observer.read().await.unwrap().data[0], 0.75);
				capture_task.abort();
				assert!(capture_task.await.unwrap_err().is_cancelled());
				assert!(observer.read().await.is_err());
			})
			.await;
	}

	#[tokio::test(start_paused = true)]
	async fn source_failure_reaches_all_consumers_and_the_publication_status() {
		tokio::task::LocalSet::new()
			.run_until(async {
				let Fixture {
					capture,
					samples,
					publication,
					driver,
					broadcast: _,
					catalog: _catalog,
					..
				} = fixture(false);
				let mut observer = capture.consume();
				let (bus, _bus_driver) = Bus::new(BusConfig::default()).unwrap();
				let bus_task = tokio::spawn(bus.capture(capture.consume(), Strip::default()).unwrap().run());
				let capture_task = tokio::task::spawn_local(capture.run());
				let encode_task = tokio::spawn(driver.run());
				samples.try_push(Err(Error::Capture("device lost".into()))).unwrap();
				for result in [
					capture_task.await.unwrap(),
					encode_task.await.unwrap(),
					bus_task.await.unwrap(),
					observer.read().await.map(|_| ()),
				] {
					assert!(matches!(result, Err(Error::Capture(message)) if message == "device lost"));
				}
				assert!(
					matches!(publication.state().status(), Status::Failed(error) if matches!(error, Error::Capture(message) if message == "device lost"))
				);
				assert!(publication.is_finished());
			})
			.await;
	}

	#[tokio::test(start_paused = true)]
	async fn retained_history_is_encoded_on_demand_or_expires() {
		tokio::task::LocalSet::new()
			.run_until(async {
				for expire in [false, true] {
					let Fixture {
						capture,
						samples,
						mut publication,
						driver,
						broadcast,
						catalog: _catalog,
						epoch,
					} = fixture(true);
					let mut observer = capture.consume();
					let capture_task = tokio::task::spawn_local(capture.run());
					let encode_task = tokio::spawn(driver.run());
					status(&mut publication, |status| matches!(status, Status::Waiting)).await;
					let mut block = Samples::plain(vec![0.25; 1920], false, 0);
					block.captured = epoch.saturating_add(Duration::from_millis(100));
					samples.try_push(Ok(block)).unwrap();
					observer.read().await.unwrap();
					retained(&publication).await;
					if expire {
						// Past the track's 30 s max_age.
						tokio::time::advance(Duration::from_secs(31)).await;
					}
					let mut track = subscribe(&broadcast, Duration::from_secs(30)).await;
					if expire {
						// Only fresh capture, resuming after the discontinuity, reaches the subscriber.
						samples.try_push(Ok(Samples::plain(vec![0.5; 1920], true, 0))).unwrap();
						observer.read().await.unwrap();
						assert!(packet(&mut track).await.timestamp.as_micros().unwrap() > 30_000_000);
					} else {
						assert_eq!(packet(&mut track).await.timestamp.as_micros().unwrap(), 100_000);
						assert!(matches!(publication.state().status(), Status::Live));
					}
					encode_task.abort();
					assert!(encode_task.await.unwrap_err().is_cancelled());
					capture_task.abort();
					assert!(capture_task.await.unwrap_err().is_cancelled());
				}
			})
			.await;
	}

	/// A query, such as a relay's TRACK sent ahead of its SUBSCRIBE, states no reach, so it
	/// encodes nothing retained: the subscription that follows still gets that history, cut to
	/// its own budget, instead of the whole retention arriving ahead of the live edge.
	#[tokio::test(start_paused = true)]
	async fn a_query_keeps_retained_history_for_the_subscription_that_follows() {
		tokio::task::LocalSet::new()
			.run_until(async {
				let Fixture {
					capture,
					samples,
					mut publication,
					driver,
					broadcast,
					catalog: _catalog,
					epoch,
				} = fixture(true);
				let mut observer = capture.consume();
				let capture_task = tokio::task::spawn_local(capture.run());
				let encode_task = tokio::spawn(driver.run());
				status(&mut publication, |status| matches!(status, Status::Waiting)).await;
				let mut block = Samples::plain(vec![0.25; 1920], false, 0);
				block.captured = epoch.saturating_add(Duration::from_millis(100));
				samples.try_push(Ok(block)).unwrap();
				observer.read().await.unwrap();
				retained(&publication).await;

				let query = broadcast.track("audio").unwrap().info().into_inner();
				for _ in 0..32 {
					tokio::task::yield_now().await;
				}
				assert!(matches!(publication.state().status(), Status::Waiting));

				let mut track = subscribe(&broadcast, Duration::from_secs(30)).await;
				assert_eq!(packet(&mut track).await.timestamp.as_micros().unwrap(), 100_000);
				assert!(matches!(publication.state().status(), Status::Live));
				drop(query);
				encode_task.abort();
				assert!(encode_task.await.unwrap_err().is_cancelled());
				capture_task.abort();
				assert!(capture_task.await.unwrap_err().is_cancelled());
			})
			.await;
	}

	#[tokio::test(start_paused = true)]
	async fn a_failed_source_drops_the_track_discarding_retained_history() {
		tokio::task::LocalSet::new()
			.run_until(async {
				let Fixture {
					capture,
					samples,
					mut publication,
					driver,
					broadcast,
					catalog: _catalog,
					epoch,
				} = fixture(true);
				let mut observer = capture.consume();
				let capture_task = tokio::task::spawn_local(capture.run());
				let encode_task = tokio::spawn(driver.run());
				status(&mut publication, |status| matches!(status, Status::Waiting)).await;
				let mut block = Samples::plain(vec![0.25; 1920], false, 0);
				block.captured = epoch.saturating_add(Duration::from_millis(100));
				samples.try_push(Ok(block)).unwrap();
				observer.read().await.unwrap();
				retained(&publication).await;
				samples.try_push(Err(Error::Capture("device lost".into()))).unwrap();
				// The driver stops at once rather than waiting for a subscriber to want the history.
				let result = encode_task.await.unwrap();
				assert!(matches!(result, Err(Error::Capture(message)) if message == "device lost"));
				assert!(publication.is_finished());
				assert!(
					matches!(publication.state().status(), Status::Failed(error) if matches!(error, Error::Capture(message) if message == "device lost"))
				);
				// The dropped track leaves the broadcast, so a subscriber arriving after the failure
				// finds no retained history to subscribe to.
				assert!(broadcast.track("audio").is_err());
				assert!(capture_task.await.unwrap().is_err());
			})
			.await;
	}

	#[tokio::test(start_paused = true)]
	async fn dropping_an_unfinished_driver_drops_its_track() {
		let Fixture {
			driver,
			broadcast,
			mut publication,
			..
		} = fixture(false);
		let mut track = subscribe(&broadcast, Duration::ZERO).await;
		drop(driver);
		let error = track.read().await.unwrap_err();
		assert!(format!("{error:?}").contains("Dropped"), "{error:?}");
		let state = publication.changed().await.expect("the cancellation is observed");
		assert!(matches!(state.status(), Status::Cancelled));
		assert!(publication.changed().await.is_none());
		assert!(publication.is_finished());
	}

	/// Wait until the driver has read `buffers` capture buffers.
	async fn read_buffers(publication: &Publication, buffers: u64) {
		while publication.stats().buffers < buffers {
			assert!(!publication.is_finished(), "the driver exited first");
			tokio::task::yield_now().await;
		}
	}

	/// Read the track to its end, returning how many packets and payload bytes it carried.
	async fn drain(track: &mut Track<Wire>) -> (u64, u64) {
		let (mut frames, mut bytes) = (0, 0);
		while let Some(read) = track.read().await.expect("the track ends cleanly") {
			if let Read::Frame { frame, .. } = read {
				frames += 1;
				bytes += frame.payload.len() as u64;
			}
		}
		(frames, bytes)
	}

	/// Finishing mid-stream ends the track cleanly with everything encoded, counts exactly what it
	/// published, and leaves the shared capture feeding its other consumers. Finishing again, from
	/// a clone or after the driver exited, changes nothing.
	#[tokio::test(start_paused = true)]
	async fn finish_ends_the_track_cleanly_and_leaves_the_capture_running() {
		tokio::task::LocalSet::new()
			.run_until(async {
				let Fixture {
					capture,
					samples,
					mut publication,
					driver,
					broadcast,
					catalog: _catalog,
					epoch,
				} = fixture(false);
				let mut observer = capture.consume();
				let capture_task = tokio::task::spawn_local(capture.run());
				let encode_task = tokio::spawn(driver.run());
				let mut track = subscribe(&broadcast, MAX).await;
				let ms = Duration::from_millis;

				push(&samples, &mut observer, epoch, ms(100), 0.25).await;
				push(&samples, &mut observer, epoch, ms(120), 0.5).await;
				read_buffers(&publication, 2).await;
				let clone = publication.clone();
				clone.finish();
				clone.finish();

				assert!(encode_task.await.unwrap().is_ok());
				status(&mut publication, |status| matches!(status, Status::Ended)).await;
				let (frames, bytes) = drain(&mut track).await;
				assert!(frames > 0, "the buffers were published");
				let stats = publication.stats();
				assert_eq!((stats.buffers, stats.frames, stats.bytes), (2, frames, bytes));
				assert_eq!(stats.dropped_samples, 0);
				assert!(stats.last_write.is_some());

				// The capture keeps feeding its other consumers.
				push(&samples, &mut observer, epoch, ms(140), 0.75).await;
				assert!(!capture_task.is_finished());

				publication.finish();
				assert!(matches!(publication.state().status(), Status::Ended));
				assert_eq!(publication.stats(), stats);
				capture_task.abort();
				assert!(capture_task.await.unwrap_err().is_cancelled());
			})
			.await;
	}

	/// A finish before the driver reads anything ends the track empty and cleanly.
	#[tokio::test(start_paused = true)]
	async fn finish_before_the_first_buffer_ends_the_track_empty() {
		let Fixture {
			mut publication,
			driver,
			broadcast,
			..
		} = fixture(false);
		let mut track = subscribe(&broadcast, MAX).await;
		publication.finish();
		assert!(driver.run().await.is_ok());
		status(&mut publication, |status| matches!(status, Status::Ended)).await;
		assert_eq!(drain(&mut track).await, (0, 0));
		assert_eq!(publication.stats(), Stats::default());
		assert!(publication.is_finished());
	}

	/// A finish while nobody subscribes to an on-demand capture still encodes the retained
	/// history before ending the track.
	#[tokio::test(start_paused = true)]
	async fn finish_publishes_the_retained_history() {
		tokio::task::LocalSet::new()
			.run_until(async {
				let Fixture {
					capture,
					samples,
					mut publication,
					driver,
					broadcast: _broadcast,
					catalog: _catalog,
					epoch,
				} = fixture(true);
				let mut observer = capture.consume();
				let capture_task = tokio::task::spawn_local(capture.run());
				let encode_task = tokio::spawn(driver.run());
				status(&mut publication, |status| matches!(status, Status::Waiting)).await;
				push(&samples, &mut observer, epoch, Duration::from_millis(100), 0.25).await;
				read_buffers(&publication, 1).await;
				assert_eq!(publication.stats().frames, 0, "retained, not encoded");

				publication.finish();
				assert!(encode_task.await.unwrap().is_ok());
				status(&mut publication, |status| matches!(status, Status::Ended)).await;
				let stats = publication.stats();
				assert!(stats.frames > 0, "the retained buffer was encoded on finish");
				assert!(stats.last_write.is_some(), "replayed packets are recorded too");
				capture_task.abort();
				assert!(capture_task.await.unwrap_err().is_cancelled());
			})
			.await;
	}

	/// Stats count every buffer read and every loss, whether the capture reported it or a gap
	/// discarded the partial frame. Packets are counted as they are written, a partial buffer
	/// leaves them and the latency alone, a mute's flush counts its tail at once, and nothing
	/// advances them while muted.
	#[tokio::test(start_paused = true)]
	async fn stats_count_buffers_losses_and_only_written_packets() {
		tokio::task::LocalSet::new()
			.run_until(async {
				let Fixture {
					capture,
					samples,
					publication,
					driver,
					broadcast,
					catalog: _catalog,
					epoch,
				} = fixture(false);
				let mut observer = capture.consume();
				let capture_task = tokio::task::spawn_local(capture.run());
				let encode_task = tokio::spawn(driver.run());
				let mut track = subscribe(&broadcast, MAX).await;
				let ms = Duration::from_millis;
				let half = |at: Duration, gap: bool| {
					let mut block = Samples::plain(vec![0.5; 960], gap, 0);
					block.captured = epoch.saturating_add(at);
					block
				};
				assert_eq!(publication.stats(), Stats::default());

				push(&samples, &mut observer, epoch, ms(100), 0.25).await;
				let packet = next_frame(&mut track).await.1;
				read_buffers(&publication, 1).await;
				let live = publication.stats();
				assert_eq!((live.frames, live.bytes), (1, packet.payload.len() as u64));
				let written = live.last_write.clone().unwrap();
				assert_eq!(
					(written.timestamp, written.wall),
					(packet.timestamp, kio::clock::wall())
				);

				// Half a codec frame encodes nothing, so neither the counts nor the last write move.
				tokio::time::advance(ms(5)).await;
				samples.try_push(Ok(half(ms(120), false))).unwrap();
				observer.read().await.unwrap();
				read_buffers(&publication, 2).await;
				let partial = publication.stats();
				assert_eq!(
					(
						partial.frames,
						partial.bytes,
						&partial.last_write,
						partial.dropped_samples
					),
					(live.frames, live.bytes, &live.last_write, 0)
				);

				// A gap the capture reports no count for still loses the partial frame it cuts off.
				samples.try_push(Ok(half(ms(300), true))).unwrap();
				observer.read().await.unwrap();
				read_buffers(&publication, 3).await;
				let gapped = publication.stats();
				assert_eq!(gapped.dropped_samples, 960);
				assert_eq!(gapped.frames, live.frames);

				// A mute flushes the partial frame held since, counted before any further buffer.
				publication.set_muted(true);
				while publication.stats().frames == gapped.frames {
					assert!(!publication.is_finished(), "the driver exited first");
					tokio::task::yield_now().await;
				}
				let flushed = publication.stats();
				assert_ne!(
					flushed.last_write, partial.last_write,
					"the flushed tail is the last write"
				);
				assert_eq!(
					(flushed.buffers, flushed.dropped_samples),
					(3, 960),
					"the flush lost nothing"
				);

				push(&samples, &mut observer, epoch, ms(320), 0.5).await;
				read_buffers(&publication, 4).await;
				let muted = publication.stats();
				assert_eq!((muted.frames, muted.bytes), (flushed.frames, flushed.bytes));

				// A known capture loss counts in full.
				unmute(&publication, epoch, ms(2_000)).await;
				let mut block = Samples::plain(vec![0.75; 1920], true, 96_000);
				block.captured = epoch.saturating_add(ms(2_000));
				samples.try_push(Ok(block)).unwrap();
				observer.read().await.unwrap();
				next_frame(&mut track).await;
				read_buffers(&publication, 5).await;
				let resumed = publication.stats();
				assert_eq!(resumed.dropped_samples, muted.dropped_samples + 96_000);
				assert!(resumed.frames > muted.frames && resumed.bytes > muted.bytes);

				encode_task.abort();
				assert!(encode_task.await.unwrap_err().is_cancelled());
				capture_task.abort();
				assert!(capture_task.await.unwrap_err().is_cancelled());
			})
			.await;
	}

	/// A gap after less than a codec frame of resampled input loses all of it, including what the
	/// resampler's filter still held.
	#[tokio::test(start_paused = true)]
	async fn a_gap_counts_resampled_input_the_filter_held() {
		tokio::task::LocalSet::new()
			.run_until(async {
				let Fixture {
					capture,
					samples,
					publication,
					driver,
					broadcast: _broadcast,
					catalog: _catalog,
					epoch,
				} = fixture_rate(false, Codec::Pcm, 44_100);
				let mut observer = capture.consume();
				let capture_task = tokio::task::spawn_local(capture.run());
				let encode_task = tokio::spawn(driver.run());
				for (at, gap) in [(100, false), (300, true)] {
					let mut block = Samples::plain(vec![0.5; 882], gap, 0);
					block.captured = epoch.saturating_add(Duration::from_millis(at));
					samples.try_push(Ok(block)).unwrap();
					observer.read().await.unwrap();
				}
				read_buffers(&publication, 2).await;
				let stats = publication.stats();
				assert_eq!((stats.frames, stats.dropped_samples), (0, 882), "{stats:?}");

				encode_task.abort();
				assert!(encode_task.await.unwrap_err().is_cancelled());
				capture_task.abort();
				assert!(capture_task.await.unwrap_err().is_cancelled());
			})
			.await;
	}

	/// A mute ends the published audio without ending the track: the subscriber stays, reads an
	/// end, and the audio after the unmute is the next captured buffer at its capture instant.
	/// Nothing captured while muted is published, yet the level goes on measuring it.
	#[tokio::test(start_paused = true)]
	async fn a_mute_ends_the_audio_and_an_unmute_resumes_at_the_capture_instant() {
		tokio::task::LocalSet::new()
			.run_until(async {
				let Fixture {
					capture,
					samples,
					publication,
					driver,
					broadcast,
					catalog: _catalog,
					epoch,
				} = fixture(false);
				let mut observer = capture.consume();
				let capture_task = tokio::task::spawn_local(capture.run());
				let encode_task = tokio::spawn(driver.run());
				let mut track = subscribe(&broadcast, MAX).await;
				let ms = Duration::from_millis;

				push(&samples, &mut observer, epoch, ms(100), 0.25).await;
				let (ends, frame) = next_frame(&mut track).await;
				assert_eq!((ends, frame.timestamp.as_micros().unwrap()), (0, 100_000));

				publication.set_muted(true);
				assert!(publication.muted());
				for at in [120, 140, 160] {
					push(&samples, &mut observer, epoch, ms(at), 0.5).await;
				}
				// The meter shows the muted input.
				measured(&publication, 0.5).await;
				assert!(matches!(publication.state().status(), Status::Live));

				unmute(&publication, epoch, ms(2_000)).await;
				push(&samples, &mut observer, epoch, ms(2_000), 0.75).await;
				let (ends, frame) = next_frame(&mut track).await;
				assert_eq!(ends, 1, "the mute declared one end");
				assert_eq!(frame.timestamp.as_micros().unwrap(), 2_000_000);
				assert!(values(&frame).iter().all(|value| *value == 0.75));

				encode_task.abort();
				assert!(encode_task.await.unwrap_err().is_cancelled());
				capture_task.abort();
				assert!(capture_task.await.unwrap_err().is_cancelled());
			})
			.await;
	}

	/// Audio captured while muted is never published, even when the capture hands it over only
	/// after the unmute: the driver sees the unmute first, then reads the muted buffers.
	#[tokio::test(start_paused = true)]
	async fn audio_captured_while_muted_and_read_after_the_unmute_is_not_published() {
		tokio::task::LocalSet::new()
			.run_until(async {
				let Fixture {
					capture,
					samples,
					publication,
					driver,
					broadcast,
					catalog: _catalog,
					epoch,
				} = fixture(false);
				let mut observer = capture.consume();
				let capture_task = tokio::task::spawn_local(capture.run());
				let encode_task = tokio::spawn(driver.run());
				let mut track = subscribe(&broadcast, MAX).await;
				let ms = Duration::from_millis;

				push(&samples, &mut observer, epoch, ms(100), 0.25).await;
				next_frame(&mut track).await;
				publication.set_muted(true);
				push(&samples, &mut observer, epoch, ms(120), 0.5).await;
				measured(&publication, 0.5).await;

				// Nothing runs between these until the observer reads: the muted blocks reach the
				// driver only after the unmute.
				tokio::time::advance(ms(1_000)).await;
				let block = |at, value| {
					let mut block = Samples::plain(vec![value; 1920], false, 0);
					block.captured = epoch.saturating_add(at);
					Ok(block)
				};
				for at in [140, 160] {
					samples.try_push(block(ms(at), 0.625)).unwrap();
				}
				publication.set_muted(false);
				let resumed = Instant::now().saturating_duration_since(epoch);
				samples.try_push(block(resumed, 0.75)).unwrap();
				for _ in 0..3 {
					observer.read().await.unwrap();
				}

				let (ends, frame) = next_frame(&mut track).await;
				assert!(
					values(&frame).iter().all(|value| *value == 0.75),
					"muted audio was published"
				);
				assert_eq!((ends, frame.timestamp.as_micros().unwrap()), (1, resumed.as_micros()));

				encode_task.abort();
				assert!(encode_task.await.unwrap_err().is_cancelled());
				capture_task.abort();
				assert!(capture_task.await.unwrap_err().is_cancelled());
			})
			.await;
	}

	/// A source without host capture times, such as system audio, stamps each buffer as it hands
	/// it over: one queued while muted and read after the unmute is still not published.
	#[tokio::test(start_paused = true)]
	async fn untimestamped_audio_queued_while_muted_is_not_published() {
		tokio::task::LocalSet::new()
			.run_until(async {
				let Fixture {
					capture,
					samples,
					publication,
					driver,
					broadcast,
					catalog: _catalog,
					epoch,
				} = fixture(false);
				let mut observer = capture.consume();
				let capture_task = tokio::task::spawn_local(capture.run());
				let encode_task = tokio::spawn(driver.run());
				let mut track = subscribe(&broadcast, MAX).await;
				let ms = Duration::from_millis;
				let block = |value| Ok(Samples::plain(vec![value; 1920], false, 0));

				push(&samples, &mut observer, epoch, ms(100), 0.25).await;
				next_frame(&mut track).await;
				publication.set_muted(true);
				// Handed over while muted, but still queued when the unmute lands.
				let held = [block(0.5), block(0.5)];
				tokio::time::advance(ms(1_000)).await;
				for block in held {
					samples.try_push(block).unwrap();
				}
				publication.set_muted(false);
				let resumed = Instant::now().saturating_duration_since(epoch);
				samples.try_push(block(0.75)).unwrap();
				for _ in 0..3 {
					observer.read().await.unwrap();
				}

				let (ends, frame) = next_frame(&mut track).await;
				assert!(
					values(&frame).iter().all(|value| *value == 0.75),
					"muted audio was published"
				);
				assert_eq!((ends, frame.timestamp.as_micros().unwrap()), (1, resumed.as_micros()));

				encode_task.abort();
				assert!(encode_task.await.unwrap_err().is_cancelled());
				capture_task.abort();
				assert!(capture_task.await.unwrap_err().is_cancelled());
			})
			.await;
	}

	/// Audio the capture lost while muted falls inside the end the mute declared, so it is not
	/// counted as skipped packets when the loss reaches the driver only after the unmute.
	#[tokio::test(start_paused = true)]
	async fn a_loss_while_muted_is_not_reported_as_skipped() {
		tokio::task::LocalSet::new()
			.run_until(async {
				let Fixture {
					capture,
					samples,
					publication,
					driver,
					broadcast,
					catalog,
					epoch,
				} = fixture(false);
				let mut observer = capture.consume();
				let capture_task = tokio::task::spawn_local(capture.run());
				let encode_task = tokio::spawn(driver.run());
				let mut track = subscribe(&broadcast, MAX).await;
				let ms = Duration::from_millis;

				push(&samples, &mut observer, epoch, ms(100), 0.25).await;
				next_frame(&mut track).await;
				publication.set_muted(true);
				push(&samples, &mut observer, epoch, ms(120), 0.5).await;
				measured(&publication, 0.5).await;
				unmute(&publication, epoch, ms(2_000)).await;
				// A second of audio lost during the mute, reported on the first buffer after it.
				let mut block = Samples::plain(vec![0.75; 1920], true, 96_000);
				block.captured = epoch.saturating_add(ms(2_000));
				samples.try_push(Ok(block)).unwrap();
				observer.read().await.unwrap();

				let (ends, frame) = next_frame(&mut track).await;
				assert_eq!((ends, frame.timestamp.as_micros().unwrap()), (1, 2_000_000));
				assert_eq!(catalog.stats()["audio"].skipped, 0);

				encode_task.abort();
				assert!(encode_task.await.unwrap_err().is_cancelled());
				capture_task.abort();
				assert!(capture_task.await.unwrap_err().is_cancelled());
			})
			.await;
	}

	/// A mute set before the driver runs publishes nothing, so the first audio is the first buffer
	/// captured after the unmute, with no end ahead of it. Clones share the mute, and a mute with
	/// no audio since the last one declares no second end.
	#[tokio::test(start_paused = true)]
	async fn a_mute_is_shared_by_clones_and_declares_each_end_once() {
		tokio::task::LocalSet::new()
			.run_until(async {
				let Fixture {
					capture,
					samples,
					publication,
					driver,
					broadcast,
					catalog: _catalog,
					epoch,
				} = fixture(false);
				publication.set_muted(true);
				let other = publication.clone();
				assert!(other.muted());
				let mut observer = capture.consume();
				let capture_task = tokio::task::spawn_local(capture.run());
				let encode_task = tokio::spawn(driver.run());
				let mut track = subscribe(&broadcast, MAX).await;
				let ms = Duration::from_millis;

				push(&samples, &mut observer, epoch, ms(100), 0.5).await;
				measured(&publication, 0.5).await;
				unmute(&other, epoch, ms(2_000)).await;
				assert!(!publication.muted());
				push(&samples, &mut observer, epoch, ms(2_000), 0.25).await;
				let (ends, frame) = next_frame(&mut track).await;
				assert_eq!((ends, frame.timestamp.as_micros().unwrap()), (0, 2_000_000));

				publication.set_muted(true);
				push(&samples, &mut observer, epoch, ms(2_000), 0.5).await;
				measured(&publication, 0.5).await;
				unmute(&publication, epoch, ms(3_000)).await;
				publication.set_muted(true);
				push(&samples, &mut observer, epoch, ms(3_000), 0.625).await;
				measured(&publication, 0.625).await;
				unmute(&publication, epoch, ms(4_000)).await;
				push(&samples, &mut observer, epoch, ms(4_000), 0.75).await;
				let (ends, frame) = next_frame(&mut track).await;
				assert_eq!((ends, frame.timestamp.as_micros().unwrap()), (1, 4_000_000));

				encode_task.abort();
				assert!(encode_task.await.unwrap_err().is_cancelled());
				capture_task.abort();
				assert!(capture_task.await.unwrap_err().is_cancelled());
			})
			.await;
	}

	/// A mute while the audio waits for a subscriber ends the retained audio where the mute
	/// landed: a later subscriber replays it, reads the end, then gets the audio after the unmute.
	/// Nothing captured while muted is retained.
	#[tokio::test(start_paused = true)]
	async fn a_mute_ends_the_retained_audio_where_it_landed() {
		tokio::task::LocalSet::new()
			.run_until(async {
				let Fixture {
					capture,
					samples,
					mut publication,
					driver,
					broadcast,
					catalog: _catalog,
					epoch,
				} = fixture(true);
				let mut observer = capture.consume();
				let capture_task = tokio::task::spawn_local(capture.run());
				let encode_task = tokio::spawn(driver.run());
				status(&mut publication, |status| matches!(status, Status::Waiting)).await;
				let ms = Duration::from_millis;

				push(&samples, &mut observer, epoch, ms(100), 0.25).await;
				measured(&publication, 0.25).await;
				publication.set_muted(true);
				push(&samples, &mut observer, epoch, ms(120), 0.5).await;
				measured(&publication, 0.5).await;
				unmute(&publication, epoch, ms(2_000)).await;
				push(&samples, &mut observer, epoch, ms(2_000), 0.75).await;
				measured(&publication, 0.75).await;

				let mut track = subscribe(&broadcast, MAX).await;
				let (ends, frame) = next_frame(&mut track).await;
				assert_eq!((ends, frame.timestamp.as_micros().unwrap()), (0, 100_000));
				// The end follows the retained audio's group, bounded where its packet ends.
				let end = loop {
					if let Some(Read::End { end, .. }) = track.read().await.unwrap() {
						break end.as_micros().unwrap();
					}
				};
				assert_eq!(end, 120_000);
				let (ends, frame) = next_frame(&mut track).await;
				assert_eq!((ends, frame.timestamp.as_micros().unwrap()), (0, 2_000_000));
				assert!(values(&frame).iter().all(|value| *value == 0.75));

				encode_task.abort();
				assert!(encode_task.await.unwrap_err().is_cancelled());
				capture_task.abort();
				assert!(capture_task.await.unwrap_err().is_cancelled());
			})
			.await;
	}

	/// A player decodes a mute as a declared end, which it fills with comfort noise, rather than
	/// as a loss: no audio from the muted span, and the audio after the unmute on the capture clock.
	#[tokio::test(start_paused = true)]
	async fn a_player_decodes_a_mute_as_an_end() {
		tokio::task::LocalSet::new()
			.run_until(async {
				let Fixture {
					capture,
					samples,
					publication,
					driver,
					broadcast,
					catalog,
					epoch,
				} = fixture_codec(false, Codec::Opus);
				let config = catalog.snapshot().audio.renditions.get("audio").unwrap().clone();
				let options = crate::decode::Options {
					delay: crate::decode::Delay::default().with_max(Duration::from_secs(60)),
					..crate::decode::Options::new()
				};
				let mut player = crate::decode::Consumer::new(&broadcast, &config, "audio", options)
					.await
					.unwrap();
				let mut observer = capture.consume();
				let capture_task = tokio::task::spawn_local(capture.run());
				let encode_task = tokio::spawn(driver.run());
				// Read alongside the player, to know each packet is out before muting.
				let mut track = subscribe(&broadcast, MAX).await;
				let ms = Duration::from_millis;

				for index in 0..5 {
					push(&samples, &mut observer, epoch, ms(100 + index * 20), 0.25).await;
					next_frame(&mut track).await;
				}
				publication.set_muted(true);
				for index in 0..5 {
					push(&samples, &mut observer, epoch, ms(200 + index * 20), 0.5).await;
				}
				measured(&publication, 0.5).await;
				unmute(&publication, epoch, ms(2_000)).await;
				for index in 0..5 {
					push(&samples, &mut observer, epoch, ms(2_000 + index * 20), 0.25).await;
				}
				// The mute publishes the codec's lookahead as a tail bounded by its own end, then marks
				// the break.
				let (ends, frame) = next_frame(&mut track).await;
				assert_eq!((ends, frame.timestamp.as_micros().unwrap()), (1, 200_000));
				let (ends, frame) = next_frame(&mut track).await;
				assert_eq!((ends, frame.timestamp.as_micros().unwrap()), (1, 2_000_000));

				// Everything captured before the mute is heard, its tail included, and nothing during it.
				let (mut before, mut heard, mut ends) = (Vec::new(), 0, 0);
				let resumed = loop {
					match player.read().await.unwrap().expect("the track goes on") {
						crate::decode::Read::Frame(frame) => {
							let at = frame.timestamp.as_micros().unwrap();
							if at >= 2_000_000 {
								break at;
							}
							before.push(at);
							heard += crate::Format::F32.as_interleaved_f32(&frame.data, 2).unwrap().len() / 2;
						}
						crate::decode::Read::End { .. } => ends += 1,
						crate::decode::Read::Gap { .. } => panic!("a mute read as loss"),
					}
				};
				// The tail's own end, then the mute's.
				assert_eq!(ends, 2);
				assert!(before.iter().all(|at| *at < 200_000), "{before:?}");
				assert_eq!(heard, player.sample_rate() as usize / 10);
				assert_eq!(resumed, 2_000_000);

				encode_task.abort();
				assert!(encode_task.await.unwrap_err().is_cancelled());
				capture_task.abort();
				assert!(capture_task.await.unwrap_err().is_cancelled());
			})
			.await;
	}

	/// The mute on a real microphone: the track reads an end soon after the mute, carries none of
	/// the muted audio (only the audio it held before the mute, flushed), and resumes after the
	/// unmute. Real time, since the device captures on its own clock.
	#[tokio::test]
	#[ignore = "needs an input device; run by just rs audio-devices"]
	async fn mutes_a_real_microphone() {
		tokio::task::LocalSet::new()
			.run_until(async {
				let capture = capture::Producer::open(capture::Config::default())
					.await
					.expect("an input device");
				let mut broadcast = moq_net::broadcast::Info::new().produce();
				let consumer = broadcast.consume();
				let catalog =
					moq_mux::catalog::Producer::new(&mut broadcast, moq_mux::catalog::Config::default()).unwrap();
				let clock = catalog.clock();
				let mut options = Capture::new(capture.consume());
				options.encode.track = Some("audio".into());
				options.on_demand = false;
				let (publication, driver) = publish_capture(broadcast, catalog.clone(), options).unwrap();
				let capture_task = tokio::task::spawn_local(capture.run());
				let encode_task = tokio::spawn(driver.run());
				let mut track = subscribe(&consumer, MAX).await;
				let within = Duration::from_secs(5);
				let now = || clock.now().as_micros().unwrap();

				kio::clock::timeout(within, next_frame(&mut track))
					.await
					.expect("audio before the mute");
				publication.set_muted(true);
				let muted = now();
				// The mute flushes the codec's lookahead as a tail, then marks the break with an end; the
				// exact markers are pinned by `a_player_decodes_a_mute_as_an_end`. Read until the track
				// goes quiet: nothing captured from the mute on is published, and the end comes promptly.
				let slack = 100_000;
				let quiet = async {
					let mut ended = false;
					while let Ok(read) = kio::clock::timeout(Duration::from_millis(500), track.read()).await {
						match read.unwrap() {
							Some(Read::End { end, .. }) => {
								assert!(end.as_micros().unwrap() <= muted + slack, "the end lagged the mute");
								ended = true;
							}
							Some(Read::Frame { frame, .. }) => {
								let at = frame.timestamp.as_micros().unwrap();
								assert!(
									at <= muted + slack,
									"muted audio was published: {at} us, muted at {muted} us"
								);
							}
							Some(_) => {}
							None => panic!("the track ended"),
						}
					}
					assert!(ended, "no end after the mute");
				};
				kio::clock::timeout(within, quiet).await.expect("the track to go quiet");

				// Read first, so a buffer captured from the unmute on stamps at or after it.
				let unmuted = now();
				publication.set_muted(false);
				let (ends, frame) = kio::clock::timeout(within, next_frame(&mut track))
					.await
					.expect("audio after the unmute");
				let at = frame.timestamp.as_micros().unwrap();
				assert_eq!(ends, 0);
				assert!(
					at >= unmuted,
					"muted audio was published: {at} us, unmuted at {unmuted} us"
				);
				assert!(at < unmuted + 1_000_000, "{at} us, unmuted at {unmuted} us");

				encode_task.abort();
				capture_task.abort();
			})
			.await;
	}

	/// A gap resumes on the shared capture clock, unless the block before it ran past that: a
	/// timeline only moves forward, so it then resumes where that block's packet ends, just past the
	/// gap's marker.
	#[tokio::test(start_paused = true)]
	async fn opus_uses_the_shared_capture_clock_including_gaps_and_clamping() {
		tokio::task::LocalSet::new()
			.run_until(async {
				for placement in [0, 1, 2, 3] {
					let Fixture {
						capture,
						samples,
						driver,
						broadcast,
						catalog: _catalog,
						epoch,
						..
					} = fixture_codec(false, Codec::Opus);
					let mut observer = capture.consume();
					let capture_task = tokio::task::spawn_local(capture.run());
					let encode_task = tokio::spawn(driver.run());
					let mut track = subscribe(&broadcast, Duration::ZERO).await;
					let now = Instant::now();
					let (captured, expected) = match placement {
						0 => (now.saturating_sub(Duration::from_millis(40)), 960_000),
						1 => (epoch.saturating_sub(Duration::from_millis(10)), 0),
						2 => (now.saturating_add(Duration::from_secs(1)), 1_000_000),
						_ => (now, 1_000_000),
					};
					let mut block = Samples::plain(vec![0.25; 1920], false, 0);
					block.captured = captured;
					samples.try_push(Ok(block)).unwrap();
					let observed = observer.read().await.unwrap();
					assert_eq!(observed.captured, captured);
					assert_eq!(packet(&mut track).await.timestamp.as_micros().unwrap(), expected);
					let mut block = Samples::plain(vec![0.5; 1920], true, 0);
					block.captured = now;
					samples.try_push(Ok(block)).unwrap();
					assert!(observer.read().await.unwrap().gap);
					let next = packet(&mut track).await;
					// The first block is one 20 ms packet, too short to fill its group, so the gap's
					// marker starts a microsecond before the packet ends and a resume clamps to the end.
					let resumed = (expected + 20_000).max(1_000_000);
					assert_eq!(next.timestamp.as_micros().unwrap(), resumed);
					encode_task.abort();
					assert!(encode_task.await.unwrap_err().is_cancelled());
					capture_task.abort();
					assert!(capture_task.await.unwrap_err().is_cancelled());
				}
			})
			.await;
	}
}
