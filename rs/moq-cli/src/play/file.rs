//! `play --output-video` / `--output-audio`: plays a broadcast into files rather than devices,
//! paced on the player's clock as a window and speaker would present it.
//!
//! The Y4M file gets every picture presented, scaled to one size, and the WAV file every sample
//! frame the player mixed from its start, silence included, so sample `n` sounded `n / 48000`
//! seconds after the start the manifest records. `--metrics` writes one versioned, enveloped
//! NDJSON line per presented picture, with the size it was decoded at, and a final summary line
//! saying what played and over what, for a benchmark to check that nothing fell back silently and
//! to measure latency and lip sync.

use std::fs::File;
use std::io::BufWriter;
use std::path::{Path, PathBuf};
use std::sync::Arc;
#[cfg(test)]
use std::sync::Mutex;

use anyhow::Context;
use hang::catalog::{Orientation, VideoConfig};
use kio::clock::{Instant, Wall};
use moq_mux::catalog::hang::Catalog;
use serde::Serialize;

use super::{Feedback, Start};
use crate::metrics::{self, ms, unix_ms};
use crate::{wav, y4m};

type Manifest = metrics::Media;

/// When `at` happened on the wall clock, read against now.
fn wall_at(at: Instant) -> Wall {
	let (now, wall) = (Instant::now(), kio::clock::wall());
	match now.checked_duration_since(at) {
		Some(ago) => wall.checked_sub(ago).unwrap_or(Wall::UNIX_EPOCH),
		None => wall.saturating_add(at.saturating_duration_since(now)),
	}
}

/// One instant on both clocks: the wall clock compares across hosts, while the monotonic one
/// never jumps, so pacing and jitter are measured on it.
#[derive(Clone, Copy)]
struct Stamp {
	/// Microseconds since the Unix epoch.
	wall: f64,
	/// Monotonic milliseconds since playback started.
	at: f64,
}

impl Stamp {
	/// Now, on a playback that started at `start`.
	fn now(start: Instant) -> Self {
		Self {
			wall: unix_ms(kio::clock::wall()),
			at: ms(Instant::now().saturating_duration_since(start)),
		}
	}
}

