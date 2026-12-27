//! Encodes the world and publishes it beside its `frame-timing` track, only while someone watches.

use std::collections::VecDeque;
use std::num::NonZeroU16;
use std::time::Duration;

use anyhow::Context;
use kio::clock::{self, Instant};
use serde::Serialize;

use crate::input::Inputs;
use crate::scene;
use crate::world::{TIMING_FRAMES, World};

/// How to render the stream.
pub struct Options {
	/// Frames per second.
	pub fps: NonZeroU16,
	/// Whether to draw a lone viewer's applied sequence into the picture.
	pub marker: bool,
}

/// How long one applied input took to reach one frame.
#[derive(Clone, Debug, Serialize)]
#[serde(rename_all = "camelCase")]
struct FrameTiming {
	viewer: String,
	sequence: u32,
	timestamp_us: u64,
	wait_ms: f64,
	scene_ms: f64,
	encode_ms: f64,
	#[serde(skip_serializing_if = "Option::is_none")]
	producer_rtt_ms: Option<f64>,
}

#[derive(Serialize)]
struct TimingSnapshot {
	frames: Vec<FrameTiming>,
	video: VideoStats,
}

#[derive(Clone, Copy, Serialize)]
#[serde(rename_all = "camelCase")]
struct VideoStats {
	width: u32,
	height: u32,
	target_fps: u16,
	generated_fps: Option<f64>,
}

/// Counts frames to measure the rate they are generated at, about once a second.
#[derive(Default)]
struct Rate {
	since: Option<Instant>,
	frames: u32,
}

impl Rate {
	/// Count a frame at `now`, returning the rate once a second of frames has passed.
	fn tick(&mut self, now: Instant) -> Option<f64> {
		let since = *self.since.get_or_insert(now);
		let elapsed = now.saturating_duration_since(since);
		if elapsed < Duration::from_secs(1) {
			self.frames += 1;
			return None;
		}
		let rate = f64::from(self.frames) / elapsed.as_secs_f64();
		*self = Self {
			since: Some(now),
			frames: 1,
		};
		Some(rate)
	}
}

/// The world's video and timing tracks.
pub struct Stream {
	inputs: Inputs,
	world: World,
	marker: bool,
	/// The time between frames.
	period: Duration,
	clock: moq_mux::Clock,
	video: moq_video::encode::Producer,
	timing: moq_mux::json::Snapshot<TimingSnapshot>,
	stats: VideoStats,
	/// The inputs reported on each of the last few frames that had any.
	recent: VecDeque<Vec<FrameTiming>>,
	/// When the last frame started, unless the stream slept since.
	previous: Option<Instant>,
	rate: Rate,
}

impl Stream {
	/// Create the tracks on `broadcast`. Nothing is rendered until [`Self::run`].
	pub async fn new(
		mut broadcast: moq_net::broadcast::Producer,
		inputs: Inputs,
		options: Options,
	) -> anyhow::Result<Self> {
		let catalog = moq_mux::catalog::Producer::new(&mut broadcast, moq_mux::catalog::Config::default())?;
		let track = broadcast
			.create_track(
				"frame-timing",
				moq_net::track::Info::default()
					.with_timescale(moq_net::Timescale::MICRO)
					.with_compression(moq_net::track::Compression::Deflate),
			)
			.context("duplicate frame-timing track")?;
		let timing = catalog.json_snapshot(track, moq_mux::json::Config::default().with_deltas(false))?;

		let (width, height) = (scene::WIDTH as u32, scene::HEIGHT as u32);
		let framerate = moq_video::FrameRate::new(options.fps.get().into(), 1).context("invalid --fps")?;
		let mut config = moq_video::encode::Config::new(width, height, framerate);
		// Hardware encoders can reject so small a picture.
		config.backend = moq_video::encode::Backend::Software;
		let clock = catalog.clock();
		let video =
			moq_video::encode::Producer::new(&broadcast, catalog, moq_video::encode::Options::new(config)).await?;

		Ok(Self {
			inputs,
			world: World::default(),
			marker: options.marker,
			period: Duration::from_secs(1) / u32::from(options.fps.get()),
			clock,
			video,
			timing,
			stats: VideoStats {
				width,
				height,
				target_fps: options.fps.get(),
				generated_fps: None,
			},
			recent: VecDeque::new(),
			previous: None,
			rate: Rate::default(),
		})
	}

