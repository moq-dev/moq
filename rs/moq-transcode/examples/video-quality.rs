//! The codec half of the video-quality harness (`test/video-quality/`).
//!
//! Every mode reads and writes 8-bit 4:2:0 Y4M and decodes in software, so the
//! pictures scored never depend on the host's decoder. `run.py` scores them
//! with VMAF and grades the rows; see `test/video-quality/README.md`.
//!
//! - `encode` runs a clip through one encoder backend and decodes it back,
//!   writing the decoded frames beside the source frames they carry.
//! - `transcode` publishes a clip as a high-bitrate source broadcast, runs
//!   `moq_transcode` over it on one encoder backend, and decodes the source and
//!   every rung it advertises.
//! - `compare` measures, per frame, the source's own change and the change the
//!   distortion added to it, which the pop metric and scene-cut exclusion read.
//!
//! ```sh
//! cargo run --release -p moq-transcode --features openh264 --example video-quality -- \
//!     encode --input clip.y4m --output out/ --backend openh264
//! ```
#![expect(clippy::disallowed_methods, reason = "a harness tool reading and writing files")]

use std::collections::{BTreeSet, VecDeque};
use std::path::{Path, PathBuf};

use anyhow::Context;
use moq_mux::catalog::Stream as _;
use moq_mux::container::Container as _;
use moq_video::{FrameRate, I420, Size, Surface, decode, encode};

/// The source broadcast's cap over the default for its size, so a rung's loss is the
/// transcode's rather than the source's.
const SOURCE_BITRATE_SCALE: u64 = 4;

/// How far, in seconds, the source may run ahead of the slowest rung's output. The
/// transcoder's shared decode gives up on a group superseded by a second of media, so
/// pacing well inside that keeps every group, however slowly a rung encodes.
const LEAD: f64 = 0.5;

/// How long the source waits on a rung that decodes nothing new before admitting one
/// more frame anyway. A rung's encoder may skip a burst of frames longer than LEAD, and
/// only more source frames end it. One frame per wait cannot run a second ahead of a
/// rung that is merely slow, and a lost group fails the run regardless.
const IDLE: std::time::Duration = std::time::Duration::from_secs(1);

/// How long the transcoder may take to publish its ladder.
const LADDER: std::time::Duration = std::time::Duration::from_secs(60);

#[derive(usage_rs::Cli)]
#[usage(bin = "video-quality", unknown_flags = "error", args_override_self = false)]
struct Cli {
	#[usage(subcommand)]
	command: Command,
}

#[derive(usage_rs::Subcommands)]
enum Command {
	/// Encode a clip on one backend and decode it back in software.
	Encode(Encode),
	/// Transcode a clip through moq-transcode and decode the source and every rung.
	Transcode(Transcode),
	/// Per-frame luma change of a distorted copy against its reference.
	Compare(Compare),
}

#[derive(usage_rs::Args)]
#[usage(unknown_flags = "error", args_override_self = false)]
struct Encode {
	/// The source clip.
	#[usage(long)]
	input: PathBuf,
	/// The directory to write `decoded.y4m`, `reference.y4m`, and `frames.json` into.
	#[usage(long)]
	output: PathBuf,
	/// The encoder backend, by name (`openh264`, `nvenc`, `vaapi`, ...).
	#[usage(long)]
	backend: String,
	/// Brighten every other GoP's decoded luma by this many codes: a pop the grade
	/// must catch, for the harness's negative control.
	#[usage(long, default = "0")]
	step: u8,
}

#[derive(usage_rs::Args)]
#[usage(unknown_flags = "error", args_override_self = false)]
struct Transcode {
	/// The source clip.
	#[usage(long)]
	input: PathBuf,
	/// The directory to write the source and each rung into.
	#[usage(long)]
	output: PathBuf,
	/// The rung encoder backend, by name.
	#[usage(long)]
	backend: String,
	/// The transcoder's source decoder backend, by name.
	#[usage(long, default = "openh264")]
	decoder: String,
}