/// One `--metrics` line.
#[derive(Serialize)]
#[serde(untagged)]
enum Record {
	/// A picture written to the Y4M file as it was presented.
	Frame {
		/// Its position in the file, from 0.
		index: u64,
		/// Its presentation timestamp on the broadcast's timeline, in milliseconds.
		pts: f64,
		/// When it was presented, in milliseconds since the Unix epoch.
		wall: f64,
		/// When it was presented, in monotonic milliseconds since [`Manifest::start`].
		at: f64,
		/// The width it was decoded at. The file holds it scaled when its header differs.
		width: u32,
		/// The height it was decoded at.
		height: u32,
	},
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct Summary {
	status: &'static str,
}

fn create(path: &Path) -> anyhow::Result<BufWriter<File>> {
	let file = File::create(path).with_context(|| format!("failed to create {}", path.display()))?;
	Ok(BufWriter::new(file))
}

/// How many presented pictures or mixed blocks may wait for the disk before presenting does.
const QUEUE: usize = 256;

/// What the presenting loop hands the writer thread.
enum Queued {
	/// A picture and when it was presented.
	Picture {
		frame: moq_video::Frame,
		stamp: Stamp,
		/// The file's size and rate, the same for every picture.
		header: y4m::Header,
	},
	Block(moq_audio::bus::Block),
}

/// The files, written on a thread of their own: a write that blocks the presenting loop past
/// a picture's turn would make the player present a later one in its place.
struct Writers {
	video: Option<Video>,
	audio: Option<AudioFile>,
	metrics: Option<metrics::Writer>,
}

enum Video {
	/// Created on the first picture, once the catalog says the size and framerate.
	Pending(PathBuf),
	Writing(y4m::Writer<BufWriter<File>>),
}

struct AudioFile {
	writer: wav::Writer<BufWriter<File>>,
	/// The next block's position, to pad a skip with silence.
	next: u64,
	/// When position 0 sounded.
	start: Stamp,
	channels: u16,
	#[cfg(test)]
	trace: Option<AudioTrace>,
}

pub(super) async fn run(
	start: Start,
	monitor: Option<moq_tokio::connection::Monitor>,
	feedback: &mut Feedback,
	network: tokio::task::JoinSet<anyhow::Result<()>>,
) -> anyhow::Result<()> {
	let outputs = Outputs {
		video: start.args.output_video.clone(),
		audio: start.args.output_audio.clone(),
		metrics: start.args.metrics.clone(),
		format: start.args.format(),
		start: Instant::now(),
		#[cfg(test)]
		audio_trace: None,
		#[cfg(test)]
		hold: None,
	};
	let config = start.config(moq_video::Output::Cpu, moq_watch::audio::Output::Pcm(outputs.format));
	let select = config.select.clone();
	let player = start.player(config)?;
	// Caught only once playback polls this: until then nothing would act on a signal, so it
	// keeps its default action.
	let aborted = Arc::new(std::sync::atomic::AtomicBool::new(false));
	let signal_aborted = aborted.clone();
	let mut signals = moq_relay::shutdown::Signals::new()?;
	let stop = async {
		signals.recv().await;
		signal_aborted.store(true, std::sync::atomic::Ordering::Release);
		Ok(())
	};
	record(player, select, outputs, monitor, feedback, network, stop, aborted).await
}

/// The files to write, each `None` unless asked for.
struct Outputs {
	video: Option<PathBuf>,
	audio: Option<PathBuf>,
	metrics: Option<PathBuf>,
	/// The PCM the player mixes, which the audio file holds.
	format: moq_watch::audio::Format,
	/// When playback started, before the player did.
	start: Instant,
	/// Optional test diagnostics for every block handed to the WAV writer.
	#[cfg(test)]
	audio_trace: Option<AudioTrace>,
	/// Holds the writer thread back until its sender drops, as a slow disk would.
	#[cfg(test)]
	hold: Option<std::sync::mpsc::Receiver<()>>,
}

/// Write what `player` plays of what `select` keeps to `outputs` until it ends or `stop`
/// resolves, failing once they are finished if it was cut short or `stop` failed.
///
/// `stop` is the caller's because a signal reaches every listener in the process, and tests
/// share one.
#[expect(
	clippy::too_many_arguments,
	reason = "the playback loop keeps its independent IO handles explicit"
)]
async fn record(
	player: moq_watch::Player,
	select: moq_mux::select::Broadcast,
	outputs: Outputs,
	monitor: Option<moq_tokio::connection::Monitor>,
	feedback: &mut Feedback,
	mut network: tokio::task::JoinSet<anyhow::Result<()>>,
	stop: impl Future<Output = anyhow::Result<()>>,
	aborted: Arc<std::sync::atomic::AtomicBool>,
) -> anyhow::Result<()> {
	let Outputs {
		video,
		audio,
		metrics,
		format,
		start,
		#[cfg(test)]
		audio_trace,
		#[cfg(test)]
		hold,
	} = outputs;
	let mut frames = video.is_some().then(|| player.frames());
	let (mut pcm, audio) = match (&audio, player.pcm()) {
		(Some(path), Some(pcm)) => {
			let channels = u16::try_from(format.layout.channels()).context("too many channels")?;
			let file = AudioFile {
				writer: wav::Writer::new(create(path)?, channels)?,
				next: 0,
				start: Stamp {
					wall: unix_ms(wall_at(pcm.start())),
					at: ms(pcm.start().saturating_duration_since(start)),
				},
				channels,
				#[cfg(test)]
				trace: audio_trace,
			};
			(Some(pcm), Some(file))
		}
		(Some(_), None) => anyhow::bail!("--output-audio needs audio in the selection"),
		(None, _) => (None, None),
	};
	let writers = Writers {
		video: video.map(Video::Pending),
		audio,
		metrics: metrics
			.as_deref()
			.map(|path| {
				let mut writer = metrics::Writer::create(path, "play")?;
				writer.set_monitor(monitor.clone());
				Ok::<_, anyhow::Error>(writer)
			})
			.transpose()?,
	};
	let (writes, queued) = tokio::sync::mpsc::channel(QUEUE);
	let writing = tokio::task::spawn_blocking(move || {
		#[cfg(test)]
		if let Some(hold) = hold {
			let _ = hold.recv();
		}
		writers.run(queued)
	});

	let manifest = Manifest {
		moq: env!("CARGO_PKG_VERSION"),
		implementation: moq_net::IMPLEMENTATION,
		start: unix_ms(wall_at(start)),
		..Default::default()
	};
	let mut presenting = Presenting {
		player: Some(player),
		frames: frames.take(),
		pcm: pcm.take(),
		writes,
		listing: Listing {
			select,
			catalog: None,
			rendition: None,
		},
		header: None,
		start,
		playing: Playing {
			manifest,
			monitor,
			transport: None,
		},
	};
	let result = presenting.run(feedback, &mut network, stop).await;

	// Ending the player ends its queues once they are read, so the files get everything it
	// had decoded, even when it failed.
	let drained = presenting.drain().await;
	let Playing {
		manifest, transport, ..
	} = presenting.playing;
	// The writer thread ends once this sender does.
	drop(presenting.writes);
	network.shutdown().await;
	let (mut writers, written) = writing.await.context("the file writer panicked")?;
	let status = if written.is_err() || result.is_err() || drained.is_err() {
		"error"
	} else if aborted.load(std::sync::atomic::Ordering::Acquire) {
		"aborted"
	} else {
		"ok"
	};
	if let Some(metrics) = &mut writers.metrics {
		metrics.set_transport(transport);
	}
	// A failed playback still finishes what it wrote, so the files say how far it got.
	let finished = tokio::task::spawn_blocking(move || writers.finish(manifest, status))
		.await
		.context("the file writer panicked")?;
	// The writer's own error says why a write was refused.
	written.and(result).and(drained).and(finished)
}

