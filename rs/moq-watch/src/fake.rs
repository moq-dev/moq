//! A deviceless [`Output`] for tests: it records what the speaker would have
//! played and when, on the ambient clock, so a paused runtime measures playback
//! without waiting on it.

use std::sync::{Arc, Mutex};
use std::time::Duration;

use kio::clock::Instant;

use moq_audio::Error;
use moq_audio::playout::{Sink, Stream};

use crate::output::{Event, Output};

pub(crate) use crate::player::fakes::Passthrough;

/// One write, as the speaker plays it.
#[derive(Clone, Copy, Debug)]
pub(crate) struct Played {
	/// Which sink it went through, in the order they were opened.
	pub sink: usize,
	/// Its first sample, which tells a test's renditions apart.
	pub sample: f32,
	/// When it starts sounding.
	pub from: Instant,
	/// When it stops sounding, which is earlier than its length if the sink was
	/// dropped first.
	pub to: Instant,
}

/// The window and speaker in one, recording instead of presenting.
#[derive(Clone, Default)]
pub(crate) struct Recorder {
	state: Arc<Mutex<State>>,
}

#[derive(Default)]
struct State {
	played: Vec<Played>,
	latencies: Vec<Duration>,
	speakers: usize,
	sinks: usize,
	events: Vec<Event>,
}

impl Recorder {
	/// How many times playback opened the speaker.
	pub fn speakers(&self) -> usize {
		self.state.lock().unwrap().speakers
	}

	/// Present the newest due frame, just as the window does on a redraw.
	pub fn present(&self, media: &crate::media::Media<Self>) -> Option<moq_net::Timestamp> {
		self.present_at(media, kio::clock::now())
	}

	/// Present the newest frame due by `now`, independent of the ambient clock.
	pub fn present_at(&self, media: &crate::media::Media<Self>, now: Instant) -> Option<moq_net::Timestamp> {
		let mut video = media.video.lock();
		let presentation = media.presentation.consume();
		let mut shown = None;
		if let Some(index) = presentation.present_video(video.pictures.iter().map(|frame| frame.timestamp()), now) {
			for _ in 0..=index {
				shown = video.pictures.pop_front().map(|frame| frame.timestamp());
			}
		}
		if shown.is_some() {
			video.wake();
		}
		shown
	}

	/// Everything the speaker played, in write order.
	pub fn played(&self) -> Vec<Played> {
		self.state.lock().unwrap().played.clone()
	}

	pub fn latencies(&self) -> Vec<Duration> {
		self.state.lock().unwrap().latencies.clone()
	}

	/// Take the events the window has been sent so far.
	pub fn events(&self) -> Vec<Event> {
		std::mem::take(&mut self.state.lock().unwrap().events)
	}
}

impl Output for Recorder {
	type Speaker = Self;
	type Decoder = Passthrough;

	async fn speaker(&self) -> anyhow::Result<Self> {
		self.state.lock().unwrap().speakers += 1;
		Ok(self.clone())
	}

	fn send(&self, event: Event) {
		self.state.lock().unwrap().events.push(event);
	}

	async fn decoder(&self, _: &hang::catalog::VideoConfig) -> anyhow::Result<Passthrough> {
		Ok(Passthrough::default())
	}
}

impl moq_audio::playout::Output for Recorder {
	type Sink = FakeSink;

	fn sink(&mut self, input: Stream) -> Result<FakeSink, Error> {
		let id = {
			let mut state = self.state.lock().unwrap();
			state.sinks += 1;
			state.latencies.push(input.latency);
			state.sinks - 1
		};
		Ok(FakeSink {
			state: self.state.clone(),
			id,
			stride: input.layout.channels() as usize * size_of::<f32>(),
			sample_rate: input.sample_rate,
			latency: input.latency,
			opened: input.latency,
			capacity: input.latency + RING_HEADROOM,
			refill: false,
			declared: false,
			resuming: false,
			prime: Some(input.latency),
			pending: Vec::new(),
			queued: Duration::ZERO,
			// A real sink's ring starts out holding its latency in silence, which is
			// why the first sample written sounds that much later.
			end: Instant::now().saturating_add(input.latency),
			underruns: 0,
		})
	}
}

/// What `moq_audio::playback::Sink` reports as its room past the latency it opened on.
const SINK_ROOM: Duration = Duration::from_secs(2);

