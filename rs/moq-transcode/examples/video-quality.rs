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

/// How long the transcoder may take to publish its ladder, or to close an encoder nobody watches.
const SETTLE: std::time::Duration = std::time::Duration::from_secs(60);

/// How many groups [`Demand::Resubscribe`]'s viewer watches before leaving during the last.
const LEAVE: usize = 2;

/// The first source group [`Demand::Fetch`]'s viewer reads live.
const LIVE: usize = 3;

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
	#[usage(long, default = "kodecs-h264")]
	decoder: String,
	/// When a viewer watches the rungs: `steady`, `resubscribe`, or `fetch`.
	#[usage(long, default = "steady")]
	demand: Demand,
}

/// When a viewer watches the rungs. The clip's source groups are numbered from zero.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Demand {
	/// From the clip's first frame to its last, so each rung's encoder opens once.
	Steady,
	/// From group 1 on, leaving during its [`LEAVE`]th group and returning at the next, so each rung's
	/// encoder opens cold twice and the viewer misses no picture.
	Resubscribe,
	/// Fetch the groups before [`LIVE`] from a transcoder nobody watches, then read on live from one
	/// watched since the first frame: a viewer seeking back past what the live rung still caches,
	/// then catching up with it.
	Fetch,
}

impl std::str::FromStr for Demand {
	type Err = String;

	fn from_str(value: &str) -> Result<Self, Self::Err> {
		match value {
			"steady" => Ok(Self::Steady),
			"resubscribe" => Ok(Self::Resubscribe),
			"fetch" => Ok(Self::Fetch),
			_ => Err(format!("unknown demand {value}")),
		}
	}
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
	/// The first frame read live after fetched ones, when some were fetched.
	live: Option<u64>,
}