#[derive(usage_rs::Args)]
#[usage(unknown_flags = "error", args_override_self = false)]
struct Compare {
	/// The reference clip.
	#[usage(long)]
	reference: PathBuf,
	/// The distorted clip, frame for frame against the reference at its size.
	#[usage(long)]
	distorted: PathBuf,
	/// The JSON file to write.
	#[usage(long)]
	output: PathBuf,
}

#[tokio::main]
async fn main() -> anyhow::Result<()> {
	moq_tokio::Log::new(tracing::Level::WARN).init()?;
	match Cli::parse().command {
		Command::Encode(args) => run_encode(args).await,
		Command::Transcode(args) => run_transcode(args).await,
		Command::Compare(args) => run_compare(args),
	}
}

/// The decoder every scored picture comes out of.
fn software() -> decode::Config {
	let mut config = decode::Config::new();
	config.backend = decode::Backend::Software;
	config.output = moq_video::Output::Cpu;
	config
}

/// Frame `index`'s presentation time at `rate`, in microseconds.
fn micros(index: u64, rate: FrameRate) -> u64 {
	index * 1_000_000 * u64::from(rate.denominator()) / u64::from(rate.numerator())
}

/// The frame index a presentation time lands on at `rate`.
fn index(timestamp: moq_net::Timestamp, rate: FrameRate) -> anyhow::Result<u64> {
	let micros = timestamp.as_micros()?;
	let scale = 1_000_000 * u128::from(rate.denominator());
	let index = (micros * u128::from(rate.numerator()) + scale / 2) / scale;
	Ok(u64::try_from(index)?)
}

/// One coded frame, as the report lists it.
#[derive(serde::Serialize)]
struct Coded {
	index: u64,
	bytes: usize,
	keyframe: bool,
}

/// A track's coded frames and the indices of the pictures decoded from them.
#[derive(serde::Serialize)]
struct Track<'a> {
	/// The encoder backend, or the rung's label.
	name: &'a str,
	width: u32,
	height: u32,
	frames: &'a [Coded],
	decoded: &'a [u64],
}

fn write_track(path: &Path, name: &str, size: Size, frames: &[Coded], decoded: &[u64]) -> anyhow::Result<()> {
	let track = Track {
		name,
		width: size.width,
		height: size.height,
		frames,
		decoded,
	};
	std::fs::write(path, serde_json::to_vec(&track)?)?;
	Ok(())
}

/// One frame's luma change: the source's own from its previous frame, and what the
/// distortion added to it. Both `None` on the first frame.
#[derive(serde::Serialize)]
struct Change {
	source_change: Option<f64>,
	added_change: Option<f64>,
}

async fn run_encode(args: Encode) -> anyhow::Result<()> {
	std::fs::create_dir_all(&args.output)?;
	let mut input = y4m::Reader::open(&args.input)?;
	let (size, rate) = (input.size, input.rate);

	// The production defaults for this size: cap, join interval, and preset.
	let mut config = encode::Config::new(size.width, size.height, rate);
	config.backend = encode::Backend::Named(args.backend.clone());
	let rendition = config.probe().await?;
	let mut encoder = encode::Encoder::new(&config)?;
	let mut run = EncodeRun {
		size,
		rate,
		step: args.step,
		decoder: decode::Decoder::new(&rendition, &software())?,
		decoded_out: y4m::Writer::create(&args.output.join("decoded.y4m"), size, rate)?,
		reference_out: y4m::Writer::create(&args.output.join("reference.y4m"), size, rate)?,
		pending: VecDeque::new(),
		coded: Vec::new(),
		decoded: Vec::new(),
		gops: Vec::new(),
	};

	let mut next = 0u64;
	while let Some(picture) = input.next()? {
		let timestamp = moq_net::Timestamp::from_micros(micros(next, rate))?;
		let frame = moq_video::Frame::new(timestamp, Surface::I420(I420::new(size, picture.clone())?));
		run.pending.push_back((next, picture));
		encoder.encode(&frame)?;
		run.drain(&mut encoder)?;
		next += 1;
	}
	encoder.flush()?;
	run.drain(&mut encoder)?;
	run.decoder.flush()?;
	while let Some(frame) = run.decoder.receive()? {
		run.emit(frame)?;
	}
	run.decoded_out.finish()?;
	run.reference_out.finish()?;
	write_track(
		&args.output.join("frames.json"),
		encoder.name(),
		size,
		&run.coded,
		&run.decoded,
	)
}

