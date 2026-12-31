//! `import raw` and `import testsrc`: paces Y4M pictures and WAV samples, or a generated
//! pattern and beep, into the encoders in real time, as a camera and microphone would deliver
//! them, with no device.
//!
//! Both media start at one instant, so the source's own A/V alignment reaches the wire: picture
//! `n` is due `n` frame intervals after it, and a file's sample count runs from it. The beep
//! follows the broadcast's clock instead, as a microphone's samples do, so it stays with the
//! pictures for as long as the pattern runs.

use std::fs::File;
use std::io::BufReader;
use std::path::Path;
use std::sync::Arc;
use std::time::Duration;

use anyhow::Context;
use kio::clock::{Instant, Wall};
use serde::Serialize;

use super::testsrc::{self, Tone};
use super::{Mode, RawArgs, TestsrcArgs};
use crate::metrics;
use crate::{wav, y4m};

/// How much audio each write carries: one Opus frame.
const AUDIO_BLOCK: Duration = Duration::from_millis(20);

/// The media an `import raw` or `import testsrc` paces, opened and checked before anything is
/// published.
pub(crate) struct Files {
	video: Option<Video>,
	audio: Option<Audio>,
	/// Start only once a subscriber wants a track, rather than at once.
	demand: bool,
	metrics: Option<metrics::Writer>,
	lifecycle: metrics::Lifecycle,
}

impl Files {
	pub(crate) fn metrics_lifecycle(&self) -> metrics::Lifecycle {
		self.lifecycle.clone()
	}
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct Start {
	/// Presentation timestamp of the first sample and picture, in milliseconds.
	pts: f64,
	/// Unix milliseconds at PTS zero, absent when the host has no wall clock.
	#[serde(skip_serializing_if = "Option::is_none")]
	clock: Option<f64>,
}

/// Where in a source the next picture or block of samples is, once it is due.
#[derive(Clone, Copy)]
pub(super) struct Slot {
	/// The pictures or sample frames before it.
	pub index: u64,
	/// Its time from the start.
	pub elapsed: Duration,
	/// What it is stamped on the broadcast's clock.
	pub timestamp: moq_net::Timestamp,
	/// The time `timestamp` names on the wall clock the catalog advertises.
	pub wall: Wall,
}

/// The one timeline both media are paced on.
struct Pace {
	start: Instant,
	clock: moq_mux::Clock,
}

impl Pace {
	/// Start now, stamping media on `clock`.
	fn start(clock: moq_mux::Clock) -> Self {
		Self {
			start: Instant::now(),
			clock,
		}
	}

	/// The newest item due by now.
	fn due(&self, num: u32, den: u32) -> u64 {
		let elapsed = Instant::now().saturating_duration_since(self.start);
		let items = elapsed.as_nanos() * u128::from(num) / (u128::from(den) * 1_000_000_000);
		u64::try_from(items).unwrap_or(u64::MAX)
	}

	/// Sleep until item `index` of a source with `num / den` of them a second is due, or return
	/// `None` once stopped.
	async fn until(&self, index: u64, num: u32, den: u32, stop: &moq_mux::Stop) -> anyhow::Result<Option<Slot>> {
		let nanos = u128::from(index) * u128::from(den) * 1_000_000_000 / u128::from(num);
		let elapsed = Duration::from_nanos(u64::try_from(nanos).context("the source ran too long")?);
		let at = self.start.saturating_add(elapsed);
		if crate::moq::until_stopped(stop, kio::clock::sleep_until(at))
			.await
			.is_none()
		{
			return Ok(None);
		}
		let timestamp = self.clock.capture(at)?;
		// A host with no wall clock set advertises none, and still reads one.
		let wall = match self.clock.wall() {
			Some(_) => self.clock.wall_clock(timestamp)?,
			None => kio::clock::wall(),
		};
		Ok(Some(Slot {
			index,
			elapsed,
			timestamp,
			wall,
		}))
	}
}

/// Where the pictures come from.
enum Pictures {
	File {
		reader: y4m::Reader<BufReader<File>>,
		/// Start over at the end rather than finish.
		looping: bool,
	},
	Test(testsrc::Pictures),
}

impl Pictures {
	fn size(&self) -> moq_video::Size {
		match self {
			Self::File { reader, .. } => reader.header().size,
			Self::Test(pictures) => pictures.size(),
		}
	}

