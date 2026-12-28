//! Shared newline-delimited metrics output for CLI stages.
//!
//! Every metrics line uses the same envelope.  The payload remains specific to the
//! stage, while the version and session metadata give readers one stable place to
//! discover the schema and the lifetime of a run.

use std::fs::{File, OpenOptions};
use std::io::{BufWriter, Write};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU8, Ordering};
use std::sync::{Arc, Mutex, OnceLock};
use std::time::Duration;

use anyhow::Context;
use kio::clock::{Instant, Wall};
use moq_mux::catalog::hang::Catalog;
use serde::Serialize;

pub const VERSION: u8 = 1;

/// A [`Lifecycle`]'s states, in the order they take precedence: one never moves back down.
const SETUP: u8 = 0;
const RUNNING: u8 = 1;
const ABORTED: u8 = 2;
const FAILED: u8 = 3;

#[derive(Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct Schema {
	pub version: u8,
	pub command: &'static str,
	pub session: Session,
	#[serde(skip_serializing_if = "Option::is_none")]
	pub transport: Option<Transport>,
	#[serde(skip_serializing_if = "Option::is_none")]
	pub media: Option<Media>,
}

#[derive(Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct Session {
	pub started_ms: f64,
	#[serde(skip_serializing_if = "Option::is_none")]
	pub finished_ms: Option<f64>,
	#[serde(skip_serializing_if = "Option::is_none")]
	pub status: Option<&'static str>,
}

#[derive(Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct Transport {
	pub kind: &'static str,
	#[serde(skip_serializing_if = "Option::is_none")]
	pub version: Option<String>,
	#[serde(skip_serializing_if = "Option::is_none")]
	pub peer_implementation: Option<String>,
}

/// Metadata about the media observed by a playback run. It is shared by device and file
/// playback so readers can inspect one stable `schema.media` shape.
#[derive(Clone, Serialize, Default)]
#[serde(rename_all = "camelCase")]
pub struct Media {
	pub moq: &'static str,
	pub implementation: &'static str,
	pub start: f64,
	#[serde(skip_serializing_if = "Option::is_none")]
	pub clock: Option<f64>,
	#[serde(skip_serializing_if = "Option::is_none")]
	pub video: Option<Video>,
	#[serde(skip_serializing_if = "Option::is_none")]
	pub audio: Option<Audio>,
}

#[derive(Clone, Serialize, Default)]
#[serde(rename_all = "camelCase")]
pub struct Video {
	#[serde(flatten)]
	pub last: Option<VideoRendition>,
	#[serde(skip_serializing_if = "Vec::is_empty")]
	pub renditions: Vec<VideoRendition>,
	#[serde(skip_serializing_if = "Option::is_none")]
	pub frames: Option<u64>,
}

#[derive(Clone, Serialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct VideoRendition {
	pub rendition: String,
	#[serde(skip_serializing_if = "Option::is_none")]
	pub codec: Option<String>,
	pub decoder: String,
}

impl Video {
	pub fn playing(&mut self, mut rendition: VideoRendition) {
		if rendition.codec.is_none()
			&& let Some(last) = &self.last
			&& (&last.rendition, &last.decoder) == (&rendition.rendition, &rendition.decoder)
		{
			rendition.codec = last.codec.clone();
		}
		if !self.renditions.contains(&rendition) && self.renditions.len() < 64 {
			self.renditions.push(rendition.clone());
		}
		self.last = Some(rendition);
	}
}

#[derive(Clone, Serialize, Default)]
#[serde(rename_all = "camelCase")]
pub struct Audio {
	#[serde(skip_serializing_if = "Option::is_none")]
	pub rendition: Option<String>,
	#[serde(skip_serializing_if = "Option::is_none")]
	pub codec: Option<String>,
	#[serde(skip_serializing_if = "Option::is_none")]
	pub decoder: Option<String>,
	#[serde(skip_serializing_if = "Option::is_none")]
	pub sample_rate: Option<u32>,
	#[serde(skip_serializing_if = "Option::is_none")]
	pub channels: Option<u32>,
	#[serde(skip_serializing_if = "Option::is_none")]
	pub start: Option<f64>,
	#[serde(skip_serializing_if = "Option::is_none")]
	pub at: Option<f64>,
	#[serde(skip_serializing_if = "Option::is_none")]
	pub frames: Option<u64>,
	pub skips: u64,
	pub trimmed: f64,
	pub underruns: u64,
	pub accelerated: f64,
}