/// An encoder row in progress: what came back from the encoder, and where its pictures go.
struct EncodeRun {
	size: Size,
	rate: FrameRate,
	step: u8,
	decoder: decode::Decoder,
	decoded_out: y4m::Writer,
	reference_out: y4m::Writer,
	/// Source pictures not yet matched to a decoded one, in order.
	pending: VecDeque<(u64, Vec<u8>)>,
	coded: Vec<Coded>,
	decoded: Vec<u64>,
	/// Where each GoP starts, by frame index, numbered from zero.
	gops: Vec<(u64, u64)>,
}

impl EncodeRun {
	/// Decode everything the encoder has emitted.
	fn drain(&mut self, encoder: &mut encode::Encoder) -> anyhow::Result<()> {
		while let Some(packet) = encoder.receive()? {
			let at = index(packet.timestamp, self.rate)?;
			if packet.keyframe {
				let next = self.gops.last().map_or(0, |(_, gop)| gop + 1);
				self.gops.push((at, next));
			}
			self.coded.push(Coded {
				index: at,
				bytes: packet.payload.len(),
				keyframe: packet.keyframe,
			});
			self.decoder
				.decode(&packet.payload, packet.timestamp, packet.keyframe)?;
			while let Some(frame) = self.decoder.receive()? {
				self.emit(frame)?;
			}
		}
		Ok(())
	}

	/// Write a decoded picture beside the source picture it shows.
	fn emit(&mut self, frame: moq_video::Frame) -> anyhow::Result<()> {
		let at = index(frame.timestamp, self.rate)?;
		// A source picture the encoder skipped has no decoded counterpart to score.
		while self.pending.front().is_some_and(|(pending, _)| *pending < at) {
			self.pending.pop_front();
		}
		let (_, source) = self
			.pending
			.pop_front()
			.filter(|(pending, _)| *pending == at)
			.with_context(|| format!("decoded frame {at} matches no source frame"))?;
		let picture = frame.surface.to_i420()?;
		anyhow::ensure!(
			picture.size() == self.size,
			"decoded {} from a {} source",
			picture.size(),
			self.size
		);
		let mut data = picture.data().to_vec();
		let gop = self
			.gops
			.iter()
			.rev()
			.find(|(start, _)| *start <= at)
			.map_or(0, |(_, gop)| *gop);
		if self.step > 0 && gop % 2 == 1 {
			for luma in &mut data[..self.size.pixels() as usize] {
				*luma = luma.saturating_add(self.step);
			}
		}
		self.reference_out.write(&source)?;
		self.decoded_out.write(&data)?;
		self.decoded.push(at);
		Ok(())
	}
}

/// What reading one track produced.
struct Read {
	size: Size,
	groups: u64,
	coded: Vec<Coded>,
	decoded: Vec<u64>,
}