	fn framerate(&self) -> moq_video::FrameRate {
		match self {
			Self::File { reader, .. } => reader.header().framerate,
			Self::Test(pictures) => pictures.framerate(),
		}
	}

	/// The picture for `slot`, or `None` at the end.
	fn next(&mut self, slot: Slot) -> anyhow::Result<Option<moq_video::I420>> {
		match self {
			Self::File { reader, looping } => match reader.next()? {
				None if *looping => {
					reader.rewind()?;
					reader.next()?.context("the Y4M file holds no pictures").map(Some)
				}
				picture => Ok(picture),
			},
			Self::Test(pictures) => pictures.next(slot),
		}
	}
}

/// Where the samples come from.
enum Samples {
	File {
		reader: wav::Reader<BufReader<File>>,
		/// Start over at the end rather than finish.
		looping: bool,
	},
	Test(Tone),
}

impl Samples {
	fn header(&self) -> wav::Header {
		match self {
			Self::File { reader, .. } => reader.header(),
			Self::Test(_) => Tone::HEADER,
		}
	}

	/// Up to `frames` sample frames from `slot`, or `None` at the end.
	fn next(&mut self, slot: Slot, frames: usize) -> anyhow::Result<Option<bytes::Bytes>> {
		match self {
			Self::File { reader, looping } => match reader.next(frames)? {
				None if *looping => {
					reader.rewind()?;
					reader.next(frames)?.context("the WAV file holds no samples").map(Some)
				}
				samples => Ok(samples),
			},
			Self::Test(tone) => Ok(tone.next(slot, frames)),
		}
	}
}

struct Video {
	source: Pictures,
	options: moq_video::encode::Options,
	/// Smaller renditions, smallest first, each encoding below the next.
	renditions: Vec<moq_video::encode::Rendition>,
}

struct Audio {
	source: Samples,
	options: moq_audio::encode::Options,
	/// Encode only while watched.
	on_demand: bool,
}

impl Files {
	/// Open the files `args` name, refusing a header the encoders can't take. The metrics report
	/// how `lifecycle` ended.
	pub(crate) fn open(
		args: &RawArgs,
		bandwidth: moq_net::bandwidth::Allocator,
		lifecycle: metrics::Lifecycle,
	) -> anyhow::Result<Self> {
		let video = args
			.video_file
			.as_deref()
			.map(|path| Video::open(path, args, bandwidth.clone()))
			.transpose()?;
		let audio = args
			.audio_file
			.as_deref()
			.map(|path| Audio::open(path, args, bandwidth))
			.transpose()?;
		anyhow::ensure!(video.is_some() || audio.is_some(), "nothing to import");
		let metrics = args
			.metrics
			.as_deref()
			.map(|path| {
				let mut writer = metrics::Writer::create(path, "import")?;
				writer.set_lifecycle(lifecycle.clone());
				anyhow::Ok(writer)
			})
			.transpose()?;
		Ok(Self {
			video,
			audio,
			demand: args.demand.unwrap_or_default(),
			metrics,
			lifecycle,
		})
	}

	/// Generate the test pattern and beep `args` describe.
	pub(crate) fn testsrc(args: &TestsrcArgs, bandwidth: moq_net::bandwidth::Allocator) -> anyhow::Result<Self> {
		let source = Pictures::Test(testsrc::Pictures::new(args)?);
		let mut config = config(&source);
		#[cfg(test)]
		if crate::integration::PROGRESS.try_with(|_| ()).is_ok() {
			// Each picture advances the test clock. Use a synchronous, non-dropping encoder.
			config.backend = moq_video::encode::Backend::Software;
			config.frame_drops = moq_video::encode::FrameDrops::Never;
		}
		config.bitrate = args.bitrate.map(moq_net::bandwidth::Rate::from_bps);
		let video = Video::new(source, config, args.demand.unwrap_or_default(), bandwidth.clone());
		let audio = (args.audio != Mode::Off).then(|| {
			let mut audio = Audio::new(Samples::Test(Tone::new(args)), bandwidth);
			audio.on_demand = args.audio == Mode::Demand;
			audio
		});
		Ok(Self {
			video: Some(video),
			audio,
			demand: args.demand.unwrap_or_default(),
			metrics: None,
			lifecycle: Default::default(),
		})
	}