/// The player and what it hands the writer thread.
struct Presenting {
	/// Taken to end playback, which ends the queues once they are read.
	player: Option<moq_watch::Player>,
	frames: Option<moq_watch::video::Frames>,
	pcm: Option<moq_watch::audio::Pcm>,
	writes: tokio::sync::mpsc::Sender<Queued>,
	listing: Listing,
	/// The Y4M header, decided by the first picture.
	header: Option<y4m::Header>,
	/// When playback started.
	start: Instant,
	playing: Playing,
}

/// What the summary says played and over what, noted while it does.
struct Playing {
	manifest: Manifest,
	monitor: Option<moq_tokio::connection::Monitor>,
	/// The last connection that was live, which may have closed by the time playback ends.
	transport: Option<metrics::Transport>,
}

impl Playing {
	fn update(&mut self, player: &moq_watch::Player) {
		self.manifest.update(player.stats(), player.catalog().as_deref());
		if let Some(transport) = self.monitor.as_ref().and_then(metrics::transport) {
			self.transport = Some(transport);
		}
	}
}

#[cfg(test)]
type AudioTrace = Arc<Mutex<Vec<AudioBlock>>>;

#[cfg(test)]
#[derive(Clone, Copy, Debug)]
struct AudioBlock {
	position: u64,
	frames: u64,
	skipped: u64,
}

/// What the publisher last listed, kept once it goes offline with pictures still queued.
struct Listing {
	/// Which of its renditions may play.
	select: moq_mux::select::Broadcast,
	catalog: Option<Arc<Catalog>>,
	/// The video rendition that played last.
	rendition: Option<String>,
}

impl Listing {
	fn update(&mut self, player: &moq_watch::Player) {
		self.catalog = player.catalog().or(self.catalog.take());
		if let Some(playing) = player.stats().video {
			self.rendition = Some(playing.rendition);
		}
	}

	/// The Y4M header for a file whose first picture is `first`.
	fn header(&self, first: moq_video::Size) -> anyhow::Result<y4m::Header> {
		let mut video = Default::default();
		if let Some(catalog) = &self.catalog {
			let mut catalog = Catalog::clone(catalog);
			// A publisher short of bandwidth disables a rendition only until it can afford it
			// again, so one disabled now may still play into this file.
			for config in catalog.video.renditions.values_mut() {
				config.enabled = true;
			}
			self.select.retain(&mut catalog);
			video = catalog.video;
		}
		let playing = self.rendition.as_ref().and_then(|name| video.renditions.get(name));
		let framerate = playing
			.and_then(|config| config.framerate)
			.and_then(|rate| moq_video::FrameRate::from_f64(rate).ok());
		let framerate = match framerate {
			Some(framerate) => framerate,
			None => {
				tracing::warn!("the catalog declares no framerate; the Y4M header says 30");
				moq_video::FrameRate::new(30, 1)?
			}
		};
		Ok(y4m::Header {
			size: canvas(first, &video, playing),
			framerate,
		})
	}
}

/// The size every picture is scaled to: the largest rendition `playing` may switch to, as
/// playback usually starts below it, or the `first` picture if that is larger.
fn canvas(first: moq_video::Size, video: &hang::catalog::Video, playing: Option<&VideoConfig>) -> moq_video::Size {
	// Bandwidth only switches within a preference: one below is a fallback, or turned the other way.
	let reachable = |config: &&VideoConfig| playing.is_none_or(|playing| playing.preference == config.preference);
	let side = |side: Option<u32>| {
		// 4:2:0 needs even sides, and a catalog can claim any.
		side.map(|side| side & !1)
			.filter(|side| (2..=y4m::MAX_SIDE).contains(side))
	};
	let shape = Orientation::of(first.width, first.height);
	// Of equal areas, the one turned like the first picture.
	let rank = |size: moq_video::Size| (size.pixels(), Orientation::of(size.width, size.height) == shape);
	video
		.renditions
		.values()
		.filter(reachable)
		.filter_map(|config| {
			Some(moq_video::Size::new(
				side(config.coded_width)?,
				side(config.coded_height)?,
			))
		})
		.fold(first, |best, size| if rank(size) > rank(best) { size } else { best })
}