impl Media {
	/// Note what plays now, keeping what played before once nothing does.
	pub fn update(&mut self, stats: moq_watch::Stats, catalog: Option<&Catalog>) {
		if let Some(playing) = stats.audio {
			let audio = self.audio.get_or_insert_default();
			if let Some(config) = catalog.and_then(|catalog| catalog.audio.renditions.get(&playing.rendition)) {
				audio.codec = Some(config.codec.to_string());
				audio.sample_rate = Some(config.sample_rate);
				audio.channels = Some(config.channel_count);
			}
			audio.rendition = Some(playing.rendition);
			audio.decoder = Some(playing.decoder);
		}
		// The totals can still move with the update that ends the rendition.
		if let Some(audio) = &mut self.audio {
			audio.skips = stats.skips;
			audio.trimmed = ms(stats.trimmed);
			audio.underruns = stats.underruns;
			audio.accelerated = ms(stats.accelerated);
		}
		if let Some(playing) = stats.video {
			let config = catalog.and_then(|catalog| catalog.video.renditions.get(&playing.rendition));
			self.video.get_or_insert_default().playing(VideoRendition {
				codec: config.map(|config| config.codec.to_string()),
				rendition: playing.rendition,
				decoder: playing.decoder,
			});
		}
		if let Some(clock) = catalog.and_then(|catalog| catalog.sync.clock)
			&& let Ok(micros) = clock.wall().as_micros()
		{
			self.clock = Some(unix_ms(moq_net::clock::EPOCH) + micros as f64 / 1_000.0);
		}
	}
}

/// `duration` in milliseconds, the unit of every metrics duration.
pub fn ms(duration: Duration) -> f64 {
	duration.as_secs_f64() * 1000.0
}

/// Milliseconds since the Unix epoch, the unit of every metrics timestamp.
pub fn unix_ms(wall: Wall) -> f64 {
	ms(wall.saturating_duration_since(Wall::UNIX_EPOCH))
}

/// The termination reason shared by all stages in one invocation. A stage that is
/// stopped because a sibling failed must report that failure in its own summary.
#[derive(Clone, Default)]
pub struct Lifecycle {
	state: Arc<AtomicU8>,
	monitor: Arc<OnceLock<moq_tokio::connection::Monitor>>,
	last_transport: Arc<Mutex<Option<Transport>>>,
}

impl Lifecycle {
	/// Every stage is set up. Until then only a setup failure drops a writer, so one dropped
	/// before this reports `error`.
	pub fn started(&self) {
		self.advance(RUNNING);
	}

	/// A signal stopped the invocation, unless it had already failed.
	pub fn abort(&self) {
		self.advance(ABORTED);
	}

	pub fn fail(&self) {
		self.advance(FAILED);
	}

	fn advance(&self, state: u8) {
		self.state.fetch_max(state, Ordering::AcqRel);
	}

	pub fn set_monitor(&self, monitor: Option<moq_tokio::connection::Monitor>) {
		if let Some(monitor) = monitor {
			let _ = self.monitor.set(monitor);
		}
	}

	/// Keep the last negotiated transport even after a reconnect loop goes offline.
	pub fn set_transport(&self, transport: Option<Transport>) {
		if let Some(transport) = transport {
			*self
				.last_transport
				.lock()
				.unwrap_or_else(|poisoned| poisoned.into_inner()) = Some(transport);
		}
	}