	/// Publish both media onto `broadcast` until they end, if they do, or `stop`,
	/// releasing `gate` once every track is registered.
	///
	/// Returns what keeps the finished tracks published, for the caller to linger with.
	pub(crate) async fn run(
		self,
		broadcast: &moq_net::broadcast::Producer,
		catalog: &moq_mux::catalog::Producer,
		stop: &moq_mux::Stop,
		gate: moq_mux::catalog::Reserved,
	) -> anyhow::Result<(Finished, Option<metrics::Writer>)> {
		let Self {
			video,
			audio,
			demand,
			mut metrics,
			lifecycle: _,
		} = self;
		let result = async {
			let mut ladder = match video {
				Some(video) => Some(video.publish(broadcast, catalog).await?),
				None => None,
			};
			let mut speaker = match audio {
				Some(audio) => Some(audio.publish(broadcast, catalog)?),
				None => None,
			};
			drop(gate);

			let demands: Vec<_> = (ladder.iter().flat_map(Ladder::demands))
				.chain(speaker.iter().map(|audio| audio.producer.demand()))
				.collect();
			let started = !demand || crate::moq::until_stopped(stop, wanted(demands)).await.is_some();
			if started {
				// Read once both are published, so the start is the same for each and after PTS zero.
				let pace = Pace::start(catalog.clock());
				if let Some(metrics) = &mut metrics {
					let start = Start {
						pts: pace.clock.capture(pace.start)?.as_micros()? as f64 / 1_000.0,
						clock: pace
							.clock
							.wall()
							.as_ref()
							.and_then(crate::moq::zero_micros)
							.map(|micros| micros as f64 / 1_000.0),
					};
					metrics
						.record("start", &start)
						.context("failed to write playback metrics")?;
				}
				let video = async {
					match &mut ladder {
						Some(ladder) => ladder.run(&pace, stop).await,
						None => Ok(()),
					}
				};
				let audio = async {
					match &mut speaker {
						Some(audio) => audio.run(&pace, stop).await,
						None => Ok(()),
					}
				};
				// Either failing fails the whole: a medium that stopped is no source to keep publishing.
				tokio::try_join!(video, audio)?;
			}

			let mut finished = Finished::default();
			if let Some(ladder) = ladder {
				for producer in ladder.producers {
					if let Some(hold) = producer.finish(None).await? {
						finished.video.push(hold);
					}
				}
			}
			if let Some(audio) = speaker {
				finished.audio = audio.producer.finish()?;
			}
			#[cfg(test)]
			crate::integration::progress(|state| state.flushed = true);
			Ok(finished)
		}
		.await;

		match result {
			Ok(finished) => Ok((finished, metrics)),
			Err(error) => {
				if let Some(mut metrics) = metrics {
					let _ = metrics.finish("error");
				}
				Err(error)
			}
		}
	}
}

/// Resolve once any of `demands` is wanted. Never, once every track closed: the publish ends
/// some other way then.
async fn wanted(mut demands: Vec<moq_net::track::Demand>) {
	kio::wait(|waiter| {
		for demand in &mut demands {
			// Drained to pending or closed, which arms `waiter` for the next change.
			while let std::task::Poll::Ready(Ok(_)) = demand.poll_wanted_changed(waiter) {}
			if demand.wanted() {
				return std::task::Poll::Ready(());
			}
		}
		std::task::Poll::Pending
	})
	.await
}

/// The finished tracks, kept published until dropped.
#[derive(Default)]
pub(crate) struct Finished {
	video: Vec<moq_mux::Hold>,
	audio: Option<moq_mux::Hold>,
}

/// Read one item from a source on a blocking thread, handing the source back with it.
async fn blocking<R: Send + 'static, T: Send + 'static>(
	reader: R,
	read: impl FnOnce(&mut R) -> anyhow::Result<T> + Send + 'static,
) -> anyhow::Result<(R, T)> {
	tokio::task::spawn_blocking(move || {
		let mut reader = reader;
		let read = read(&mut reader)?;
		Ok((reader, read))
	})
	.await
	.context("the source panicked")?
}

/// The encoder for `source`'s pictures, at their own size and rate.
fn config(source: &Pictures) -> moq_video::encode::Config {
	let size = source.size();
	moq_video::encode::Config::new(size.width, size.height, source.framerate())
}

impl Video {
	fn open(path: &Path, args: &RawArgs, bandwidth: moq_net::bandwidth::Allocator) -> anyhow::Result<Self> {
		let file = File::open(path).with_context(|| format!("failed to open {}", path.display()))?;
		let reader =
			y4m::Reader::new(BufReader::new(file)).with_context(|| format!("failed to read {}", path.display()))?;
		let source = Pictures::File {
			reader,
			looping: args.looping.unwrap_or_default(),
		};
		let mut config = config(&source);
		config.bitrate = args.encode.bitrate.map(moq_net::bandwidth::Rate::from_bps);
		config.codec = args.encode.codec.into();
		config.backend = args.encode.backend();
		config.device = crate::device(&args.encode.vaapi_device, &args.encode.v4l2_encoder);
		let mut video = Self::new(source, config, args.demand.unwrap_or_default(), bandwidth);
		video.renditions = args.encode.renditions.clone();
		video.renditions.sort_by(|a, b| a.scale().total_cmp(&b.scale()));
		Ok(video)
	}

