//! One live track, many measuring subscribers, draft-22 fan-out trial.
//!
//! The publisher writes a paced track (`live` / `video`): 30 frames per second,
//! 4096 bytes each, a new group every 30 frames. Each subscriber session reads
//! that track and publishes one JSON object per second on `feedback/{id}` / `qoe`.
//! The publisher records those objects. Pass `--quic-qlog` only on the publisher.

use std::fs::OpenOptions;
use std::io::Write;
use std::path::PathBuf;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use anyhow::Context;
use moq_net::*;

const FRAME_MS: u64 = 33;
const FRAME_BYTES: usize = 4096;
const GOP_FRAMES: u64 = 30;

#[derive(usage_rs::Cli, Clone)]
#[usage(unknown_flags = "error", args_override_self = false)]
#[usage(name = "fanout")]
#[usage(settings)]
struct Config {
	/// MoQ client settings. Pin the trial with `--connect-version moq-transport-22`.
	#[usage(flatten)]
	client: moq_tokio::connect::Config,

	/// QUIC settings. `--quic-qlog` is for the publisher process only.
	#[usage(flatten)]
	quic: moq_tokio::quic::Config,

	/// How many subscriber sessions this process opens, or how many feedback
	/// broadcasts the publisher expects.
	#[usage(long)]
	subscribers: usize,

	/// How long the publisher keeps writing frames.
	#[usage(long, default = "20")]
	seconds: u64,

	/// Where the publisher appends one JSON object per subscriber window.
	#[usage(long)]
	metrics: Option<PathBuf>,

	#[usage(flatten)]
	log: moq_tokio::Log,

	#[usage(subcommand)]
	role: Command,
}

#[derive(usage_rs::Subcommands, Clone)]
enum Command {
	Publish,
	Subscribe,
}

#[tokio::main]
async fn main() -> anyhow::Result<()> {
	let config = Config::parse();
	config.log.init()?;

	let url = config.client.url.clone().context("--connect is required")?;
	match config.role {
		Command::Publish => publish(config, url).await,
		Command::Subscribe => subscribe_all(config, url).await,
	}
}

async fn publish(config: Config, url: url::Url) -> anyhow::Result<()> {
	let metrics = config.metrics.clone().context("--metrics is required for publish")?;
	if let Some(parent) = metrics.parent() {
		std::fs::create_dir_all(parent)?;
	}
	let file = OpenOptions::new().create(true).append(true).open(&metrics)?;
	let file = Arc::new(Mutex::new(file));

	let client = config.client.init(config.quic)?;
	let origin = moq_tokio::origin::spawn();
	let route = origin
		.route("live", origin::RouteOptions::hidden())
		.context("failed to create live broadcast")?;
	// Two seconds of superseded groups stay readable. The default max age is
	// zero, which drops a finished group immediately and fails a late reader
	// with `old` before it can measure a buffer.
	let info = track::Info::default()
		.with_timescale(Timescale::MILLI)
		.with_max_age(Duration::from_secs(2));
	let video = route
		.broadcast()
		.create_track("video", info)
		.context("video track already exists")?;
	route.announce().context("failed to announce live")?;

	let scope = Prefixes::from(Prefix::try_from("feedback").context("feedback prefix")?);
	let consumer = origin
		.scope("", &scope)
		.context("not allowed to read feedback")?
		.consume();
	let collect = tokio::spawn(collect_feedback(consumer, file));

	let reconnect = client.with_publisher(&origin).with_subscriber(origin.clone()).connect(url);
	let seconds = config.seconds;
	let result = tokio::select! {
		res = reconnect.closed() => res.map_err(Into::into),
		res = publish_frames(video, seconds) => res,
	};
	route.broadcast().close();
	// Subscribers flush the last window after the track ends.
	kio::clock::sleep(Duration::from_secs(3)).await;
	collect.abort();
	result
}