/// Decode every group in software and write the pictures to `path`.
///
/// `progress` carries the newest decoded picture's index, which paces the source.
async fn read_track(
	mut subscriber: moq_net::track::Subscriber,
	rendition: hang::catalog::VideoConfig,
	rate: FrameRate,
	path: PathBuf,
	progress: tokio::sync::watch::Sender<Option<u64>>,
) -> anyhow::Result<Read> {
	let size = Size::new(
		rendition.coded_width.context("a rendition without a width")?,
		rendition.coded_height.context("a rendition without a height")?,
	);
	let wire = moq_mux::catalog::hang::Wire::try_from(&rendition)?;
	let mut decoder = decode::Sink::open(&rendition, &software()).await?;
	let mut writer = y4m::Writer::create(&path, size, rate)?;

	let mut groups = 0;
	let mut coded = Vec::new();
	let mut decoded = Vec::new();
	let mut write = |frame: moq_video::Frame, decoded: &mut Vec<u64>| -> anyhow::Result<()> {
		let at = index(frame.timestamp, rate)?;
		let picture = frame.surface.to_i420()?;
		anyhow::ensure!(
			picture.size() == size,
			"decoded {} from a {size} rendition",
			picture.size()
		);
		writer.write(picture.data())?;
		decoded.push(at);
		progress.send_replace(Some(at));
		Ok(())
	};

	while let Some(mut group) = kio::wait(|waiter| subscriber.poll_recv_group(waiter))
		.await
		.context("receiving a group")?
	{
		groups += 1;
		let mut first = true;
		while let Some(frame) = group.read_frame().await.context("reading a frame")? {
			for frame in wire.decode(frame)? {
				// A group opens on a keyframe by construction.
				let keyframe = frame.keyframe || first;
				first = false;
				let at = index(frame.timestamp, rate)?;
				// Parameter sets may travel as a frame of their own at the keyframe's time.
				match coded.last_mut() {
					Some(last @ &mut Coded { index, .. }) if index == at => {
						last.bytes += frame.payload.len();
						last.keyframe |= keyframe;
					}
					_ => coded.push(Coded {
						index: at,
						bytes: frame.payload.len(),
						keyframe,
					}),
				}
				decoder.decode(frame.payload, frame.timestamp, keyframe).await?;
				while let Some(picture) = decoder.receive()? {
					write(picture, &mut decoded)?;
				}
			}
		}
		decoder.flush().await?;
		while let Some(picture) = decoder.receive()? {
			write(picture, &mut decoded)?;
		}
	}
	writer.finish()?;
	Ok(Read {
		size,
		groups,
		coded,
		decoded,
	})
}

/// The video renditions in a broadcast's first catalog that names any, by name.
async fn renditions(
	broadcast: &moq_net::broadcast::Consumer,
) -> anyhow::Result<Vec<(String, hang::catalog::VideoConfig)>> {
	let track = broadcast.track(hang::Catalog::DEFAULT_NAME)?;
	let mut catalogs = moq_mux::catalog::Consumer::<()>::hang(track);
	loop {
		let snapshot = catalogs
			.next()
			.await?
			.context("the catalog ended before naming any video")?;
		let video = &snapshot.value.video.renditions;
		if !video.is_empty() {
			return Ok(video
				.iter()
				.map(|(name, config)| (name.clone(), config.clone()))
				.collect());
		}
	}
}