	/// Encode `source` as `config` says, at that one size.
	fn new(
		source: Pictures,
		config: moq_video::encode::Config,
		demand: bool,
		bandwidth: moq_net::bandwidth::Allocator,
	) -> Self {
		let mut options = moq_video::encode::Options::new(config);
		options.bandwidth = bandwidth;
		// Every rendition keeps the recent past unless `--demand` is set.
		options.retain = !demand;
		Self {
			source,
			options,
			renditions: Vec::new(),
		}
	}

	/// Open an encoder per rendition, smallest first, and publish their tracks.
	async fn publish(
		self,
		broadcast: &moq_net::broadcast::Producer,
		catalog: &moq_mux::catalog::Producer,
	) -> anyhow::Result<Ladder> {
		let Self {
			source,
			options,
			renditions,
		} = self;
		let mut producers: Vec<moq_video::encode::Producer> = Vec::with_capacity(renditions.len() + 1);
		let rungs = renditions.iter().map(Some).chain(std::iter::once(None));
		for rendition in rungs {
			let mut rung = options.clone();
			if let Some(rendition) = rendition {
				rung.config = rendition.config(&options.config)?;
				rung.track = Some(rendition.track());
			}
			rung.lower = producers.last().map(moq_video::encode::Producer::rung);
			let producer = moq_video::encode::Producer::new(broadcast, catalog.clone(), rung)
				.await
				.context("failed to open the video encoder")?;
			if let Some(name) = producer.name() {
				match source {
					Pictures::File { .. } => tracing::info!(encoder = name, "encoding the video file"),
					Pictures::Test(_) => tracing::info!(encoder = name, "encoding the test pattern"),
				}
			}
			producers.push(producer);
		}
		Ok(Ladder {
			source: Some(source),
			producers,
		})
	}
}

/// The pictures and the encoders they feed.
struct Ladder {
	/// Taken while a blocking read holds it.
	source: Option<Pictures>,
	/// Smallest rendition first, the source's size last.
	producers: Vec<moq_video::encode::Producer>,
}

impl Ladder {
	fn demands(&self) -> impl Iterator<Item = moq_net::track::Demand> + '_ {
		self.producers.iter().map(moq_video::encode::Producer::demand)
	}

	async fn run(&mut self, pace: &Pace, stop: &moq_mux::Stop) -> anyhow::Result<()> {
		let source = self.source.as_ref().context("the source is held")?;
		let live = matches!(source, Pictures::Test(_));
		let framerate = source.framerate();
		let (num, den) = (framerate.numerator(), framerate.denominator());
		let mut index = 0;
		loop {
			let Some(slot) = pace.until(index, num, den, stop).await? else {
				return Ok(());
			};
			let source = self.source.take().context("the source is held")?;
			let (source, picture) = blocking(source, move |source| source.next(slot)).await?;
			self.source = Some(source);
			let Some(picture) = picture else {
				return Ok(());
			};
			let surface = moq_video::Surface::I420(picture);
			let frame = Arc::new(moq_video::Frame::new(slot.timestamp, surface));
			for producer in &mut self.producers {
				producer.write(frame.clone()).await?;
			}
			index += 1;
			#[cfg(test)]
			crate::integration::progress(|state| state.encoded = index);
			// A generated picture is skipped once a newer one is due, as a camera's would be, so an
			// encoder too slow for the rate lowers it instead of falling ever further behind.
			if live {
				index = index.max(pace.due(num, den));
			}
		}
	}
}