/// The real ring's room past the latency it opens on, and the processing window
/// a latency must leave free of it (`moq_audio::playback::Sink::set_latency`).
const RING_HEADROOM: Duration = Duration::from_secs(3);
const RING_WINDOW: Duration = Duration::from_millis(30);

/// What an underrun waits for before playing again: the real ring's 30 ms
/// stretch window and a 10 ms device period.
const CUSHION: Duration = Duration::from_millis(40);

/// A speaker draining in real time from the moment the sink opens.
pub(crate) struct FakeSink {
	state: Arc<Mutex<State>>,
	id: usize,
	stride: usize,
	sample_rate: u32,
	latency: Duration,
	/// The latency it opened on.
	opened: Duration,
	/// How much the real ring holds, past which a latency fails and a write drops as there.
	capacity: Duration,
	refill: bool,
	/// Running dry is a declared silence rather than an underrun.
	declared: bool,
	/// The next write starts the next utterance one latency out.
	resuming: bool,
	prime: Option<Duration>,
	pending: Vec<(f32, Duration)>,
	queued: Duration,
	/// When everything written so far has played.
	end: Instant,
	/// What [`Sink::underruns`] reports, which a test sets.
	pub(crate) underruns: u64,
}

impl Sink for FakeSink {
	fn set_latency(&mut self, latency: Duration) -> Result<(), Error> {
		if latency + RING_WINDOW >= self.capacity {
			return Err(Error::Unsupported("past the ring's capacity".into()));
		}
		self.latency = latency;
		Ok(())
	}

	/// Playing onto the clock is the real ring's stretch, which this fake leaves out.
	fn due(&mut self, _at: Instant) -> Result<(), Error> {
		Ok(())
	}

	async fn finish(mut self) {
		// A finite short tail drains even when it cannot refill the target.
		if self.prime.take().is_some() {
			self.end = Instant::now();
		}
		if self.refill {
			self.release();
		}
		kio::clock::sleep_until(self.end).await;
	}

	fn write(&mut self, samples: &[u8]) -> Result<usize, Error> {
		assert!(samples.len().is_multiple_of(self.stride), "misaligned write");
		let now = Instant::now();
		// DSP and clock drift are tested in moq-audio's real ring. This fake
		// models its emergency recovery: no synthetic padding, and no PCM
		// heard until fresh writes refill one stretch window and a device
		// period after a genuine gap.
		if let Some(prime) = self.prime.take() {
			self.end = now.saturating_add(prime);
			// The opening silence already holds the first utterance one latency out.
			if std::mem::take(&mut self.resuming) {
				self.declared = false;
			}
		} else if std::mem::take(&mut self.resuming) {
			// Comfort noise tops the queue up to the latency ahead of the utterance.
			if self.refill {
				self.release();
			}
			self.declared = false;
			let ahead = self.end.saturating_duration_since(now);
			self.end = self.end.max(now).saturating_add(self.latency.saturating_sub(ahead));
		} else if self.end < now {
			// Comfort noise filled a declared silence, so this plays as it lands.
			if self.declared {
				self.end = now;
			} else {
				self.refill = true;
			}
		}

		let frames = (samples.len() / self.stride) as u64;
		let duration = Duration::from_nanos(frames * 1_000_000_000 / self.sample_rate as u64);
		let sample = samples
			.first_chunk::<4>()
			.map(|bytes| f32::from_le_bytes(*bytes))
			.unwrap_or_default();
		// A write past the ring's capacity is dropped, as the real ring drops it.
		if self.buffered() + duration > self.capacity {
			return Ok(0);
		}
		if self.refill {
			self.pending.push((sample, duration));
			self.queued += duration;
			if self.queued >= CUSHION {
				self.release();
			}
		} else {
			self.play(sample, duration);
		}
		Ok(frames as usize)
	}

	fn silence(&mut self) {
		self.declared = true;
	}

	fn resume(&mut self) {
		self.resuming = true;
	}

	/// A device that has not reported its latency, as before its first callback.
	fn output_latency(&self) -> Option<Duration> {
		None
	}

	fn room(&self) -> Duration {
		self.opened + SINK_ROOM
	}

	fn underruns(&self) -> u64 {
		self.underruns
	}

	fn buffered(&self) -> Duration {
		if let Some(prime) = self.prime {
			prime
		} else if self.refill {
			self.queued
		} else {
			self.end.saturating_duration_since(Instant::now())
		}
	}
}