	/// Render until a track fails, reporting the round trip `connection` measures to the relay.
	pub async fn run(mut self, connection: moq_tokio::connection::Monitor) -> anyhow::Result<()> {
		let mut ticker = clock::interval(self.period);
		ticker.set_missed_tick_behavior(clock::MissedTickBehavior::Skip);
		loop {
			self.wanted().await?;
			ticker.tick().await;
			let rtt = connection.stats().and_then(|stats| stats.rtt);
			self.frame(rtt).await?;
			// A frame slower than the interval leaves the next tick ready, so give the session a turn.
			tokio::task::yield_now().await;
		}
	}

	/// Return at once while someone watches. Otherwise sleep until someone does, then start over
	/// from the default camera.
	async fn wanted(&mut self) -> anyhow::Result<()> {
		let mut demand = self.video.demand();
		if demand.wanted() {
			return Ok(());
		}
		tracing::info!("no viewers, pausing");
		// Mark the break before sleeping, so a viewer arriving meanwhile waits for a live frame.
		self.video.discontinuity().await?;
		while !demand.wanted_changed().await? {}
		tracing::info!("viewer subscribed, resuming");
		self.video.cut().await?;

		self.world.reset();
		// Drags made while nothing was rendered must not turn the new camera.
		self.inputs.take();
		self.recent.clear();
		self.previous = None;
		self.rate = Rate::default();
		self.stats.generated_fps = None;
		Ok(())
	}

	/// Render, encode, and time one frame.
	async fn frame(&mut self, rtt: Option<Duration>) -> anyhow::Result<()> {
		let started = clock::now();
		let timestamp = self.clock.now();
		let elapsed = self
			.previous
			.replace(started)
			.map(|previous| started.saturating_duration_since(previous));
		let seconds = step_seconds(elapsed, self.period);
		let size = moq_video::Size::new(self.stats.width, self.stats.height);

		// Off the runtime, so controls and the session keep moving while the CPU renders.
		let inputs = self.inputs.take();
		let mut world = std::mem::take(&mut self.world);
		let marked = self.marker;
		let (echoes, surface);
		(self.world, echoes, surface) = tokio::task::spawn_blocking(move || {
			let echoes = world.step(&inputs, seconds);
			let marker = if marked { world.marker(&inputs) } else { None };
			let surface = moq_video::Surface::rgba(world.draw(marker), size);
			(world, echoes, surface)
		})
		.await?;

		let rendered = clock::now();
		self.video.write(moq_video::Frame::new(timestamp, surface?)).await?;
		let encoded = clock::now();

		let rate = self.rate.tick(rendered);
		if rate.is_none() && echoes.is_empty() {
			return Ok(());
		}
		self.stats.generated_fps = rate.or(self.stats.generated_fps);
		if !echoes.is_empty() {
			let timestamp_us = u64::try_from(timestamp.as_micros()?)?;
			let timings = echoes.into_iter().map(|echo| FrameTiming {
				viewer: echo.viewer,
				sequence: echo.sequence,
				timestamp_us,
				wait_ms: millis(started.saturating_duration_since(echo.received)),
				scene_ms: millis(rendered.saturating_duration_since(started)),
				encode_ms: millis(encoded.saturating_duration_since(rendered)),
				producer_rtt_ms: rtt.map(millis),
			});
			self.recent.push_back(timings.collect());
			if self.recent.len() > TIMING_FRAMES {
				self.recent.pop_front();
			}
		}
		let snapshot = TimingSnapshot {
			frames: self.recent.iter().flatten().cloned().collect(),
			video: self.stats,
		};
		self.timing.update(&snapshot, timestamp)?;
		Ok(())
	}
}

/// Advance by wall time at low frame rates, but don't replay a long stall. The first frame advances
/// by one `period`.
fn step_seconds(elapsed: Option<Duration>, period: Duration) -> f32 {
	elapsed.unwrap_or(period).min(Duration::from_millis(250)).as_secs_f32()
}

fn millis(duration: Duration) -> f64 {
	duration.as_secs_f64() * 1_000.0
}

#[cfg(test)]
mod test;