impl Presenting {
	/// Play until the broadcast finishes, playback fails, or `stop` resolves. A broadcast that
	/// finished after a track was cut short is a failure too.
	async fn run(
		&mut self,
		feedback: &mut Feedback,
		network: &mut tokio::task::JoinSet<anyhow::Result<()>>,
		stop: impl Future<Output = anyhow::Result<()>>,
	) -> anyhow::Result<()> {
		let mut stop = std::pin::pin!(stop);
		// The identity playing, and whether its catalog finished. Only that ends playback: a
		// publisher that drops without finishing may come back, as the player waits for it to.
		let mut identity: Option<moq_watch::Online> = None;
		let mut finished = false;
		let mut finishing: Option<tokio::task::JoinHandle<bool>> = None;
		let Self {
			player,
			frames,
			pcm,
			writes,
			listing,
			header,
			start,
			playing,
		} = self;
		let player = player.as_mut().expect("playing");
		let result = loop {
			tokio::select! {
				() = player.changed() => {
					let status = player.status();
					feedback.follow(&status);
					playing.update(player);
					listing.update(player);
					if status.is_over() {
						break ended(player);
					}
					match status {
						moq_watch::Status::Online(online) if identity.as_ref() != Some(&online) => {
							finished = false;
							if let Some(task) = finishing.replace(tokio::spawn(finishes(online.clone(), feedback.format))) {
								task.abort();
							}
							identity = Some(online);
						}
						// The identity that finished has played out what it sent.
						moq_watch::Status::Offline if finished => break ended(player),
						_ => {}
					}
				}
				done = async { finishing.as_mut().expect("guarded").await }, if finishing.is_some() => {
					finishing = None;
					finished = done.unwrap_or(false);
					if finished && matches!(player.status(), moq_watch::Status::Offline) {
						break ended(player);
					}
				}
				frame = async { frames.as_mut().expect("guarded").next().await }, if frames.is_some() => match frame {
					Some(frame) => {
						let stamp = Stamp::now(*start);
						let header = match *header {
							Some(header) => header,
							None => {
								// The picture can win the race against the change that names its rendition.
								playing.update(player);
								listing.update(player);
								match listing.header(frame.size()) {
									Ok(first) => *header.insert(first),
									Err(err) => break Err(err),
								}
							}
						};
						if writes.send(Queued::Picture { frame, stamp, header }).await.is_err() {
							break Ok(());
						}
					}
					None => break ended(player),
				},
				block = async { pcm.as_mut().expect("guarded").read().await }, if pcm.is_some() => {
					if let Some(block) = block && writes.send(Queued::Block(block)).await.is_err() {
						break Ok(());
					}
				}
				result = network.join_next(), if !network.is_empty() => {
					break match result {
						Some(Ok(result)) => result.context("MoQ transport failed"),
						Some(Err(error)) => Err(error).context("MoQ transport task failed"),
						None => Ok(()),
					}
					.and_then(|()| ended(player));
				},
				result = &mut stop => break result,
			}
		};
		if let Some(task) = finishing {
			task.abort();
		}
		playing.update(player);
		result
	}

	/// End the player, and hand over everything it still had queued.
	async fn drain(&mut self) -> anyhow::Result<()> {
		drop(self.player.take());
		if let Some(frames) = &mut self.frames {
			while let Some(frame) = frames.next().await {
				let stamp = Stamp::now(self.start);
				let header = match self.header {
					Some(header) => header,
					None => *self.header.insert(self.listing.header(frame.size())?),
				};
				if self
					.writes
					.send(Queued::Picture { frame, stamp, header })
					.await
					.is_err()
				{
					return Ok(());
				}
			}
		}
		if let Some(pcm) = &mut self.pcm {
			while let Some(block) = pcm.read().await {
				if self.writes.send(Queued::Block(block)).await.is_err() {
					return Ok(());
				}
			}
		}
		Ok(())
	}
}

/// How playback ended: an error if it failed, or if the last publisher it played was cut short.
fn ended(player: &moq_watch::Player) -> anyhow::Result<()> {
	if let moq_watch::Status::Failed(err) = player.status() {
		return Err(err.into());
	}
	match player.failure() {
		Some(reason) => Err(anyhow::anyhow!(reason).context("playback was cut short")),
		None => Ok(()),
	}
}