async fn run_transcode(args: Transcode) -> anyhow::Result<()> {
	std::fs::create_dir_all(&args.output)?;
	let mut input = y4m::Reader::open(&args.input)?;
	let (size, rate) = (input.size, input.rate);

	// The source is OpenH264 on every host, so a hardware row's rungs start from the
	// same stream as the software row's.
	let mut source = encode::Config::new(size.width, size.height, rate);
	source.backend = encode::Backend::Named("openh264".into());
	source.bitrate = Some(moq_net::bandwidth::Rate::from_bps(
		source.resolved_bitrate().as_bps() * SOURCE_BITRATE_SCALE,
	));
	let mut broadcast = moq_net::broadcast::Info::default().produce();
	let mut catalog = moq_mux::catalog::Producer::new(&mut broadcast, moq_mux::catalog::Config::default())?;
	let mut options = encode::Options::new(source);
	options.track = Some("video".into());
	let mut producer = encode::Producer::new(&broadcast, catalog.clone(), options).await?;

	let mut config = moq_transcode::Config::default();
	config.encoder.backend = encode::Backend::Named(args.backend.clone());
	config.decoder.backend = decode::Backend::Named(args.decoder.clone());
	config.output = moq_video::Output::Cpu;
	let output = moq_net::broadcast::Info::default().produce();
	let derived = output.consume();
	// Built before it is spawned, so its catalog exists by the time it is read.
	let transcoder = tokio::spawn(moq_transcode::Transcoder::new(broadcast.consume(), output, config)?.run());

	let source_consumer = broadcast.consume();
	let mut tracks = renditions(&source_consumer).await.context("the source catalog")?;
	anyhow::ensure!(
		tracks.len() == 1,
		"the source catalog names {} renditions",
		tracks.len()
	);
	let (_, source_rendition) = tracks.remove(0);

	// A source smaller than every rung yields a catalog with no video, which never fills.
	let mut rungs = tokio::time::timeout(LADDER, renditions(&derived))
		.await
		.with_context(|| format!("the transcoder published no rung within {LADDER:?}"))?
		.context("the derived catalog")?;
	// Smallest first, named by height.
	rungs.sort_by_key(|(_, config)| config.coded_height);

	let mut readers = tokio::task::JoinSet::new();
	let mut progress = Vec::new();
	let mut labels = Vec::new();
	for (label, track, rendition) in std::iter::once((
		"source".to_owned(),
		source_consumer.track("video").context("the source track")?,
		source_rendition,
	))
	.chain(
		rungs
			.iter()
			.map(|(name, config)| {
				let label = format!("{}p", config.coded_height.context("a rung without a height")?);
				let track = derived.track(name).with_context(|| format!("rung {name}"))?;
				Ok((label, track, config.clone()))
			})
			.collect::<anyhow::Result<Vec<_>>>()?,
	) {
		// Subscribe before feeding the source, which drops unwatched pictures.
		let subscription = moq_net::track::Subscription::default()
			.with_ranges([
				moq_net::track::Range::from(moq_net::track::Start::Oldest).with_order(moq_net::track::Order::Ascending)
			]);
		let subscriber = track.subscribe(subscription).await.context("subscribing")?;
		let (sender, receiver) = tokio::sync::watch::channel(None);
		if label != "source" {
			progress.push(receiver);
		}
		let path = args.output.join(format!("{label}.y4m"));
		let task_label = label.clone();
		readers.spawn(async move {
			let read = read_track(subscriber, rendition, rate, path, sender).await;
			(task_label, read)
		});
		labels.push(label);
	}

	// Feed the source no further ahead of the slowest rung than LEAD, by the rungs'
	// progress rather than the wall clock, so a slow runner loses no group and every run
	// scores the same pictures. A rung idle for IDLE is let one frame further behind.
	let lead = (rate.as_f64() * LEAD).ceil() as u64;
	let mut next = 0u64;
	while let Some(picture) = input.next()? {
		if let Some(behind) = next.checked_sub(lead) {
			for receiver in &mut progress {
				let caught_up = receiver.wait_for(|latest| latest.is_some_and(|latest| latest >= behind));
				// A reader that failed closes its channel and reports why when joined below;
				// an idle one is let one frame further behind.
				let _ = tokio::time::timeout(IDLE, caught_up).await;
			}
		}
		let timestamp = moq_net::Timestamp::from_micros(micros(next, rate))?;
		producer
			.write(moq_video::Frame::new(
				timestamp,
				Surface::I420(I420::new(size, picture)?),
			))
			.await?;
		next += 1;
	}
	// The finished track and the broadcast are held until every reader ends: dropping
	// either would cut the rungs off rather than let them finish what they were sent.
	let finished = producer.finish().await?;
	catalog.finish()?;

	let mut reads = std::collections::BTreeMap::new();
	while let Some(joined) = readers.join_next().await {
		let (label, read) = joined?;
		reads.insert(label.clone(), read.with_context(|| format!("reading {label}"))?);
	}
	transcoder.await??;
	drop(finished);
	drop(broadcast);

	// Every source group reaches every rung, which opens a group of its own on each.
	let source_groups = reads["source"].groups;
	for label in labels.iter().skip(1) {
		let groups = reads[label].groups;
		anyhow::ensure!(
			groups == source_groups,
			"{label} received {groups} of the source's {source_groups} groups"
		);
	}

	for label in &labels {
		let read = &reads[label];
		write_track(
			&args.output.join(format!("{label}.json")),
			label,
			read.size,
			&read.coded,
			&read.decoded,
		)?;
	}

	// Each rung's reference: the decoded source pictures its own pictures show.
	let source = &reads["source"];
	let rung_labels: Vec<&String> = labels.iter().filter(|label| *label != "source").collect();
	let mut writers = rung_labels
		.iter()
		.map(|label| {
			let wanted: BTreeSet<u64> = reads[*label].decoded.iter().copied().collect();
			let writer = y4m::Writer::create(&args.output.join(format!("{label}.reference.y4m")), source.size, rate)?;
			Ok((wanted, writer))
		})
		.collect::<anyhow::Result<Vec<_>>>()?;
	let mut decoded_source = y4m::Reader::open(&args.output.join("source.y4m"))?;
	for at in &source.decoded {
		let picture = decoded_source.next()?.context("source.y4m ended early")?;
		for (wanted, writer) in &mut writers {
			if wanted.contains(at) {
				writer.write(&picture)?;
			}
		}
	}
	for (label, (wanted, writer)) in rung_labels.iter().zip(writers) {
		writer.finish()?;
		let shown: BTreeSet<u64> = source.decoded.iter().copied().collect();
		anyhow::ensure!(
			wanted.is_subset(&shown),
			"{label} shows pictures the decoded source lacks"
		);
	}
	Ok(())
}