impl Audio {
	fn open(path: &Path, args: &RawArgs, bandwidth: moq_net::bandwidth::Allocator) -> anyhow::Result<Self> {
		let file = File::open(path).with_context(|| format!("failed to open {}", path.display()))?;
		let reader =
			wav::Reader::new(BufReader::new(file)).with_context(|| format!("failed to read {}", path.display()))?;
		let source = Samples::File {
			reader,
			looping: args.looping.unwrap_or_default(),
		};
		let mut audio = Self::new(source, bandwidth);
		audio.options.config.kind = Some(args.audio_kind.into());
		audio.options.config.bitrate = args
			.encode
			.audio_bitrate
			.map(|bps| moq_net::bandwidth::Rate::from_bps(bps.into()));
		Ok(audio)
	}

	/// Encode `source` for the whole publish, as music: a voice encode stops sending through
	/// silence, which a test clip has on purpose.
	fn new(source: Samples, bandwidth: moq_net::bandwidth::Allocator) -> Self {
		let mut options = moq_audio::encode::Options::default();
		options.config =
			moq_audio::encode::Config::from_input(moq_audio::encode::Codec::default(), &source.header().input());
		options.config.kind = Some(moq_audio::encode::Kind::Music);
		options.bandwidth = bandwidth;
		options.clock = Some(match source {
			Samples::File { .. } => moq_audio::encode::Clock::Samples,
			Samples::Test(_) => moq_audio::encode::Clock::Host,
		});
		Self {
			source,
			options,
			on_demand: false,
		}
	}

	fn publish(
		self,
		broadcast: &moq_net::broadcast::Producer,
		catalog: &moq_mux::catalog::Producer,
	) -> anyhow::Result<Speaker> {
		let input = self.source.header().input();
		let producer = moq_audio::encode::Producer::new(broadcast, catalog.clone(), input, &self.options)
			.context("failed to open the audio encoder")?;
		// Claimed beside the producer, as a device capture's is, so video's grant leaves room.
		let reservation = self.options.bandwidth.reserve(&producer.demand(), producer.bitrate());
		Ok(Speaker {
			source: Some(self.source),
			producer,
			on_demand: self.on_demand,
			_reservation: reservation,
		})
	}
}

/// The samples and the encoder they feed.
struct Speaker {
	/// Taken while a blocking read holds it.
	source: Option<Samples>,
	producer: moq_audio::encode::Producer,
	/// Encode only while watched.
	on_demand: bool,
	/// Audio's share of the connection, held while it publishes.
	_reservation: moq_net::bandwidth::Reservation,
}

impl Speaker {
	async fn run(&mut self, pace: &Pace, stop: &moq_mux::Stop) -> anyhow::Result<()> {
		let block = (u64::from(wav::SAMPLE_RATE) * AUDIO_BLOCK.as_millis() as u64 / 1000) as usize;
		let demand = self.producer.demand();
		// Sample frames paced so far, which is where the next block sounds.
		let mut index: u64 = 0;
		let mut encoding = false;
		loop {
			let Some(slot) = pace.until(index, wav::SAMPLE_RATE, 1, stop).await? else {
				return Ok(());
			};
			let source = self.source.take().context("the source is held")?;
			let (source, samples) = blocking(source, move |source| source.next(slot, block)).await?;
			let frame_len = source.header().frame_len();
			self.source = Some(source);
			let Some(samples) = samples else {
				return Ok(());
			};
			index += (samples.len() / frame_len) as u64;
			if !self.on_demand || demand.wanted() {
				self.producer.write(&moq_audio::Frame::new(slot.timestamp, samples))?;
				encoding = true;
			} else if std::mem::take(&mut encoding) {
				// Declares the pause, and stamps the next block written afresh.
				self.producer.discontinuity()?;
			}
			#[cfg(test)]
			crate::integration::progress(|state| state.captured = index);
		}
	}
}

#[cfg(test)]
mod test;
