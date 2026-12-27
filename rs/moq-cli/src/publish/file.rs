//! `import raw --video-file` / `--audio-file`: paces Y4M pictures and WAV samples into the
//! encoders in real time, as a camera and microphone would deliver them, with no device.
//!
//! Both media start at one instant, so the file's own A/V alignment reaches the wire: picture
//! `n` is stamped `n` frame intervals after it, and the audio's sample count runs from it.
//! `--metrics` records that instant as playback starts, for a benchmark to time against live.

use std::fs::File;
use std::io::{BufReader, Write};
use std::path::Path;
use std::sync::Arc;
use std::time::Duration;

use anyhow::Context;
use kio::clock::Instant;
use serde::Serialize;

use super::RawArgs;
use crate::{wav, y4m};

/// How much audio each write carries: one Opus frame.
const AUDIO_BLOCK: Duration = Duration::from_millis(20);

/// One `--metrics` line.
#[derive(Serialize)]
#[serde(tag = "type", rename_all = "snake_case")]
enum Record {
	/// The files started playing.
	Start {
		/// Where the first picture and sample land on the broadcast's timeline, in microseconds.
		pts: u64,
		/// The wall-clock time of the broadcast's PTS zero, in microseconds since the Unix epoch.
		/// Absent when the host's wall clock was unset.
		#[serde(skip_serializing_if = "Option::is_none")]
		clock: Option<u64>,
	},
}

impl Record {
	/// Write this as one line, whole and at once, so whoever follows the file sees it now.
	fn write(&self, metrics: &mut File) -> anyhow::Result<()> {
		let mut line = serde_json::to_vec(self)?;
		line.push(b'\n');
		metrics.write_all(&line)?;
		metrics.flush()?;
		Ok(())
	}
}

/// The files an `import raw` reads, opened and checked before anything is published.
pub(crate) struct Files {
	video: Option<Video>,
	audio: Option<Audio>,
	/// Start reading only once a subscriber wants a track, rather than at once.
	demand: bool,
	/// Start over at the end rather than finish.
	looping: bool,
	/// Where to record that playback started.
	metrics: Option<File>,
}

struct Video {
	reader: y4m::Reader<BufReader<File>>,
	options: moq_video::encode::Options,
	/// Smaller renditions, smallest first, each encoding below the next.
	renditions: Vec<moq_video::encode::Rendition>,
}

struct Audio {
	reader: wav::Reader<BufReader<File>>,
	options: moq_audio::encode::Options,
}

impl Files {
	/// Open the files `args` name, refusing a header the encoders can't take.
	pub(crate) fn open(args: &RawArgs, bandwidth: moq_net::bandwidth::Allocator) -> anyhow::Result<Self> {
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
		// Last, so a refused input leaves the metrics of an earlier run alone.
		let metrics = args
			.metrics
			.as_deref()
			.map(|path| File::create(path).with_context(|| format!("failed to create {}", path.display())))
			.transpose()?;
		Ok(Self {
			video,
			audio,
			demand: args.demand,
			looping: args.looping,
			metrics,
		})
	}

	/// Publish both files onto `broadcast` until they end (or forever, looping), or `stop`,
	/// releasing `gate` once every track is registered.
	///
	/// Returns what keeps the finished tracks published, for the caller to linger with.
	pub(crate) async fn run(
		self,
		broadcast: &moq_net::broadcast::Producer,
		catalog: &moq_mux::catalog::Producer,
		stop: &moq_mux::Stop,
		gate: moq_mux::catalog::Reserved,
	) -> anyhow::Result<Finished> {
		let Self {
			video,
			audio,
			demand,
			looping,
			metrics,
		} = self;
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
			let start = Instant::now();
			let clock = catalog.clock();
			if let Some(mut metrics) = metrics {
				let record = Record::Start {
					pts: clock.capture(start)?.as_micros()? as u64,
					clock: clock.wall().as_ref().and_then(crate::moq::zero_micros),
				};
				record.write(&mut metrics).context("failed to write the metrics")?;
			}
			let video = async {
				match &mut ladder {
					Some(ladder) => ladder.run(start, &clock, looping, stop).await,
					None => Ok(()),
				}
			};
			let audio = async {
				match &mut speaker {
					Some(audio) => audio.run(start, &clock, looping, stop).await,
					None => Ok(()),
				}
			};
			// Either failing fails the whole: a file that stopped is no source to keep publishing.
			tokio::try_join!(video, audio)?;
		}