/// Mean absolute difference of two luma planes.
fn mean_difference(a: &[u8], b: &[u8]) -> f64 {
	let total: u64 = a.iter().zip(b).map(|(a, b)| u64::from(a.abs_diff(*b))).sum();
	total as f64 / a.len() as f64
}

/// Mean absolute change a distortion added: `|(d1 - d0) - (r1 - r0)|` over the luma plane.
fn mean_added(r0: &[u8], r1: &[u8], d0: &[u8], d1: &[u8]) -> f64 {
	let total: u64 = r0
		.iter()
		.zip(r1)
		.zip(d0.iter().zip(d1))
		.map(|((r0, r1), (d0, d1))| {
			let reference = i32::from(*r1) - i32::from(*r0);
			let distorted = i32::from(*d1) - i32::from(*d0);
			u64::from((distorted - reference).unsigned_abs())
		})
		.sum();
	total as f64 / r0.len() as f64
}

fn run_compare(args: Compare) -> anyhow::Result<()> {
	let mut reference = y4m::Reader::open(&args.reference)?;
	let mut distorted = y4m::Reader::open(&args.distorted)?;
	anyhow::ensure!(
		reference.size == distorted.size,
		"comparing a {} reference with a {} copy",
		reference.size,
		distorted.size
	);
	let luma = reference.size.pixels() as usize;
	let mut previous: Option<(Vec<u8>, Vec<u8>)> = None;
	let mut changes = Vec::new();
	loop {
		let (r, d) = match (reference.next()?, distorted.next()?) {
			(Some(r), Some(d)) => (r, d),
			(None, None) => break,
			_ => anyhow::bail!("the reference and the distorted copy differ in length"),
		};
		changes.push(match &previous {
			None => Change {
				source_change: None,
				added_change: None,
			},
			Some((r0, d0)) => Change {
				source_change: Some(mean_difference(&r0[..luma], &r[..luma])),
				added_change: Some(mean_added(&r0[..luma], &r[..luma], &d0[..luma], &d[..luma])),
			},
		});
		previous = Some((r, d));
	}
	std::fs::write(&args.output, serde_json::to_vec(&changes)?)?;
	Ok(())
}