	pub fn transport(&self) -> Option<Transport> {
		if let Some(monitor) = self.monitor.get()
			&& let Some(transport) = transport(monitor)
		{
			self.set_transport(Some(transport));
		}
		self.last_transport
			.lock()
			.unwrap_or_else(|poisoned| poisoned.into_inner())
			.clone()
	}

	pub(crate) fn status(&self, result: &anyhow::Result<()>) -> &'static str {
		if result.is_err() {
			return "error";
		}
		match self.state.load(Ordering::Acquire) {
			ABORTED => "aborted",
			FAILED => "error",
			_ => "ok",
		}
	}

	fn dropped_status(&self) -> &'static str {
		match self.state.load(Ordering::Acquire) {
			SETUP | FAILED => "error",
			_ => "aborted",
		}
	}
}

impl Schema {
	pub fn new(command: &'static str) -> Self {
		Self {
			version: VERSION,
			command,
			session: Session {
				started_ms: unix_ms(kio::clock::wall()),
				finished_ms: None,
				status: None,
			},
			transport: None,
			media: None,
		}
	}
}

pub fn transport(monitor: &moq_tokio::connection::Monitor) -> Option<Transport> {
	let snapshot = monitor.snapshot()?;
	Some(Transport {
		kind: snapshot.transport.as_str(),
		version: Some(snapshot.version.to_string()),
		peer_implementation: monitor.peer_implementation(),
	})
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct Envelope<'a, T: Serialize> {
	schema: &'a Schema,
	#[serde(rename = "type")]
	kind: &'static str,
	#[serde(flatten)]
	payload: &'a T,
}

/// Refuse a FIFO or device before opening it. A metrics destination is a regular
/// file so a peer-controlled path cannot block playback or shutdown forever.
fn check_destination(path: &Path) -> anyhow::Result<()> {
	if let Ok(metadata) = std::fs::metadata(path) {
		anyhow::ensure!(
			metadata.file_type().is_file(),
			"metrics path is not a regular file: {}",
			path.display()
		);
		return Ok(());
	}
	let parent = parent(path);
	let metadata = std::fs::metadata(parent)
		.with_context(|| format!("failed to inspect metrics directory {}", parent.display()))?;
	anyhow::ensure!(
		metadata.is_dir(),
		"metrics parent is not a directory: {}",
		parent.display()
	);
	Ok(())
}

/// Refuse a metrics file that is also one of the `media` files the invocation reads or writes, in a directory it records into,
/// or another stage's metrics. Creating it truncates whatever is there, so this runs before any
/// stage opens anything.
pub fn check_paths(metrics: &[&Path], media: &[&Path]) -> anyhow::Result<()> {
	for (index, path) in metrics.iter().enumerate() {
		check_destination(path)?;
		for media in media {
			anyhow::ensure!(
				!collides(path, media)?,
				"--metrics must not overwrite a media file: {} is or is inside {}",
				path.display(),
				media.display()
			);
		}
		for other in &metrics[..index] {
			anyhow::ensure!(
				!collides(path, other)?,
				"each stage needs a --metrics file of its own, but two write {}",
				path.display()
			);
		}
	}
	Ok(())
}

/// Whether `a` names the file `b`, or one inside the directory `b`, through any link, or would
/// once it is created.
fn collides(a: &Path, b: &Path) -> anyhow::Result<bool> {
	if let (Some(a), Some(b)) = (resolve(a), resolve(b))
		&& a.starts_with(&b)
	{
		return Ok(true);
	}
	// Opening a FIFO blocks, and no regular file is one.
	if !a.is_file() || !b.is_file() {
		return Ok(false);
	}
	let handle = |path: &Path| {
		same_file::Handle::from_path(path).with_context(|| format!("failed to inspect {}", path.display()))
	};
	Ok(handle(a)? == handle(b)?)
}

/// The path opening `path` for writing would reach, following links even to a file that does not
/// exist yet, or `None` when its directory does not exist.
fn resolve(path: &Path) -> Option<PathBuf> {
	/// Links followed before giving up, Linux's own limit.
	const MAX_LINKS: usize = 40;

	let mut path = path.to_path_buf();
	for _ in 0..MAX_LINKS {
		if let Ok(path) = path.canonicalize() {
			return Some(path);
		}
		match path.read_link() {
			Ok(target) => path = parent(&path).join(target),
			Err(_) => return Some(parent(&path).canonicalize().ok()?.join(path.file_name()?)),
		}
	}
	None
}