async fn publish_frames(track: track::Producer, seconds: u64) -> anyhow::Result<()> {
	let payload = vec![0x5Au8; FRAME_BYTES];
	let deadline = Instant::now() + Duration::from_secs(seconds);
	let mut index = 0u64;
	let mut group: Option<group::Producer> = None;
	tracing::info!(seconds, frame_bytes = FRAME_BYTES, frame_ms = FRAME_MS, "publishing live/video");
	while Instant::now() < deadline {
		let ts = index.saturating_mul(FRAME_MS);
		if index.is_multiple_of(GOP_FRAMES) {
			if let Some(previous) = group.take() {
				previous.finish()?;
			}
			group = Some(track.append_group(Timestamp::from_millis(ts)?)?);
		}
		group
			.as_mut()
			.context("group")?
			.write_frame(Timestamp::from_millis(ts)?, payload.clone())?;
		index += 1;
		kio::clock::sleep(Duration::from_millis(FRAME_MS)).await;
	}
	if let Some(previous) = group {
		previous.finish()?;
	}
	tracing::info!(frames = index, "publisher finished");
	Ok(())
}

async fn collect_feedback(consumer: origin::Consumer, file: Arc<Mutex<std::fs::File>>) -> anyhow::Result<()> {
	let mut announced = consumer.announced();
	while let Some(event) = announced.next().await {
		let announce::Event::Present(update) = event else {
			continue;
		};
		let name = update.prefix.to_string();
		if !name.starts_with("feedback/") {
			continue;
		}
		let broadcast = consumer.request(&update.prefix, None).await?;
		let mut track = broadcast.track("qoe")?.subscribe(None).await?;
		let file = file.clone();
		tokio::spawn(async move {
			let reading = async {
				while let Some(mut group) = track.recv_group().await? {
					while let Some(frame) = group.read_frame().await? {
						let mut line = frame.payload.to_vec();
						line.push(b'\n');
						if let Ok(mut out) = file.lock() {
							let _ = out.write_all(&line);
							let _ = out.flush();
						}
					}
				}
				Ok::<(), anyhow::Error>(())
			};
			if let Err(err) = reading.await {
				tracing::warn!(%err, broadcast = %name, "feedback read ended");
			}
		});
	}
	Ok(())
}

async fn subscribe_all(config: Config, url: url::Url) -> anyhow::Result<()> {
	let mut tasks = tokio::task::JoinSet::new();
	for id in 1..=config.subscribers {
		let client = config.client.clone();
		let quic = config.quic.clone();
		let url = url.clone();
		let run = config.subscribers;
		tasks.spawn(async move {
			if let Err(err) = one_subscriber(id, run, client, quic, url).await {
				tracing::warn!(id, %err, "subscriber ended");
			}
		});
	}
	while tasks.join_next().await.is_some() {}
	Ok(())
}

async fn one_subscriber(
	id: usize,
	run: usize,
	client: moq_tokio::connect::Config,
	quic: moq_tokio::quic::Config,
	url: url::Url,
) -> anyhow::Result<()> {
	let client = client.init(quic)?;
	let origin = moq_tokio::origin::spawn();
	let feedback = format!("feedback/{id}");
	let route = origin
		.route(&feedback, origin::RouteOptions::hidden())
		.with_context(|| format!("create {feedback}"))?;
	let info = track::Info::default().with_timescale(Timescale::MILLI);
	let qoe = route
		.broadcast()
		.create_track("qoe", info)
		.context("qoe track already exists")?;
	route.announce()?;
	let mut qoe_group = qoe.append_group(Timestamp::from_millis(0)?)?;

	let live_scope = Prefixes::from(Prefix::try_from("live").context("live prefix")?);
	let consumer = origin
		.scope("", &live_scope)
		.context("not allowed to read live")?
		.consume();
	let reconnect = client
		.with_publisher(&origin)
		.with_subscriber(origin.clone())
		.connect(url);

	let mut announced = consumer.announced();
	let mut video: Option<track::Subscriber> = None;
	let mut window = Window::new(id, run);

	loop {
		tokio::select! {
			res = reconnect.closed() => return Ok(res?),
			Some(event) = announced.next() => {
				if let announce::Event::Present(update) = event {
					if update.prefix.to_string() == "live" {
						let broadcast = consumer.request(&update.prefix, None).await?;
						video = Some(broadcast.track("video")?.subscribe(None).await?);
					}
				}
			}
			res = read_video(video.as_mut(), &mut window, &mut qoe_group) => {
				res?;
				let _ = window.flush(&mut qoe_group);
				break;
			}
		}
	}
	let _ = qoe_group.finish();
	route.broadcast().close();
	Ok(())
}