impl FakeSink {
	fn play(&mut self, sample: f32, duration: Duration) {
		self.state.lock().unwrap().played.push(Played {
			sink: self.id,
			sample,
			from: self.end,
			to: self.end.saturating_add(duration),
		});
		self.end = self.end.saturating_add(duration);
	}

	/// Play the refill held back, starting now.
	fn release(&mut self) {
		self.end = Instant::now();
		let pending = std::mem::take(&mut self.pending);
		for (sample, duration) in pending {
			self.play(sample, duration);
		}
		self.queued = Duration::ZERO;
		self.refill = false;
	}
}

impl Drop for FakeSink {
	/// A dropped sink leaves the mix, cutting off whatever it still held.
	fn drop(&mut self) {
		let now = Instant::now();
		let mut state = self.state.lock().unwrap();
		state.played.retain_mut(|played| {
			if played.sink == self.id {
				played.to = played.to.min(now);
			}
			played.from < played.to
		});
	}
}

/// A codec whose reorder buffer holds `depth` pictures and bumps the
/// earliest one out, the way a real decoder returns display order.
pub(crate) struct Buffered {
	pub(crate) depth: usize,
	/// How long each decode takes.
	pub(crate) cost: Duration,
	pub(crate) held: Vec<moq_video::Frame>,
	pub(crate) ready: std::collections::VecDeque<moq_video::Frame>,
	pub(crate) decoded: Arc<Mutex<Vec<(moq_net::Timestamp, Instant)>>>,
	pub(crate) flushed: Arc<Mutex<usize>>,
}

impl Default for Buffered {
	fn default() -> Self {
		Self::new(1)
	}
}

impl Buffered {
	pub(crate) fn new(depth: usize) -> Self {
		Self {
			depth,
			cost: Duration::ZERO,
			held: Vec::new(),
			ready: std::collections::VecDeque::new(),
			decoded: Default::default(),
			flushed: Default::default(),
		}
	}
}

impl crate::video::Decoder for Buffered {
	async fn decode(&mut self, frame: moq_mux::container::Frame) -> anyhow::Result<()> {
		if !self.cost.is_zero() {
			kio::clock::sleep(self.cost).await;
		}
		self.decoded.lock().unwrap().push((frame.timestamp, Instant::now()));
		let surface = moq_video::Surface::rgba(&[128; 16 * 16 * 4], moq_video::Size::new(16, 16))?;
		self.held.push(moq_video::Frame::new(frame.timestamp, surface));
		self.held.sort_by(|a, b| a.timestamp.partial_cmp(&b.timestamp).unwrap());
		let bumped = self.held.len().saturating_sub(self.depth);
		self.ready.extend(self.held.drain(..bumped));
		Ok(())
	}

	async fn flush(&mut self) -> anyhow::Result<()> {
		*self.flushed.lock().unwrap() += 1;
		self.ready.extend(self.held.drain(..));
		Ok(())
	}

	fn receive(&mut self) -> anyhow::Result<Option<moq_video::Frame>> {
		Ok(self.ready.pop_front())
	}
}

/// A reader of a test's track.
pub(crate) type Track = moq_mux::container::Consumer<moq_mux::catalog::hang::Wire>;

/// The container a test's `kind` tracks are muxed in.
pub(crate) fn legacy(kind: moq_mux::container::Kind) -> moq_mux::catalog::hang::Wire {
	moq_mux::catalog::hang::Wire::legacy(kind)
}

/// A subscription reaching up to `max` behind the live edge.
pub(crate) fn behind(max: Duration) -> moq_net::track::Subscription {
	let start = moq_net::track::Start::Live {
		min: None,
		max: Some(max),
	};
	moq_net::track::Subscription::default().with_ranges([moq_net::track::Range::from(start)])
}

/// A live video track on `broadcast`, and a reader of it subscribed as `subscription` says.
pub(crate) async fn video_track(
	broadcast: &moq_net::broadcast::Producer,
	kind: moq_mux::container::Kind,
	subscription: moq_net::track::Subscription,
) -> (moq_net::track::Producer, Track) {
	let track = broadcast
		.create_track("video", hang::container::track_info(hang::catalog::PRIORITY.video))
		.unwrap();
	let subscriber = track.consume().subscribe(subscription).await.unwrap();
	let reader = moq_mux::container::Consumer::new(subscriber, legacy(kind));
	(track, reader)
}