/// Just enough YUV4MPEG2 for 8-bit 4:2:0 progressive clips.
mod y4m {
	use std::io::{BufRead, BufReader, BufWriter, Read as _, Write as _};
	use std::path::Path;

	use anyhow::Context;
	use moq_video::{FrameRate, I420, Size};

	pub struct Reader {
		inner: BufReader<std::fs::File>,
		pub size: Size,
		pub rate: FrameRate,
		len: usize,
		path: String,
	}

	impl Reader {
		pub fn open(path: &Path) -> anyhow::Result<Self> {
			let file = std::fs::File::open(path).with_context(|| format!("opening {}", path.display()))?;
			let mut inner = BufReader::new(file);
			let mut header = String::new();
			inner.read_line(&mut header)?;
			let mut tokens = header.trim_end().split(' ');
			anyhow::ensure!(tokens.next() == Some("YUV4MPEG2"), "{} is not Y4M", path.display());
			let (mut width, mut height, mut rate) = (None, None, None);
			for token in tokens {
				let (tag, value) = token.split_at(1);
				match tag {
					"W" => width = Some(value.parse()?),
					"H" => height = Some(value.parse()?),
					"F" => {
						let (n, d) = value.split_once(':').context("a frame rate is N:D")?;
						rate = Some(FrameRate::new(n.parse()?, d.parse()?)?);
					}
					"I" => anyhow::ensure!(value == "p" || value == "?", "{} is interlaced", path.display()),
					"C" => anyhow::ensure!(
						matches!(value, "420" | "420jpeg" | "420mpeg2" | "420paldv"),
						"{} is C{value}, not 8-bit 4:2:0",
						path.display()
					),
					_ => {}
				}
			}
			let size = Size::new(
				width.context("Y4M without a width")?,
				height.context("Y4M without a height")?,
			);
			Ok(Self {
				inner,
				size,
				rate: rate.context("Y4M without a frame rate")?,
				len: I420::len(size)?,
				path: path.display().to_string(),
			})
		}

		/// The next picture's packed planes, or `None` at the end.
		pub fn next(&mut self) -> anyhow::Result<Option<Vec<u8>>> {
			let mut line = Vec::new();
			if self.inner.read_until(b'\n', &mut line)? == 0 {
				return Ok(None);
			}
			anyhow::ensure!(line.starts_with(b"FRAME"), "{}: a frame without its header", self.path);
			let mut picture = vec![0; self.len];
			self.inner
				.read_exact(&mut picture)
				.with_context(|| format!("{}: a truncated frame", self.path))?;
			Ok(Some(picture))
		}
	}

	pub struct Writer(BufWriter<std::fs::File>);

	impl Writer {
		pub fn create(path: &Path, size: Size, rate: FrameRate) -> anyhow::Result<Self> {
			let file = std::fs::File::create(path).with_context(|| format!("creating {}", path.display()))?;
			let mut inner = BufWriter::new(file);
			writeln!(
				inner,
				"YUV4MPEG2 W{} H{} F{}:{} Ip A1:1 C420jpeg",
				size.width,
				size.height,
				rate.numerator(),
				rate.denominator()
			)?;
			Ok(Self(inner))
		}

		pub fn write(&mut self, picture: &[u8]) -> anyhow::Result<()> {
			self.0.write_all(b"FRAME\n")?;
			self.0.write_all(picture)?;
			Ok(())
		}

		pub fn finish(mut self) -> anyhow::Result<()> {
			self.0.flush()?;
			Ok(())
		}
	}
}