fn write_track(path: &Path, track: &Track) -> anyhow::Result<()> {
	std::fs::write(path, serde_json::to_vec(track)?)?;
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
		&Track {
			name: encoder.name(),
			width: size.width,
			height: size.height,
			frames: &run.coded,
			decoded: &run.decoded,
			live: None,
		},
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

/// Reads one track, decoding every group in software into a Y4M file.
struct Reader {
	label: String,
	size: Size,
	rate: FrameRate,
	wire: moq_mux::catalog::hang::Wire,
	decoder: decode::Sink,
	writer: y4m::Writer,
	/// The newest decoded picture's index, which paces the source.
	progress: tokio::sync::watch::Sender<Option<u64>>,
	/// The key of every group read.
	groups: Vec<u64>,
	coded: Vec<Coded>,
	decoded: Vec<u64>,
}

impl Reader {
	async fn open(
		label: String,
		rendition: &hang::catalog::VideoConfig,
		rate: FrameRate,
		output: &Path,
	) -> anyhow::Result<Self> {
		let size = Size::new(
			rendition.coded_width.context("a rendition without a width")?,
			rendition.coded_height.context("a rendition without a height")?,
		);
		Ok(Self {
			size,
			rate,
			wire: moq_mux::catalog::hang::Wire::try_from(rendition)?,
			decoder: decode::Sink::open(rendition, &software()).await?,
			writer: y4m::Writer::create(&output.join(format!("{label}.y4m")), size, rate)?,
			progress: tokio::sync::watch::channel(None).0,
			groups: Vec::new(),
			coded: Vec::new(),
			decoded: Vec::new(),
			label,
		})
	}

	/// Read `subscriber`'s groups to the track's end.
	async fn watch(&mut self, mut subscriber: moq_net::track::Subscriber) -> anyhow::Result<()> {
		while let Some(group) = next_group(&mut subscriber).await? {
			self.group(group).await?;
		}
		Ok(())
	}

	/// Read `subscriber`'s next `groups` groups, unsubscribing as the last one opens.
	async fn watch_until(&mut self, mut subscriber: moq_net::track::Subscriber, groups: usize) -> anyhow::Result<()> {
		for _ in 1..groups {
			let group = next_group(&mut subscriber).await?.context("the rung ended early")?;
			self.group(group).await?;
		}
		let last = next_group(&mut subscriber).await?.context("the rung ended early")?;
		drop(subscriber);
		self.group(last).await
	}

	/// Read `group`, unless it was read already: a returning live join starts at the newest group
	/// its rung still holds, which a player has shown.
	async fn group(&mut self, group: moq_net::group::Consumer) -> anyhow::Result<()> {
		if self.groups.last().is_some_and(|last| group.start <= *last) {
			return Ok(());
		}
		self.groups.push(group.start);
		self.decode(group)
			.await
			.with_context(|| format!("reading {}", self.label))
	}

	async fn decode(&mut self, mut group: moq_net::group::Consumer) -> anyhow::Result<()> {
		let mut first = true;
		while let Some(frame) = group.read_frame().await.context("reading a frame")? {
			for frame in self.wire.decode(frame)? {
				// A group opens on a keyframe by construction.
				let keyframe = frame.keyframe || first;
				first = false;
				let at = index(frame.timestamp, self.rate)?;
				// Parameter sets may travel as a frame of their own at the keyframe's time.
				match self.coded.last_mut() {
					Some(last @ &mut Coded { index, .. }) if index == at => {
						last.bytes += frame.payload.len();
						last.keyframe |= keyframe;
					}
					_ => self.coded.push(Coded {
						index: at,
						bytes: frame.payload.len(),
						keyframe,
					}),
				}
				self.decoder.decode(frame.payload, frame.timestamp, keyframe).await?;
				self.drain()?;
			}
		}
		self.decoder.flush().await?;
		self.drain()
	}

	/// Write every picture the decoder has ready.
	fn drain(&mut self) -> anyhow::Result<()> {
		while let Some(frame) = self.decoder.receive()? {
			let at = index(frame.timestamp, self.rate)?;
			let picture = frame.surface.to_i420()?;
			anyhow::ensure!(
				picture.size() == self.size,
				"decoded {} from a {} rendition",
				picture.size(),
				self.size
			);
			self.writer.write(picture.data())?;
			self.decoded.push(at);
			self.progress.send_replace(Some(at));
		}
		Ok(())
	}
}

async fn next_group(subscriber: &mut moq_net::track::Subscriber) -> anyhow::Result<Option<moq_net::group::Consumer>> {
	kio::wait(|waiter| subscriber.poll_recv_group(waiter))
		.await
		.context("receiving a group")
}

/// Subscribe to `track` from `start`, in order.
async fn subscribe(
	track: &moq_net::track::Consumer,
	start: moq_net::track::Start,
) -> anyhow::Result<moq_net::track::Subscriber> {
	let range = moq_net::track::Range::from(start).with_order(moq_net::track::Order::Ascending);
	track
		.subscribe(moq_net::track::Subscription::default().with_ranges([range]))
		.await
		.context("subscribing")
}

/// What each of `tasks` returned, once all have ended.
async fn join<T: 'static>(mut tasks: tokio::task::JoinSet<anyhow::Result<T>>) -> anyhow::Result<Vec<T>> {
	let mut returned = Vec::new();
	while let Some(joined) = tasks.join_next().await {
		returned.push(joined??);
	}
	Ok(returned)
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

/// One rung of a transcoder's ladder.
#[derive(Clone)]
struct Rung {
	/// Its height, such as `240p`.
	label: String,
	track: moq_net::track::Consumer,
	rendition: hang::catalog::VideoConfig,
}

/// A transcoder running over the source broadcast, and the ladder it published.
struct Transcoding {
	task: tokio::task::JoinHandle<Result<moq_transcode::RunOutcome, moq_transcode::Error>>,
	active: moq_transcode::active::Consumer,
	/// Smallest first.
	rungs: Vec<Rung>,
}

impl Transcoding {
	async fn start(source: moq_net::broadcast::Consumer, args: &Transcode) -> anyhow::Result<Self> {
		let mut config = moq_transcode::Config::default();
		config.encoder.backend = encode::Backend::Named(args.backend.clone());
		config.decoder.backend = decode::Backend::Named(args.decoder.clone());
		config.output = moq_video::Output::Cpu;
		let output = moq_net::broadcast::Info::default().produce();
		let derived = output.consume();
		// Built before it is spawned, so its catalog exists by the time it is read.
		let transcoder = moq_transcode::Transcoder::new(source, output, config)?;
		let active = transcoder.active();
		let task = tokio::spawn(transcoder.run());

		// A source smaller than every rung yields a catalog with no video, which never fills.
		let mut ladder = tokio::time::timeout(SETTLE, renditions(&derived))
			.await
			.with_context(|| format!("the transcoder published no rung within {SETTLE:?}"))?
			.context("the derived catalog")?;
		ladder.sort_by_key(|(_, rendition)| rendition.coded_height);
		let rungs = ladder
			.into_iter()
			.map(|(name, rendition)| {
				Ok(Rung {
					label: format!("{}p", rendition.coded_height.context("a rung without a height")?),
					track: derived.track(&name).with_context(|| format!("rung {name}"))?,
					rendition,
				})
			})
			.collect::<anyhow::Result<_>>()?;
		Ok(Self { task, active, rungs })
	}

	/// Wait until the one rung it was watched on has encoded and closed its encoder.
	async fn idle(&mut self) -> anyhow::Result<()> {
		let settle = async {
			loop {
				let update = self.active.next().await.context("the transcoder ended")?;
				if !update.encoding && update.rendition.frames() > 0 {
					return anyhow::Ok(());
				}
			}
		};
		tokio::time::timeout(SETTLE, settle)
			.await
			.with_context(|| format!("a rung nobody watches still encoded after {SETTLE:?}"))?
	}
}

/// The clip being published as the source broadcast.
struct Source {
	input: y4m::Reader,
	producer: encode::Producer,
	/// The next frame to publish.
	next: u64,
	/// The rungs' progress, which the source is fed no more than [`LEAD`] ahead of.
	progress: Vec<tokio::sync::watch::Receiver<Option<u64>>>,
	/// The published track, to learn where its groups start: an encoder that skips a frame due a
	/// keyframe moves the rest.
	track: moq_net::track::Consumer,
	/// The key of every group opened so far.
	groups: Vec<u64>,
}

impl Source {
	/// Feed frames until group `group` opens, returning its key.
	async fn feed_until(&mut self, group: usize) -> anyhow::Result<u64> {
		while self.groups.len() <= group {
			anyhow::ensure!(self.feed().await?, "the clip ends before its group {group}");
		}
		Ok(self.groups[group])
	}

	/// Feed the next frame, or `false` at the clip's end.
	///
	/// No further ahead of the slowest rung than LEAD, by the rungs' progress rather than the wall
	/// clock, so a slow runner loses no group and every run scores the same pictures. A rung idle
	/// for IDLE is let one frame further behind.
	async fn feed(&mut self) -> anyhow::Result<bool> {
		let (size, rate) = (self.input.size, self.input.rate);
		let Some(picture) = self.input.next()? else {
			return Ok(false);
		};
		let lead = (rate.as_f64() * LEAD).ceil() as u64;
		if let Some(behind) = self.next.checked_sub(lead) {
			for receiver in &mut self.progress {
				let caught_up = receiver.wait_for(|latest| latest.is_some_and(|latest| latest >= behind));
				// A reader that failed closes its channel and reports why when joined;
				// an idle one is let one frame further behind.
				let _ = tokio::time::timeout(IDLE, caught_up).await;
			}
		}
		let timestamp = moq_net::Timestamp::from_micros(micros(self.next, rate))?;
		self.producer
			.write(moq_video::Frame::new(
				timestamp,
				Surface::I420(I420::new(size, picture)?),
			))
			.await?;
		self.next += 1;
		if let std::task::Poll::Ready(Some(largest)) = self.track.poll_largest(&kio::Waiter::noop())
			&& self.groups.last() != Some(&largest.group)
		{
			self.groups.push(largest.group);
		}
		Ok(true)
	}
}

async fn run_transcode(args: Transcode) -> anyhow::Result<()> {
	std::fs::create_dir_all(&args.output)?;
	let input = y4m::Reader::open(&args.input)?;
	let (size, rate) = (input.size, input.rate);

	// The source is OpenH264 on every host, so a hardware row's rungs start from the
	// same stream as the software row's.
	let mut config = encode::Config::new(size.width, size.height, rate);
	config.backend = encode::Backend::Named("openh264".into());
	config.bitrate = Some(moq_net::bandwidth::Rate::from_bps(
		config.resolved_bitrate().as_bps() * SOURCE_BITRATE_SCALE,
	));
	let mut broadcast = moq_net::broadcast::Info::default().produce();
	let mut catalog = moq_mux::catalog::Producer::new(&mut broadcast, moq_mux::catalog::Config::default())?;
	let mut options = encode::Options::new(config);
	options.track = Some("video".into());
	let producer = encode::Producer::new(&broadcast, catalog.clone(), options).await?;
	let consumer = broadcast.consume();
	let track = consumer.track("video").context("the source track")?;
	let mut source = Source {
		input,
		producer,
		next: 0,
		progress: Vec::new(),
		track: track.clone(),
		groups: Vec::new(),
	};

	let mut tracks = renditions(&consumer).await.context("the source catalog")?;
	anyhow::ensure!(
		tracks.len() == 1,
		"the source catalog names {} renditions",
		tracks.len()
	);
	let (_, rendition) = tracks.remove(0);

	let transcoding = Transcoding::start(broadcast.consume(), &args).await?;
	let rungs = transcoding.rungs.clone();
	let mut readers = Vec::new();
	for rung in &rungs {
		let reader = Reader::open(rung.label.clone(), &rung.rendition, rate, &args.output).await?;
		source.progress.push(reader.progress.subscribe());
		readers.push(reader);
	}

	// Subscribe before feeding the source, which drops unwatched pictures.
	let subscriber = subscribe(&track, moq_net::track::Start::Oldest).await?;
	let mut original = Reader::open("source".into(), &rendition, rate, &args.output).await?;
	let original = tokio::spawn(async move {
		original.watch(subscriber).await?;
		anyhow::Ok(original)
	});

	// The first source group the rungs' readers are there for, the transcoder serving fetches with
	// the readers keeping the live one watched, the transcoders each watched on one rung, and the
	// key the fetching readers went live at.
	let mut first = 0;
	let mut fetching = None;
	let mut alone = Vec::new();
	let mut live = None;
	let mut watching = tokio::task::JoinSet::new();
	let mut leaving = tokio::task::JoinSet::new();
	match args.demand {
		Demand::Steady => {
			for (rung, mut reader) in rungs.iter().zip(readers) {
				let subscriber = subscribe(&rung.track, moq_net::track::Start::Oldest).await?;
				watching.spawn(async move {
					reader.watch(subscriber).await?;
					Ok(reader)
				});
			}
		}
		Demand::Resubscribe => {
			// Join as group 1 opens, then leave as LEAVE does, reading it out.
			first = 1;
			let progress = std::mem::take(&mut source.progress);
			source.feed_until(first).await?;
			source.progress = progress;
			for (at, mut reader) in readers.into_iter().enumerate() {
				// One viewer to a transcoder: its rungs share a decode, so of several joining at
				// once, those that attach after a group opened wait for the next.
				let transcoding = Transcoding::start(broadcast.consume(), &args).await?;
				let track = transcoding
					.rungs
					.get(at)
					.context("the two ladders differ")?
					.track
					.clone();
				let subscriber = track.subscribe(None).await.context("subscribing")?;
				leaving.spawn(async move {
					reader.watch_until(subscriber, LEAVE).await?;
					Ok((transcoding, track, reader))
				});
			}
			// The next group's first frame ends the group each encoder is riding out, closing it.
			source.feed_until(first + LEAVE).await?;
			let left = tokio::time::timeout(SETTLE, join(leaving))
				.await
				.with_context(|| format!("a rung handed over no {LEAVE} groups within {SETTLE:?}"))??;
			for (mut transcoding, track, mut reader) in left {
				transcoding.idle().await?;
				let subscriber = track.subscribe(None).await.context("resubscribing")?;
				alone.push(transcoding.task);
				watching.spawn(async move {
					reader.watch(subscriber).await?;
					Ok(reader)
				});
			}
		}
		Demand::Fetch => {
			let past = Transcoding::start(broadcast.consume(), &args).await?;
			// Watched from the first frame, so every encoder is warm by LIVE.
			let mut warm = tokio::task::JoinSet::new();
			for rung in &rungs {
				let mut subscriber = subscribe(&rung.track, moq_net::track::Start::Oldest).await?;
				let wire = moq_mux::catalog::hang::Wire::try_from(&rung.rendition)?;
				let (sender, receiver) = tokio::sync::watch::channel(None);
				source.progress.push(receiver);
				warm.spawn(async move {
					while let Some(mut group) = next_group(&mut subscriber).await? {
						while let Some(frame) = group.read_frame().await? {
							for frame in wire.decode(frame)? {
								sender.send_replace(Some(index(frame.timestamp, rate)?));
							}
						}
					}
					anyhow::Ok(())
				});
			}
			// The fetching readers have nothing to read until the groups they fetch are whole.
			let fetchers: Vec<_> = source.progress.drain(..rungs.len()).collect();
			let key = source.feed_until(LIVE).await?;
			live = Some(key);
			for ((rung, past), mut reader) in rungs.iter().zip(&past.rungs).zip(readers) {
				anyhow::ensure!(rung.label == past.label, "the two ladders differ");
				let (live, past) = (rung.track.clone(), past.track.clone());
				let fetched = source.groups[..LIVE].to_vec();
				watching.spawn(async move {
					for key in fetched {
						let group = past.fetch_group(key, None).await.context("fetching a group")?;
						reader.group(group).await?;
					}
					reader
						.watch(subscribe(&live, moq_net::track::Start::Time(key)).await?)
						.await?;
					Ok(reader)
				});
			}
			source.progress.extend(fetchers);
			fetching = Some((past, warm));
		}
	}
	while source.feed().await? {}
	// The finished track and the broadcast are held until every reader ends: dropping
	// either would cut the rungs off rather than let them finish what they were sent.
	let finished = source.producer.finish(None).await?;
	catalog.finish()?;

	let original = original.await??;
	let mut readers = join(watching).await?;
	readers.sort_by_key(|reader| reader.size.height);
	transcoding.task.await??;
	for task in alone {
		task.await??;
	}
	if let Some((past, mut warm)) = fetching {
		past.task.await??;
		while let Some(joined) = warm.join_next().await {
			joined??;
		}
	}
	drop(finished);
	drop(broadcast);

	// Every source group a rung's reader was there for reaches it, opening a group of its own.
	for reader in &readers {
		anyhow::ensure!(
			reader.groups == original.groups[first..],
			"{} received groups {:?} of the source's {:?}",
			reader.label,
			reader.groups,
			original.groups
		);
	}
	// Every track keeps the source's timescale, so its keys are the source's frame times.
	let live = match live {
		Some(key) => {
			let scale = track.info().await?.timescale.context("an untimed source")?;
			Some(index(moq_net::Timestamp::new(key, scale)?, rate)?)
		}
		None => None,
	};

	let tracks = std::iter::once(&original).chain(&readers);
	for reader in tracks {
		write_track(
			&args.output.join(format!("{}.json", reader.label)),
			&Track {
				name: &reader.label,
				width: reader.size.width,
				height: reader.size.height,
				frames: &reader.coded,
				decoded: &reader.decoded,
				live: live.filter(|_| reader.label != original.label),
			},
		)?;
	}

	// Each rung's reference: the decoded source pictures its own pictures show.
	let shown = original.decoded;
	let mut references = Vec::new();
	for reader in readers {
		reader.writer.finish()?;
		let wanted: BTreeSet<u64> = reader.decoded.into_iter().collect();
		anyhow::ensure!(
			wanted.iter().all(|at| shown.binary_search(at).is_ok()),
			"{} shows pictures the decoded source lacks",
			reader.label
		);
		let path = args.output.join(format!("{}.reference.y4m", reader.label));
		references.push((wanted, y4m::Writer::create(&path, original.size, rate)?));
	}
	original.writer.finish()?;
	let mut decoded_source = y4m::Reader::open(&args.output.join("source.y4m"))?;
	for at in &shown {
		let picture = decoded_source.next()?.context("source.y4m ended early")?;
		for (wanted, writer) in &mut references {
			if wanted.contains(at) {
				writer.write(&picture)?;
			}
		}
	}
	for (_, writer) in references {
		writer.finish()?;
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