// Read video frames and update the window.
async fn read_video(
	video: Option<&mut track::Subscriber>,
	window: &mut Window,
	qoe: &mut group::Producer,
) -> anyhow::Result<()> {
	let Some(video) = video else {
		std::future::pending::<()>().await;
		return Ok(());
	};
	loop {
		let mut group = match video.recv_group().await {
			Ok(Some(group)) => group,
			Ok(None) => break,
			Err(moq_net::Error::Old) => {
				window.missing += 1;
				continue;
			}
			Err(err) => return Err(err.into()),
		};
		// moq-transport carries one time per group (its Group ID), so every frame of a
		// group reads back with the group's start. Media time is start + index * frame.
		let mut index = 0u64;
		loop {
			match group.read_frame().await {
				Ok(Some(frame)) => {
					let media_ts = frame.timestamp.value() + index * FRAME_MS;
					index += 1;
					window.observe(media_ts, frame.payload.len());
					if window.due() {
						window.flush(qoe)?;
					}
				}
				Ok(None) => break,
				Err(moq_net::Error::Old) => {
					window.missing += 1;
					break;
				}
				Err(err) => return Err(err.into()),
			}
		}
	}
	Ok(())
}

// Track window statistics.
struct Window {
	id: usize, // subscriber ID
	run: usize, // run ID
	origin_media: Option<u64>, // origin media timestamp in milliseconds
	origin_wall: Option<Instant>, // origin wall timestamp
	last_ts: Option<u64>, // last timestamp in milliseconds
	newest: u64, // newest timestamp in milliseconds
	late: u64, // late frames in the window
	missing: u64, // missing frames in the window
	bytes: u64, // total bytes in the window
	frames: u64, // total frames in the window
	window_start: Option<Instant>, // window start time
}

impl Window {
	fn new(id: usize, run: usize) -> Self {
		Self {
			id,
			run,
			origin_media: None,
			origin_wall: None,
			last_ts: None,
			newest: 0,
			late: 0,
			missing: 0,
			bytes: 0,
			frames: 0,
			window_start: None,
		}
	}

	// Update the window statistics with a new frame.
	fn observe(&mut self, ts: u64, len: usize) {
		let now = Instant::now();
		if self.origin_media.is_none() {
			self.origin_media = Some(ts);
			self.origin_wall = Some(now);
			self.window_start = Some(now);
		} else if let Some(previous) = self.last_ts {
			let step = ts.saturating_sub(previous);
			if step > FRAME_MS + FRAME_MS / 2 {
				self.missing += step / FRAME_MS - 1;
			}
			let elapsed = now
				.duration_since(self.origin_wall.unwrap_or(now))
				.as_millis() as u64;
			let playout = self.origin_media.unwrap_or(ts).saturating_add(elapsed);
			// One frame of grace, so a read that lands in the next tick is not late.
			if ts + FRAME_MS < playout {
				self.late += 1;
			}
		}
		self.last_ts = Some(ts);
		self.newest = ts;
		self.bytes += len as u64;
		self.frames += 1;
	}

	fn due(&self) -> bool {
		self.window_start
			.is_some_and(|start| start.elapsed() >= Duration::from_secs(1))
	}

	fn flush(&mut self, qoe: &mut group::Producer) -> anyhow::Result<()> {
		let Some(start) = self.window_start else {
			return Ok(());
		};
		let window_ms = start.elapsed().as_millis().max(1) as u64;
		let elapsed = self
			.origin_wall
			.map(|origin| origin.elapsed().as_millis() as u64)
			.unwrap_or(0);
		let playout = self.origin_media.unwrap_or(0).saturating_add(elapsed);
		let buffer_ms = self.newest as i64 - playout as i64;
		let bitrate_bps = self.bytes.saturating_mul(8).saturating_mul(1000) / window_ms;
		let line = format!(
			r#"{{"run":{run},"id":{id},"t_ms":{elapsed},"buffer_ms":{buffer_ms},"late":{late},"missing":{missing},"bitrate_bps":{bitrate_bps},"frames":{frames},"window_ms":{window_ms}}}"#,
			run = self.run,
			id = self.id,
			late = self.late,
			missing = self.missing,
			frames = self.frames,
		);
		qoe.write_frame(Timestamp::from_millis(elapsed)?, line)?;
		self.late = 0;
		self.missing = 0;
		self.bytes = 0;
		self.frames = 0;
		self.window_start = Some(Instant::now());
		Ok(())
	}
}