		let mut finished = Finished::default();
		if let Some(ladder) = ladder {
			for producer in ladder.producers {
				finished.video.push(producer.finish().await?);
			}
		}
		if let Some(audio) = speaker {
			finished.audio = Some(audio.producer.finish()?);
		}
		Ok(finished)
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
	video: Vec<moq_video::encode::Finished>,
	audio: Option<moq_audio::encode::Finished>,
}

/// Read one item from a file on a blocking thread, handing the reader back with it.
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
	.context("the file reader panicked")?
}

/// Sleep until `at`, or return `false` once stopped.
async fn until(at: Instant, stop: &moq_mux::Stop) -> bool {
	crate::moq::until_stopped(stop, kio::clock::sleep_until(at))
		.await
		.is_some()
}

impl Video {
	fn open(path: &Path, args: &RawArgs, bandwidth: moq_net::bandwidth::Allocator) -> anyhow::Result<Self> {
		let file = File::open(path).with_context(|| format!("failed to open {}", path.display()))?;
		let reader =
			y4m::Reader::new(BufReader::new(file)).with_context(|| format!("failed to read {}", path.display()))?;
		let header = reader.header();
		let mut config = moq_video::encode::Config::new(header.size.width, header.size.height, header.framerate);
		config.bitrate = args.encode.bitrate.map(moq_net::bandwidth::Rate::from_bps);
		config.codec = args.encode.codec.into();
		config.backend = args.encode.backend();
		config.device = crate::device(&args.encode.vaapi_device, &args.encode.v4l2_encoder);
		let mut options = moq_video::encode::Options::new(config);
		options.bandwidth = bandwidth;
		// Every rendition keeps the recent past unless `--demand` is set.
		options.retain = !args.demand;
		let mut renditions = args.encode.renditions.clone();
		renditions.sort_by(|a, b| a.scale().total_cmp(&b.scale()));
		Ok(Self {
			reader,
			options,
			renditions,
		})
	}

	/// Open an encoder per rendition, smallest first, and publish their tracks.
	async fn publish(
		self,
		broadcast: &moq_net::broadcast::Producer,
		catalog: &moq_mux::catalog::Producer,
	) -> anyhow::Result<Ladder> {
		let Self {
			reader,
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
				tracing::info!(encoder = name, "encoding the video file");
			}
			producers.push(producer);
		}
		Ok(Ladder {
			reader: Some(reader),
			producers,
		})
	}
}

/// The video file and the encoders it feeds.
struct Ladder {
	/// Taken while a blocking read holds it.
	reader: Option<y4m::Reader<BufReader<File>>>,
	/// Smallest rendition first, the file's size last.
	producers: Vec<moq_video::encode::Producer>,
}

impl Ladder {
	fn demands(&self) -> impl Iterator<Item = moq_net::track::Demand> + '_ {
		self.producers.iter().map(moq_video::encode::Producer::demand)
	}

	async fn run(
		&mut self,
		start: Instant,
		clock: &moq_mux::Clock,
		looping: bool,
		stop: &moq_mux::Stop,
	) -> anyhow::Result<()> {
		let framerate = self.reader.as_ref().context("the reader is held")?.header().framerate;
		let (num, den) = (u64::from(framerate.numerator()), u64::from(framerate.denominator()));
		for index in 0u64.. {
			let reader = self.reader.take().context("the reader is held")?;
			let (reader, picture) = blocking(reader, move |reader| match reader.next()? {
				Some(picture) => Ok(Some(picture)),
				None if looping => {
					reader.rewind()?;
					reader.next()?.context("the Y4M file holds no pictures").map(Some)
				}
				None => Ok(None),
			})
			.await?;
			self.reader = Some(reader);
			let Some(picture) = picture else {
				return Ok(());
			};
			let nanos = u128::from(index) * u128::from(den) * 1_000_000_000 / u128::from(num);
			let at = start.saturating_add(Duration::from_nanos(
				u64::try_from(nanos).context("the video ran too long")?,
			));
			if !until(at, stop).await {
				return Ok(());
			}
			let timestamp = clock.capture(at)?;
			let frame = Arc::new(moq_video::Frame::new(timestamp, moq_video::Surface::I420(picture)));
			for producer in &mut self.producers {
				producer.write(frame.clone()).await?;
			}
		}
		Ok(())
	}
}