/// Video playing into `media`'s queue, at most `max_delay` behind the live edge.
pub(crate) fn video(media: &crate::media::Media<Recorder>, max_delay: Duration) -> crate::video::Video<Recorder> {
	crate::video::Video {
		report: None,
		presentation: media.presentation.clone(),
		frames: media.video.clone(),
		output: media.output.clone(),
		max_delay,
		min_delay: max_delay,
		max_held: crate::buffer::MAX_HELD,
		delay: kio::Producer::new(None).consume(),
		start: None,
		control: crate::video::Control::new(None),
	}
}

/// Run the paused clock for `millis`, a millisecond at a time, presenting as the window does on
/// each, and return the media milliseconds it showed and when. `step` runs first on each.
pub(crate) async fn present(
	media: &crate::media::Media<Recorder>,
	millis: u64,
	mut step: impl FnMut(u64),
) -> Vec<(u64, Instant)> {
	let mut shown = Vec::new();
	for at in 0..millis {
		step(at);
		tokio::task::yield_now().await;
		if let Some(timestamp) = media.output.present(media) {
			shown.push((timestamp.as_millis().unwrap() as u64, Instant::now()));
		}
		tokio::time::advance(Duration::from_millis(1)).await;
	}
	shown
}

/// The media milliseconds of what [`present`] showed.
pub(crate) fn stamps(shown: &[(u64, Instant)]) -> Vec<u64> {
	shown.iter().map(|&(timestamp, _)| timestamp).collect()
}

/// Create `frame`'s group on `track` after a group the source lost just before it: the
/// starts below it read as lost to a reader, where a created group alone would leave them to
/// the next append to skip.
pub(crate) fn create_after_loss(
	track: &moq_net::track::Producer,
	frame: moq_net::frame::Frame,
) -> moq_net::group::Producer {
	let from = track.largest().map_or(0, |largest| largest.group + 1);
	let writer = track.requests();
	let group = writer.create_group(frame).unwrap();
	if from < group.start {
		let scale = track.info().timescale.expect("a timed track");
		// The preceding group may contain many frames past its start.
		let lost = moq_net::Timestamp::new(group.start - 1, scale).unwrap();
		let lost = writer
			.create_group(moq_net::frame::Frame::new(lost, bytes::Bytes::new()))
			.unwrap();
		writer.drop_groups(lost.start..lost.start + 1).unwrap();
	}
	group
}

#[cfg(test)]
mod tests {
	use super::*;

	#[tokio::test]
	async fn underrun_waits_for_a_cushion_of_received_audio() {
		tokio::time::pause();
		let mut recorder = Recorder::default();
		let stream = Stream::new(48_000, moq_audio::Layout::Stereo);
		let mut sink = moq_audio::playout::Output::sink(&mut recorder, stream).unwrap();
		let pcm = [0u8; 960 * 2 * 4];
		assert_eq!(sink.write(&pcm).unwrap(), 960);
		tokio::time::advance(Duration::from_millis(100)).await;
		// The cushion, not the target, however deep the target is.
		sink.set_latency(Duration::from_millis(500)).unwrap();
		let heard = recorder.played().len();
		assert_eq!(sink.write(&pcm).unwrap(), 960);
		assert_eq!(sink.buffered(), Duration::from_millis(20));
		assert_eq!(recorder.played().len(), heard);
		assert_eq!(sink.write(&pcm).unwrap(), 960);
		let played = recorder.played();
		assert_eq!(played.len(), heard + 2);
		assert_eq!(played[heard].from, Instant::now());
		assert_eq!(sink.buffered(), Duration::from_millis(40));
	}

	#[tokio::test]
	async fn finish_releases_a_short_refill_without_padding() {
		tokio::time::pause();
		let mut recorder = Recorder::default();
		let stream = Stream::new(48_000, moq_audio::Layout::Stereo);
		let mut sink = moq_audio::playout::Output::sink(&mut recorder, stream).unwrap();
		assert_eq!(sink.write(&[0; 960 * 2 * 4]).unwrap(), 960);
		tokio::time::advance(Duration::from_millis(100)).await;
		assert_eq!(sink.write(&[0; 960 * 2 * 4]).unwrap(), 960);
		assert_eq!(recorder.played().len(), 1);
		let now = Instant::now();
		sink.finish().await;
		let played = recorder.played();
		assert_eq!(played[1].from, now);
		assert_eq!(played[1].to, now.saturating_add(Duration::from_millis(20)));
		assert!(Instant::now() >= played[1].to);
	}
}