/// `true` once `online`'s catalog finishes, which is how a publisher ends its broadcast, or
/// `false` once it ends any other way.
async fn finishes(online: moq_watch::Online, format: moq_mux::catalog::CatalogFormat) -> bool {
	let broadcast = online.source().broadcast();
	let Ok(mut catalog) = moq_mux::catalog::Consumer::<()>::new(&broadcast, format).await else {
		return false;
	};
	loop {
		match kio::wait(|waiter| moq_mux::catalog::Stream::poll_next(&mut catalog, waiter)).await {
			Ok(Some(_)) => {}
			Ok(None) => return true,
			Err(_) => return false,
		}
	}
}

impl Writers {
	/// Write everything sent until the sender is dropped or a write fails, handing the files
	/// back to be finished either way.
	fn run(mut self, mut queued: tokio::sync::mpsc::Receiver<Queued>) -> (Self, anyhow::Result<()>) {
		while let Some(write) = queued.blocking_recv() {
			let written = match write {
				Queued::Picture { frame, stamp, header } => self.picture(frame, stamp, header),
				Queued::Block(block) => self.block(block),
			};
			if written.is_err() {
				return (self, written);
			}
		}
		(self, Ok(()))
	}

	/// Write a presented picture, scaled to the file's size, and its metrics line.
	fn picture(&mut self, mut frame: moq_video::Frame, stamp: Stamp, header: y4m::Header) -> anyhow::Result<()> {
		let pts = frame.timestamp.as_micros().map_err(anyhow::Error::from)? as f64 / 1_000.0;
		let decoded = frame.size();
		if decoded != header.size {
			let mut config = moq_video::resize::Config::default();
			config.output = moq_video::Output::Cpu;
			frame = frame.resize(header.size, &config)?;
		}
		let picture = frame.surface.into_i420()?;
		let mut writer = match self.video.take().context("no video file")? {
			Video::Writing(writer) => writer,
			Video::Pending(path) => y4m::Writer::new(create(&path)?, header.framerate),
		};
		let written = writer.write(&picture);
		let index = writer.frames().saturating_sub(1);
		self.video = Some(Video::Writing(writer));
		written?;
		self.record(&Record::Frame {
			index,
			pts,
			wall: stamp.wall,
			at: stamp.at,
			width: decoded.width,
			height: decoded.height,
		})
	}

	/// Write a mixed block, padding any skip before it with silence.
	fn block(&mut self, block: moq_audio::bus::Block) -> anyhow::Result<()> {
		let audio = self.audio.as_mut().context("no audio file")?;
		let skipped = block.position.saturating_sub(audio.next);
		let frames = block.frames() as u64;
		#[cfg(test)]
		if let Some(trace) = &audio.trace {
			trace.lock().unwrap().push(AudioBlock {
				position: block.position,
				frames,
				skipped,
			});
		}
		audio.next = block.position + frames;
		audio.writer.silence(skipped)?;
		audio.writer.write(&block.data)
	}

	fn record(&mut self, record: &Record) -> anyhow::Result<()> {
		if let Some(metrics) = &mut self.metrics {
			metrics.record("frame", record)?;
		}
		Ok(())
	}

	/// Finish every file, ending the metrics with the manifest.
	fn finish(mut self, mut manifest: Manifest, status: &'static str) -> anyhow::Result<()> {
		let mut result = Ok(());
		if let Some(Video::Writing(writer)) = self.video.take() {
			manifest.video.get_or_insert_default().frames = Some(writer.frames());
			if let Err(error) = writer.finish() {
				result = Err(error);
			}
		}
		if let Some(audio) = self.audio.take() {
			let entry = manifest.audio.get_or_insert_default();
			entry.frames = Some(audio.writer.frames());
			entry.sample_rate = Some(wav::SAMPLE_RATE);
			entry.start = Some(audio.start.wall);
			entry.at = Some(audio.start.at);
			entry.channels = Some(audio.channels.into());
			if let Err(error) = audio.writer.finish() {
				result = result.and(Err(error));
			}
		}
		if let Some(mut metrics) = self.metrics.take() {
			// Keep media metadata in the shared schema context. The summary payload is
			// intentionally small so every command has the same envelope shape.
			metrics.set_media(&manifest);
			let status = if result.is_err() { "error" } else { status };
			result = result.and(metrics.finish_with(status, "summary", &Summary { status }));
		}
		result
	}
}

#[cfg(test)]
mod test;