impl Audio {
	fn open(path: &Path, args: &RawArgs, bandwidth: moq_net::bandwidth::Allocator) -> anyhow::Result<Self> {
		let file = File::open(path).with_context(|| format!("failed to open {}", path.display()))?;
		let reader =
			wav::Reader::new(BufReader::new(file)).with_context(|| format!("failed to read {}", path.display()))?;
		let mut options = moq_audio::encode::Options::default();
		options.config =
			moq_audio::encode::Config::from_input(moq_audio::encode::Codec::default(), &reader.header().input());
		// Music by default: a voice encode stops sending through silence, which a test clip has
		// on purpose.
		options.config.kind = Some(args.audio_kind.into());
		options.config.bitrate = args
			.encode
			.audio_bitrate
			.map(|bps| moq_net::bandwidth::Rate::from_bps(bps.into()));
		options.bandwidth = bandwidth;
		options.clock = Some(moq_audio::encode::Clock::Samples);
		Ok(Self { reader, options })
	}

	fn publish(
		self,
		broadcast: &moq_net::broadcast::Producer,
		catalog: &moq_mux::catalog::Producer,
	) -> anyhow::Result<Speaker> {
		let input = self.reader.header().input();
		let producer = moq_audio::encode::Producer::new(broadcast, catalog.clone(), input, &self.options)
			.context("failed to open the audio encoder")?;
		// Claimed beside the producer, as a device capture's is, so video's grant leaves room.
		let reservation = self.options.bandwidth.reserve(&producer.demand(), producer.bitrate());
		Ok(Speaker {
			reader: Some(self.reader),
			producer,
			_reservation: reservation,
		})
	}
}

/// The audio file and the encoder it feeds.
struct Speaker {
	reader: Option<wav::Reader<BufReader<File>>>,
	producer: moq_audio::encode::Producer,
	/// Audio's share of the connection, held while it publishes.
	_reservation: moq_net::bandwidth::Reservation,
}

impl Speaker {
	async fn run(
		&mut self,
		start: Instant,
		clock: &moq_mux::Clock,
		looping: bool,
		stop: &moq_mux::Stop,
	) -> anyhow::Result<()> {
		let block = (u64::from(wav::SAMPLE_RATE) * AUDIO_BLOCK.as_millis() as u64 / 1000) as usize;
		// Sample frames handed to the encoder so far, which is where the next block sounds.
		let mut written: u64 = 0;
		loop {
			let reader = self.reader.take().context("the reader is held")?;
			let (reader, samples) = blocking(reader, move |reader| match reader.next(block)? {
				Some(samples) => Ok(Some(samples)),
				None if looping => {
					reader.rewind()?;
					reader.next(block)?.context("the WAV file holds no samples").map(Some)
				}
				None => Ok(None),
			})
			.await?;
			let frame_len = reader.header().frame_len();
			self.reader = Some(reader);
			let Some(samples) = samples else {
				return Ok(());
			};
			let nanos = u128::from(written) * 1_000_000_000 / u128::from(wav::SAMPLE_RATE);
			let at = start.saturating_add(Duration::from_nanos(
				u64::try_from(nanos).context("the audio ran too long")?,
			));
			if !until(at, stop).await {
				return Ok(());
			}
			// Only the first block's stamp counts: the sample count advances the rest.
			let timestamp = clock.capture(at)?;
			written += (samples.len() / frame_len) as u64;
			self.producer.write(&moq_audio::Frame::new(timestamp, samples))?;
		}
	}
}

#[cfg(test)]
mod test;