/// The directory holding `path`.
fn parent(path: &Path) -> &Path {
	path.parent()
		.filter(|parent| !parent.as_os_str().is_empty())
		.unwrap_or_else(|| Path::new("."))
}

/// A synchronous, line-buffered metrics file.  Each completed line is durable to
/// the process, so an interrupted run leaves all observations written so far.
pub struct Writer {
	file: BufWriter<File>,
	pub schema: Schema,
	start: Instant,
	finished: bool,
	lifecycle: Option<Lifecycle>,
	monitor: Option<moq_tokio::connection::Monitor>,
}

impl Writer {
	pub fn create(path: &Path, command: &'static str) -> anyhow::Result<Self> {
		check_destination(path)?;
		let file = OpenOptions::new()
			.create(true)
			.truncate(true)
			.write(true)
			.open(path)
			.with_context(|| format!("failed to create {}", path.display()))?;
		anyhow::ensure!(
			file.metadata()?.file_type().is_file(),
			"metrics path is not a regular file: {}",
			path.display()
		);
		let start = Instant::now();
		Ok(Self {
			file: BufWriter::new(file),
			schema: Schema::new(command),
			start,
			finished: false,
			lifecycle: None,
			monitor: None,
		})
	}

	pub fn elapsed_ms(&self) -> f64 {
		ms(Instant::now().saturating_duration_since(self.start))
	}

	pub fn set_transport(&mut self, transport: Option<Transport>) {
		if transport.is_some() {
			self.schema.transport = transport;
		}
	}

	pub fn set_monitor(&mut self, monitor: Option<moq_tokio::connection::Monitor>) {
		self.monitor = monitor;
		self.refresh_transport();
	}

	pub fn set_lifecycle(&mut self, lifecycle: Lifecycle) {
		self.lifecycle = Some(lifecycle);
		self.refresh_transport();
	}

	pub fn set_media(&mut self, media: &Media) {
		self.schema.media = Some(media.clone());
	}

	pub fn record<T: Serialize>(&mut self, kind: &'static str, payload: &T) -> anyhow::Result<()> {
		self.refresh_transport();
		let line = Envelope {
			schema: &self.schema,
			kind,
			payload,
		};
		serde_json::to_writer(&mut self.file, &line)?;
		self.file.write_all(b"\n")?;
		self.file.flush()?;
		Ok(())
	}

	pub fn finish(&mut self, status: &'static str) -> anyhow::Result<()> {
		self.finish_with(
			status,
			"summary",
			&Summary {
				at: self.elapsed_ms(),
				status,
			},
		)
	}

	pub fn finish_with<T: Serialize>(
		&mut self,
		status: &'static str,
		kind: &'static str,
		payload: &T,
	) -> anyhow::Result<()> {
		if self.finished {
			return Ok(());
		}
		self.finished = true;
		self.schema.session.finished_ms = Some(unix_ms(kio::clock::wall()));
		self.schema.session.status = Some(status);
		self.record(kind, payload)
	}

	fn refresh_transport(&mut self) {
		let transport = self
			.monitor
			.as_ref()
			.and_then(transport)
			.or_else(|| self.lifecycle.as_ref().and_then(Lifecycle::transport));
		if transport.is_some() {
			self.schema.transport = transport;
		}
	}
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct Summary {
	at: f64,
	status: &'static str,
}

impl Drop for Writer {
	fn drop(&mut self) {
		if !self.finished {
			let status = self.lifecycle.as_ref().map_or("aborted", Lifecycle::dropped_status);
			if let Err(err) = self.finish(status) {
				tracing::warn!(%err, "failed to write the metrics summary");
			}
		}
	}
}

#[cfg(test)]
mod test;
