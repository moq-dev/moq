//! Audio capture: a microphone via [`cpal`] (pure-Rust: CoreAudio / WASAPI /
//! ALSA), or system audio or one application's audio via ScreenCaptureKit on
//! macOS, WASAPI process loopback on Windows, or PipeWire on Linux.
//!
//! [`Producer::open`] opens one source, and [`Producer::consume`] creates
//! independent readers for bus channels and encoded tracks. Drive [`Producer::run`]
//! alongside them. Every reader shares the layout, samples, capture timestamps,
//! and source gaps. A slow reader skips expired buffers without delaying others.
//!
//! Device callbacks keep their bounded, preallocated handoff. The producer
//! copies each buffer out once before sharing it, so a reader never holds a
//! realtime allocation. Stopping or failing capture ends every reader with the
//! same error; dropping a reader only releases that reader.
//!
//! A microphone that can hear the speaker takes an
//! `aec::Control` through `Config::aec`, which runs
//! in that same callback so the buffers leaving here are already clean.
//! [`Config::filters`] then runs its [`filter::Chain`](crate::filter::Chain) on
//! each buffer before it fans out.

use std::task::Poll;
use std::time::Duration;

use cpal::traits::{DeviceTrait, HostTrait, StreamTrait};
use moq_net::clock::Instant;
use ringbuf::traits::Producer as _;

use crate::Error;

mod buffer;
mod fanout;
pub use fanout::{Buffer, Consumer};
#[cfg(any(
	target_os = "macos",
	target_os = "windows",
	all(target_os = "linux", feature = "pipewire")
))]
mod channel;
mod permission;

#[cfg(target_os = "linux")]
#[cfg_attr(
	not(feature = "pipewire"),
	expect(dead_code, reason = "used by the PipeWire backend")
)]
mod linux;
#[cfg(all(target_os = "linux", feature = "pipewire"))]
mod pipewire;
#[cfg(target_os = "macos")]
mod screencapture;
#[cfg(target_os = "windows")]
mod wasapi;

/// Where the audio comes from.
///
/// The identifiers come from [`devices`] and [`apps`]; each listed item's
/// `source()` builds the matching variant.
#[derive(Clone, Debug, PartialEq, Eq)]
#[non_exhaustive]
pub enum Source {
	/// An audio input device, by the id [`devices`] reports. `None` opens the
	/// system default input.
	Microphone(Option<String>),

	/// System (desktop) audio: everything the machine is playing. Supported on
	/// macOS, where it needs the Screen Recording permission since that's the API
	/// Apple exposes it through, and on Windows, both leaving out what this
	/// process plays. On Linux, with the `pipewire` feature, it is the default
	/// output's monitor, following the user to another output, and includes this
	/// process: PipeWire mixes a sink before anyone can leave a stream out.
	System,

	/// One application's audio, by the id [`apps`] reports, including the
	/// processes it started. Every stream it plays is mixed in, including those
	/// it opens after capture starts. macOS, where it needs the Screen Recording
	/// permission, Windows, and Linux with the `pipewire` feature.
	///
	/// Opening fails with [`Error::Device`] when the application is not running.
	/// On macOS, every copy running when capture opens is mixed into it, and it
	/// ends when the last of those exits; an application it launched that has its
	/// own bundle identifier, such as a game from a launcher, is separate. On
	/// Windows, opening also fails unless
	/// exactly one copy is running, and capture ends when that copy exits. On
	/// Linux, every running copy (every sandbox of a Flatpak app, or every
	/// process running the executable) is mixed into one capture, which ends when
	/// the last of them exits. Wine and Proton run every Windows program through
	/// one preloader executable, so all of them share one id.
	App(String),
}

/// The default microphone, matching the historical `Config::default()`.
impl Default for Source {
	fn default() -> Self {
		Self::Microphone(None)
	}
}

/// How long `open` waits for the first buffer before assuming the mic never
/// started (e.g. permission denied), mirroring the camera path's first-frame
/// timeout. Without this the capture loop hangs silently forever when macOS TCC
/// denies microphone access.
const FIRST_BUFFER_TIMEOUT: Duration = Duration::from_secs(5);

/// Audio capture configuration.
///
/// `sample_rate` and `channels` are requirements, not hints: a device that
/// cannot capture the requested format fails with [`Error::Unsupported`] instead
/// of opening at another one. Leave them `None` to take a format a
/// [`Bus`](crate::bus::Bus) or [`encode::Producer`](crate::encode::Producer)
/// can remix: the device's default when it is mono or stereo, otherwise its
/// mono or stereo format at another rate, otherwise
/// [`Inputs::stereo(0, 1)`](Inputs::stereo). Either resamples to its own rate.
///
/// `#[non_exhaustive]`: construct via [`Config::default`] and set fields, so
/// new options can be added without breaking callers.
#[derive(Clone, Debug, Default)]
#[non_exhaustive]
pub struct Config {
	/// What to capture.
	pub source: Source,
	/// Samples per second the device must capture at. `None` prefers its default.
	pub sample_rate: Option<u32>,
	/// Channels the device (or system or app audio) must capture, before
	/// [`inputs`](Self::inputs) picks from them. `None` takes a format that
	/// remixes, as above, or with inputs selected, the device's default when it
	/// holds every one, else the fewest channels that do.
	///
	/// A count too small for `inputs` fails with [`Error::Unsupported`] before
	/// any hardware opens.
	pub channels: Option<u32>,
	/// The captured channels to deliver. `None` delivers every channel captured,
	/// except as above for a device opened without `channels` that has no mono
	/// or stereo format.
	pub inputs: Option<Inputs>,
	/// Cancel the echo of what a speaker is playing, controlled by
	/// [`Engine::canceller`](crate::playback::Engine::canceller).
	///
	/// Applies to [`Source::Microphone`] only: system audio is already the
	/// output, so there is nothing to subtract from it. Costs up to 10 ms of
	/// capture latency while enabled. Clones may toggle the same adaptive state,
	/// but only one live microphone can attach to it; another open returns
	/// [`Error::Busy`].
	///
	/// Requires the `playback` feature.
	#[cfg(all(feature = "capture", feature = "playback"))]
	pub aec: Option<crate::aec::Control>,

	/// The filters this source runs before its samples fan out.
	///
	/// Requires the `filter` feature.
	#[cfg(feature = "filter")]
	pub filters: crate::filter::Chain,
}

/// The captured channels [`Config::inputs`] delivers, in output order.
///
/// Channels are zero-based: an audio interface labels its inputs from 1, so
/// its inputs 3 and 4 are `Inputs::stereo(2, 3)`, and a UI adds 1 to show
/// them. A channel may repeat. Never empty.
///
/// moq-ffi and JS don't expose capture configuration. A binding adding it
/// mirrors this as a non-empty list of zero-based channels, refused when empty.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Inputs {
	channels: Box<[u32]>,
}

impl Inputs {
	/// Deliver one captured channel as mono.
	pub fn mono(channel: u32) -> Self {
		Self {
			channels: Box::new([channel]),
		}
	}

	/// Deliver two captured channels as stereo, left then right.
	pub fn stereo(left: u32, right: u32) -> Self {
		Self {
			channels: Box::new([left, right]),
		}
	}

	/// Deliver `channels` in order, failing with [`Error::Unsupported`] when the
	/// list is empty or longer than a [`Layout`](crate::Layout) can count.
	pub fn new(channels: impl Into<Vec<u32>>) -> Result<Self, Error> {
		let channels = channels.into();
		if channels.is_empty() {
			return Err(Error::Unsupported("audio capture inputs must name at least one".into()));
		}
		if u32::try_from(channels.len()).is_err() {
			return Err(Error::Unsupported(format!(
				"audio capture inputs name {} channels, more than a layout can count",
				channels.len()
			)));
		}
		Ok(Self {
			channels: channels.into(),
		})
	}

	/// The zero-based captured channels, in output order.
	pub fn channels(&self) -> &[u32] {
		&self.channels
	}

	/// The delivered layout: one channel is mono, two are stereo, and more are
	/// [`Discrete`](crate::Layout::Discrete), since inputs declare no speakers.
	pub fn layout(&self) -> crate::Layout {
		// `new` bounds the length to a nonzero u32.
		let count = std::num::NonZeroU32::new(self.channels.len() as u32).expect("inputs are never empty");
		match count.get() {
			1 => crate::Layout::Mono,
			2 => crate::Layout::Stereo,
			_ => crate::Layout::Discrete(count),
		}
	}

	/// The fewest captured channels holding every input. Counted in u64 so the
	/// last input plus one cannot wrap.
	fn width(&self) -> u64 {
		self.channels.iter().max().map_or(0, |&last| u64::from(last) + 1)
	}

	/// Refuse a capture of `channels` channels that lacks an input.
	fn fit(&self, channels: u32, source: &str) -> Result<(), Error> {
		if u64::from(channels) >= self.width() {
			return Ok(());
		}
		Err(Error::Unsupported(format!(
			"audio capture inputs {:?} need {} channels; {source} captures {channels}",
			self.channels,
			self.width()
		)))
	}
}

impl TryFrom<Vec<u32>> for Inputs {
	type Error = Error;

	fn try_from(channels: Vec<u32>) -> Result<Self, Error> {
		Self::new(channels)
	}
}

/// One buffer read from a capture source.
pub(crate) struct Samples {
	/// Interleaved `f32` PCM.
	pub data: Vec<f32>,

	/// Set when buffers were dropped before this one, because the reader fell
	/// behind. The samples are not contiguous with the previous read, so the
	/// caller must re-anchor its timeline rather than encode straight across:
	/// PTS advances by sample count, so a swallowed gap becomes permanent drift
	/// behind wall clock.
	pub gap: bool,

	/// Known number of interleaved input samples lost before this buffer.
	dropped_samples: u64,

	/// When the first sample was captured. A source without a usable host capture time stamps
	/// the buffer when it receives it, not when the fan-out reads it, so a buffer held while a
	/// publication is muted still reads as captured before the unmute.
	pub captured: Instant,

	/// Returns the allocation to the microphone callback after every downstream
	/// borrower is done with it. `None` for non-cpal capture sources.
	recycle: Option<ringbuf::HeapProd<Vec<f32>>>,
}

impl Samples {
	/// Test samples stamped now, as a source without host capture times stamps a buffer when it
	/// receives it.
	#[cfg(test)]
	pub(crate) fn plain(data: Vec<f32>, gap: bool, dropped_samples: u64) -> Self {
		Self {
			data,
			gap,
			dropped_samples,
			captured: Instant::now(),
			recycle: None,
		}
	}

	/// Samples from the ordinary async path that carry their capture time.
	#[cfg(any(
		target_os = "windows",
		target_os = "macos",
		all(target_os = "linux", feature = "pipewire")
	))]
	pub(crate) fn timed(data: Vec<f32>, gap: bool, dropped_samples: u64, captured: Instant) -> Self {
		Self {
			data,
			gap,
			dropped_samples,
			captured,
			recycle: None,
		}
	}

	/// Samples borrowed from the microphone callback's fixed buffer pool.
	fn pooled(
		data: Vec<f32>,
		gap: bool,
		dropped_samples: u64,
		captured: Instant,
		recycle: ringbuf::HeapProd<Vec<f32>>,
	) -> Self {
		Self {
			data,
			gap,
			dropped_samples,
			captured,
			recycle: Some(recycle),
		}
	}

	fn recycle(&mut self) {
		let Some(mut recycle) = self.recycle.take() else {
			return;
		};

		let mut data = std::mem::take(&mut self.data);
		data.clear();
		if recycle.try_push(data).is_err() {
			// This is the async consumer, so freeing a buffer here is safe.
		}
	}
}

impl Drop for Samples {
	fn drop(&mut self) {
		self.recycle();
	}
}

/// The PCM layout delivered by one capture stream.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct Layout {
	pub sample_rate: u32,
	pub channels: u32,
}

/// Name the device and requested format when the host refuses to open it.
fn opening_error(error: cpal::Error, device: &str, layout: Layout) -> Error {
	let Layout { sample_rate, channels } = layout;
	let message = format!("microphone {device} at {sample_rate} Hz with {channels} channels: {error}");
	match error.kind() {
		cpal::ErrorKind::UnsupportedConfig | cpal::ErrorKind::InvalidInput => Error::Unsupported(message),
		_ => Error::Capture(message),
	}
}

/// An open capture source, read buffer-by-buffer via [`read`](Self::read).
///
/// Backends stay private behind the shared capture producer.
#[cfg_attr(
	any(
		target_os = "windows",
		all(test, not(target_os = "macos"), not(all(target_os = "linux", feature = "pipewire")))
	),
	expect(
		clippy::large_enum_variant,
		reason = "a loopback or synthetic stream holds less than a microphone; one enum per capture"
	)
)]
pub(crate) enum Stream {
	Microphone(Microphone),
	#[cfg(target_os = "macos")]
	ScreenCapture(screencapture::Capture),
	#[cfg(target_os = "windows")]
	Loopback(wasapi::Loopback),
	#[cfg(all(target_os = "linux", feature = "pipewire"))]
	PipeWire(pipewire::Capture),
	#[cfg(test)]
	Test {
		layout: Layout,
		samples: kio::Queue<Result<Samples, Error>>,
	},
}

impl Stream {
	/// The concrete microphone currently in use, if this is a microphone stream.
	pub(crate) fn device(&self) -> Option<&Device> {
		match self {
			Self::Microphone(mic) => Some(&mic.device),
			#[cfg(test)]
			Self::Test { .. } => None,
			#[cfg(target_os = "macos")]
			Self::ScreenCapture(_) => None,
			#[cfg(target_os = "windows")]
			Self::Loopback(_) => None,
			#[cfg(all(target_os = "linux", feature = "pipewire"))]
			Self::PipeWire(_) => None,
		}
	}

	/// The PCM layout this opened stream actually delivers.
	pub(crate) fn layout(&self) -> Layout {
		match self {
			Self::Microphone(mic) => mic.layout,
			#[cfg(test)]
			Self::Test { layout, .. } => *layout,
			#[cfg(target_os = "macos")]
			Self::ScreenCapture(capture) => capture.layout(),
			#[cfg(target_os = "windows")]
			Self::Loopback(loopback) => loopback.layout(),
			#[cfg(all(target_os = "linux", feature = "pipewire"))]
			Self::PipeWire(capture) => capture.layout(),
		}
	}

	/// Await the next buffer, or `None` once the source stops. A microphone stream
	/// error is returned immediately even if the device delivers no more samples.
	/// Cancel-safe: drop the future to release the device.
	pub(crate) async fn read(&mut self) -> Result<Option<Samples>, Error> {
		match self {
			Self::Microphone(mic) => mic.read().await,
			#[cfg(test)]
			Self::Test { samples, .. } => match samples.pop().await {
				Ok(samples) => samples.map(Some),
				Err(_) => Ok(None),
			},
			#[cfg(target_os = "macos")]
			Self::ScreenCapture(capture) => capture.read().await,
			#[cfg(target_os = "windows")]
			Self::Loopback(loopback) => loopback.read().await,
			#[cfg(all(target_os = "linux", feature = "pipewire"))]
			Self::PipeWire(capture) => capture.read().await,
		}
	}
}

/// The channels system or app audio captures when `Config::channels` is unset.
const LOOPBACK_CHANNELS: u32 = 2;

/// Refuse inputs the requested capture cannot hold, before opening hardware.
///
/// A microphone with no `channels` picks a format that holds its inputs, so only
/// a pinned count can contradict them. System and app audio capture exactly the
/// count asked for.
fn validate(config: &Config) -> Result<(), Error> {
	let Some(inputs) = &config.inputs else {
		return Ok(());
	};
	match (&config.source, config.channels) {
		(Source::Microphone(_), Some(channels)) => inputs.fit(channels, "the requested format"),
		(Source::Microphone(_), None) => Ok(()),
		(Source::System | Source::App(_), channels) => {
			inputs.fit(channels.unwrap_or(LOOPBACK_CHANNELS), "loopback audio")
		}
	}
}

/// Open the capture source described by `config`.
pub(crate) async fn open(config: &Config) -> Result<Stream, Error> {
	validate(config)?;
	match &config.source {
		Source::Microphone(device) => Ok(Stream::Microphone(Microphone::open(device.as_deref(), config).await?)),
		#[cfg(target_os = "macos")]
		Source::System => Ok(Stream::ScreenCapture(
			screencapture::Capture::open(screencapture::Target::System, config.sample_rate, config.channels).await?,
		)),
		#[cfg(target_os = "windows")]
		Source::System => Ok(Stream::Loopback(
			wasapi::Loopback::open(wasapi::Target::System, config.sample_rate, config.channels).await?,
		)),
		#[cfg(all(target_os = "linux", feature = "pipewire"))]
		Source::System => Ok(Stream::PipeWire(
			pipewire::Capture::open(pipewire::Target::System, config.sample_rate, config.channels).await?,
		)),
		#[cfg(all(target_os = "linux", not(feature = "pipewire")))]
		Source::System => Err(Error::Unsupported(
			"system audio capture on Linux needs moq-audio's `pipewire` feature".into(),
		)),
		#[cfg(not(any(target_os = "macos", target_os = "windows", target_os = "linux")))]
		Source::System => Err(Error::Unsupported(
			"system audio capture is only supported on macOS, Windows, and Linux".into(),
		)),
		#[cfg(target_os = "macos")]
		Source::App(id) => Ok(Stream::ScreenCapture(
			screencapture::Capture::open(
				screencapture::Target::App(id.clone()),
				config.sample_rate,
				config.channels,
			)
			.await?,
		)),
		#[cfg(target_os = "windows")]
		Source::App(id) => Ok(Stream::Loopback(
			wasapi::Loopback::open(wasapi::Target::App(id.clone()), config.sample_rate, config.channels).await?,
		)),
		#[cfg(all(target_os = "linux", feature = "pipewire"))]
		Source::App(id) => Ok(Stream::PipeWire(
			pipewire::Capture::open(pipewire::Target::App(id.clone()), config.sample_rate, config.channels).await?,
		)),
		#[cfg(all(target_os = "linux", not(feature = "pipewire")))]
		Source::App(_) => Err(Error::Unsupported(
			"application audio capture on Linux needs moq-audio's `pipewire` feature".into(),
		)),
		#[cfg(not(any(target_os = "macos", target_os = "windows", target_os = "linux")))]
		Source::App(_) => Err(Error::Unsupported(
			"application audio capture is only supported on macOS, Windows, and Linux".into(),
		)),
	}
}

/// One open device feeding independent capture consumers.
///
/// Call [`consume`](Self::consume) for each bus channel or encoded track, then
/// drive [`run`](Self::run) alongside them. Dropping the producer releases the
/// device and ends every consumer; consumers cannot keep it open.
pub struct Producer {
	stream: Stream,
	shared: fanout::Producer,
	/// The captured channels each consumer receives, or `None` for all of them.
	/// A microphone selects in its callback instead, ahead of echo cancellation.
	select: Option<Select>,
	#[cfg(feature = "filter")]
	filters: crate::filter::Runner,
}

impl Producer {
	/// Open the selected device once and fix the layout for all consumers.
	pub async fn open(config: Config) -> Result<Self, Error> {
		let stream = open(&config).await?;
		let inputs = if matches!(stream, Stream::Microphone(_)) {
			None
		} else {
			config.inputs
		};
		Self::from_stream(
			stream,
			config.source,
			inputs,
			#[cfg(feature = "filter")]
			&config.filters,
		)
	}

	fn from_stream(
		stream: Stream,
		source: Source,
		inputs: Option<Inputs>,
		#[cfg(feature = "filter")] filters: &crate::filter::Chain,
	) -> Result<Self, Error> {
		let layout = stream.layout();
		let select = inputs.map(|inputs| Select::new(layout.channels, &inputs)).transpose()?;
		let channels = select.as_ref().map_or(layout.channels, Select::channels);
		let mut input = crate::encode::Input::new(layout.sample_rate, device_layout(channels)?);
		input.format = crate::Format::F32;
		#[cfg(feature = "filter")]
		let filters = filters.attach(&input)?;
		let shared = fanout::Producer::new(input, source, stream.device().cloned());
		Ok(Self {
			stream,
			shared,
			select,
			#[cfg(feature = "filter")]
			filters,
		})
	}

	/// Start an independent reader at the next captured buffer.
	pub fn consume(&self) -> Consumer {
		self.shared.consume()
	}

	/// Deliver capture until the device stops or fails, reporting the same error to every reader.
	///
	/// Dropping this future releases the device.
	pub async fn run(mut self) -> Result<(), Error> {
		// A gap reported by an empty buffer still belongs before the next samples.
		let mut gap = false;
		let mut dropped_samples = 0u64;
		let mut selected = Vec::new();
		let error = loop {
			match self.stream.read().await {
				Ok(Some(samples)) => {
					gap |= samples.gap;
					if samples.gap {
						#[cfg(feature = "filter")]
						self.filters.gap();
					}
					let dropped = match &self.select {
						Some(select) => select.samples(samples.dropped_samples),
						None => samples.dropped_samples,
					};
					dropped_samples = dropped_samples.saturating_add(dropped);
					if samples.data.is_empty() {
						continue;
					}
					let data = match &self.select {
						Some(select) => {
							selected.clear();
							select.extend(&samples.data, |sample| sample, &mut selected);
							selected.as_slice()
						}
						None => samples.data.as_slice(),
					};
					#[cfg(feature = "filter")]
					let (data, captured, restarted) = {
						let filtered = self.filters.process(data, samples.captured);
						(filtered.data, filtered.captured, filtered.restarted)
					};
					#[cfg(not(feature = "filter"))]
					let (data, captured, restarted) = (data, samples.captured, false);
					gap |= restarted;
					if data.is_empty() {
						// A filter's delay grew, or a gap's held audio was dropped, by the whole
						// buffer; the gap waits for the next one.
						continue;
					}
					// Return the callback pool allocation before publishing. A retained reader
					// can own an Arc indefinitely without starving the realtime buffer pool.
					let buffer = Buffer {
						data: data.into(),
						captured,
						gap: std::mem::take(&mut gap),
					};
					drop(samples);
					self.shared.write(buffer, std::mem::take(&mut dropped_samples));
				}
				Ok(None) => break Error::Capture("audio capture stream stopped".into()),
				Err(failure) => break failure,
			}
		};
		self.shared.abort(error.clone());
		Err(error)
	}
}

/// Native device futures must remain spawnable on every backend.
#[expect(dead_code, reason = "compile-time Send assertions, never called")]
fn assert_capture_send(config: Config, producer: Producer) {
	fn is_send<T: Send>(_: &T) {}
	is_send(&Producer::open(config));
	is_send(&producer.run());
	is_send(&devices());
	is_send(&apps());
}

/// A channel count alone cannot identify the speakers of a microphone array.
fn device_layout(channels: u32) -> Result<crate::Layout, Error> {
	match std::num::NonZeroU32::new(channels) {
		Some(count) if channels > 2 => Ok(crate::Layout::Discrete(count)),
		_ => crate::Layout::from_channels(channels),
	}
}

/// Picks [`Config::inputs`] out of each interleaved captured frame.
pub(crate) struct Select {
	/// Channels per captured frame.
	stride: usize,
	/// The captured channel feeding each delivered channel.
	inputs: Box<[usize]>,
}

impl Select {
	/// Refuse inputs a capture of `channels` channels lacks.
	pub(crate) fn new(channels: u32, inputs: &Inputs) -> Result<Self, Error> {
		inputs.fit(channels, "the opened source")?;
		Ok(Self {
			stride: channels as usize,
			inputs: inputs.channels().iter().map(|&input| input as usize).collect(),
		})
	}

	/// Channels per delivered frame.
	pub(crate) fn channels(&self) -> u32 {
		// `Inputs` bounds its length to a u32.
		self.inputs.len() as u32
	}

	/// Append the selected channels of every whole frame in `data`, converted.
	pub(crate) fn extend<T: Copy>(&self, data: &[T], convert: impl Fn(T) -> f32, output: &mut Vec<f32>) {
		output.extend(
			data.chunks_exact(self.stride)
				.flat_map(|frame| self.inputs.iter().map(|&input| convert(frame[input]))),
		);
	}

	/// The delivered samples standing for `samples` interleaved captured samples.
	fn samples(&self, samples: u64) -> u64 {
		(samples / self.stride as u64).saturating_mul(self.inputs.len() as u64)
	}
}

/// An open microphone.
///
/// Holds the live `cpal` stream, which keeps capturing until it is dropped.
/// Buffers arrive from the realtime callback over an async channel.
pub(crate) struct Microphone {
	// Kept alive to keep capturing; dropping it stops the stream.
	_stream: cpal::Stream,
	reader: MicrophoneReader,
	/// The first buffer, captured during `open` to surface a permission failure
	/// as an error rather than a silent hang.
	pending: Option<Samples>,
	/// The format delivered for this stream generation, after input selection.
	layout: Layout,
	/// The concrete device selected for this stream generation.
	device: Device,
}

/// The async half of a microphone stream, separate from the cpal handle so its
/// failure wakeup and stream-generation isolation can be tested without audio
/// hardware.
struct MicrophoneReader {
	rx: buffer::Reader,
	errors: kio::Consumer<Option<cpal::Error>>,
}

impl MicrophoneReader {
	/// Return the buffer consumed during open unless a stream error arrived in
	/// the meantime.
	async fn pending(&mut self, samples: Samples) -> Result<Option<Samples>, Error> {
		tokio::select! {
			biased;
			Some(err) = failure(&self.errors) => Err(err),
			_ = std::future::ready(()) => Ok(Some(samples)),
		}
	}

	/// Race samples against cpal's error callback. Errors win if both are ready so
	/// a dead device is never kept alive just to drain already-buffered audio.
	async fn read(&mut self) -> Result<Option<Samples>, Error> {
		let data = tokio::select! {
			biased;
			Some(err) = failure(&self.errors) => return Err(err),
			data = self.rx.recv() => data,
		};

		Ok(data)
	}
}

/// Await the first terminal cpal error for this stream generation.
async fn failure(errors: &kio::Consumer<Option<cpal::Error>>) -> Option<Error> {
	errors
		.wait(|error| match error.as_ref() {
			Some(error) => Poll::Ready(error.clone()),
			None => Poll::Pending,
		})
		.await
		.ok()
		.map(capture_err)
}

impl Microphone {
	/// Open (and start) the requested microphone.
	///
	/// The cpal calls run inline rather than going through [`blocking`]: they
	/// return as soon as the device starts, so the only real wait is the
	/// first-buffer await below.
	async fn open(selector: Option<&str>, config: &Config) -> Result<Self, Error> {
		// Fail fast on a denied/restricted mic (macOS TCC) instead of opening a
		// stream that silently delivers nothing. A no-op on other platforms.
		permission::ensure_microphone_access().await?;

		let (device, current, negotiated) = resolve(selector, config)?;
		let (sample_format, stream_config) = (negotiated.config.sample_format(), negotiated.config.config());
		let sample_rate = stream_config.sample_rate;
		let opened = Layout {
			sample_rate,
			channels: u32::from(stream_config.channels),
		};
		let opening = |err| opening_error(err, &device.to_string(), opened);
		let (layout, mut writer, rx) = pipeline(opened, negotiated.inputs.as_ref(), config)?;
		let error_tx = kio::Producer::new(None);
		let errors = error_tx.consume();
		let mut reader = MicrophoneReader { rx, errors };

		// The callback runs on cpal's realtime audio thread. Every format writes
		// into the same preallocated bounded pool.
		let mut clock = StreamClock::new(opened);
		let stream = match sample_format {
			cpal::SampleFormat::F32 => {
				let (errors, gap) = (error_tx.clone(), writer.gap());
				device.build_input_stream(
					stream_config,
					move |data: &[f32], info| writer.write_f32(data, clock.capture(info, Instant::now(), data.len())),
					move |err| stream_err(&errors, &gap, err),
					None,
				)
			}
			cpal::SampleFormat::I16 => {
				let (errors, gap) = (error_tx.clone(), writer.gap());
				device.build_input_stream(
					stream_config,
					move |data: &[i16], info| writer.write_i16(data, clock.capture(info, Instant::now(), data.len())),
					move |err| stream_err(&errors, &gap, err),
					None,
				)
			}
			cpal::SampleFormat::I32 => {
				let (errors, gap) = (error_tx.clone(), writer.gap());
				device.build_input_stream(
					stream_config,
					move |data: &[i32], info| writer.write_i32(data, clock.capture(info, Instant::now(), data.len())),
					move |err| stream_err(&errors, &gap, err),
					None,
				)
			}
			cpal::SampleFormat::U16 => {
				let (errors, gap) = (error_tx.clone(), writer.gap());
				device.build_input_stream(
					stream_config,
					move |data: &[u16], info| writer.write_u16(data, clock.capture(info, Instant::now(), data.len())),
					move |err| stream_err(&errors, &gap, err),
					None,
				)
			}
			other => {
				return Err(Error::Unsupported(format!(
					"microphone {device} captures {other}, which is not a supported sample format"
				)));
			}
		}
		.map_err(opening)?;

		stream.play().map_err(opening)?;

		// Await the first buffer to surface a permission failure (or dead device)
		// as an error rather than a silent hang in the capture loop.
		let pending = match kio::clock::timeout(FIRST_BUFFER_TIMEOUT, reader.read()).await {
			Ok(Ok(Some(samples))) => samples,
			Ok(Ok(None)) => {
				return Err(Error::Capture(format!(
					"microphone {device} stopped before any samples"
				)));
			}
			Ok(Err(err)) => return Err(err),
			Err(_) => {
				return Err(Error::Capture(format!(
					"no samples from microphone {device} within {FIRST_BUFFER_TIMEOUT:?} (permission denied?)"
				)));
			}
		};

		tracing::info!(device = %device, sample_rate, opened = opened.channels, channels = layout.channels, "opened microphone");

		Ok(Self {
			_stream: stream,
			reader,
			pending: Some(pending),
			layout,
			device: current,
		})
	}

	/// Await the next buffer or stream error. Cancel-safe: drop the future to stop
	/// reading.
	async fn read(&mut self) -> Result<Option<Samples>, Error> {
		if let Some(samples) = self.pending.take() {
			return self.reader.pending(samples).await;
		}

		self.reader.read().await
	}
}

/// Build the callback's handoff for a device opened at `opened`, returning the
/// layout it delivers.
///
/// The callback selects `inputs` ahead of echo cancellation, so the canceller and
/// every reader see only the delivered channels: a multichannel interface
/// delivering one input cancels echo as a mono microphone.
fn pipeline(
	opened: Layout,
	inputs: Option<&Inputs>,
	#[cfg_attr(
		not(all(feature = "capture", feature = "playback")),
		expect(unused_variables, reason = "only echo cancellation reads the config")
	)]
	config: &Config,
) -> Result<(Layout, buffer::Writer, buffer::Reader), Error> {
	let select = inputs.map(|inputs| Select::new(opened.channels, inputs)).transpose()?;
	let channels = select.as_ref().map_or(opened.channels, Select::channels);
	let sample_rate = opened.sample_rate;

	// Claim the adaptive state and tell it what it is listening to before the
	// first callback arrives, so the buffers it needs are allocated off the
	// audio thread. The attachment moves into the callback writer and releases
	// automatically when this stream tears down.
	#[cfg(all(feature = "capture", feature = "playback"))]
	let aec = config
		.aec
		.as_ref()
		.map(|control| control.attach(sample_rate, channels))
		.transpose()?;

	let (writer, reader) = buffer::channel(
		opened.channels as usize,
		select,
		sample_rate,
		#[cfg(all(feature = "capture", feature = "playback"))]
		aec,
	);
	Ok((Layout { sample_rate, channels }, writer, reader))
}

/// An audio input reported by [`devices`].
#[derive(Clone, Debug, PartialEq, Eq)]
#[non_exhaustive]
pub struct Device {
	/// Opaque identifier: pass to [`Source::Microphone`].
	///
	/// This is cpal's `host:device` id, so it is stable across restarts and
	/// unique even when two inputs share a [`name`](Self::name).
	pub id: String,
	/// Human-readable name, e.g. "MacBook Pro Microphone".
	pub name: String,
	/// Whether this is the system default input.
	///
	/// True for at most one device: the preferred host's default. Another host's
	/// default is that host's, not the system's.
	pub default: bool,
	/// The host API this device is reached through, e.g. "PipeWire" or "ALSA".
	///
	/// The same hardware is usually reachable through several, so a caller that
	/// offers a choice groups by this.
	pub host: String,
}

impl Device {
	/// The [`Source`] that captures this device.
	pub fn source(&self) -> Source {
		Source::Microphone(Some(self.id.clone()))
	}
}

/// List the audio inputs.
///
/// On Linux, with the `pipewire` feature, the PipeWire host's entries leave out
/// each output's monitor, which would record what this machine plays. A saved
/// monitor id still opens, and [`Source::System`] captures the default output.
pub async fn devices() -> Result<Vec<Device>, Error> {
	blocking(list).await
}

/// An application reported by [`apps`].
#[derive(Clone, Debug, PartialEq, Eq)]
#[non_exhaustive]
pub struct App {
	/// Opaque identifier that stays the same when the application restarts: pass
	/// to [`Source::App`]. On macOS, the bundle identifier, as `moq-video` names an
	/// application. On Windows, a packaged app's application user model id,
	/// otherwise the executable's path. On Linux, a Flatpak's app id, otherwise
	/// the executable's path, which for an AppImage is a mount that changes
	/// every launch, so its id does not survive a restart.
	pub id: String,
	/// Human-readable name: the application's own on macOS, e.g. "Safari", elsewhere
	/// the executable's file stem, e.g. "chrome", or the last part of a Flatpak app
	/// id.
	pub name: String,
}

impl App {
	/// The [`Source`] that captures this application's audio.
	pub fn source(&self) -> Source {
		Source::App(self.id.clone())
	}
}

/// List the applications whose audio [`Source::App`] can capture. On macOS,
/// which needs the Screen Recording permission, those with a window, on screen
/// or not, playing or not. On Windows,
/// those with a running process that has opened an audio output, quiet or not,
/// and exactly one running copy, so each opens. On Linux, with the `pipewire`
/// feature, those with a playback stream open, each id once however many
/// copies run.
pub async fn apps() -> Result<Vec<App>, Error> {
	#[cfg(target_os = "macos")]
	{
		screencapture::apps().await
	}
	#[cfg(target_os = "windows")]
	{
		wasapi::apps().await
	}
	#[cfg(all(target_os = "linux", feature = "pipewire"))]
	{
		pipewire::apps().await
	}
	#[cfg(all(target_os = "linux", not(feature = "pipewire")))]
	{
		Err(Error::Unsupported(
			"listing applications' audio on Linux needs moq-audio's `pipewire` feature".into(),
		))
	}
	#[cfg(not(any(target_os = "macos", target_os = "windows", target_os = "linux")))]
	{
		Err(Error::Unsupported("listing applications' audio".into()))
	}
}

/// The blocking half of [`devices`].
fn list() -> Result<Vec<Device>, Error> {
	// Every host, not just the preferred one, matching the output side. The same
	// hardware appears under each, and which one a caller wants is its decision:
	// PipeWire and PulseAudio carry the server's own names and routing, ALSA
	// reaches a device directly. `Device::host` is what lets a caller group them.
	let preferred = cpal::default_host().id();
	let mut devices = Vec::new();
	// A sound server reports one id per stream, not per device, so a client with
	// several open would otherwise appear once per stream.
	let mut seen = std::collections::HashSet::new();

	for id in cpal::available_hosts() {
		// A host that will not open takes every device on it with it, so say so:
		// the symptom is a device missing from the listing with no other trace.
		let host = match cpal::host_from_id(id) {
			Ok(host) => host,
			Err(err) => {
				tracing::debug!(host = id.name(), error = %err, "skipping an audio host that would not open");
				continue;
			}
		};
		let default = host.default_input_device().and_then(|device| device.id().ok());

		let inputs = match host.input_devices() {
			Ok(inputs) => inputs,
			Err(err) => {
				tracing::debug!(host = id.name(), error = %err, "skipping a host that would not list its inputs");
				continue;
			}
		};
		#[cfg(all(target_os = "linux", feature = "pipewire"))]
		let microphones = if id == cpal::HostId::PipeWire {
			match pipewire::Microphones::query() {
				Ok(microphones) => Some(microphones),
				Err(err) => {
					tracing::debug!(host = id.name(), error = %err, "skipping a host that would not tell its inputs from its outputs");
					continue;
				}
			}
		} else {
			None
		};
		for device in inputs {
			let device_id = match device.id() {
				Ok(device_id) => device_id,
				Err(err) => {
					tracing::debug!(host = id.name(), error = %err, "skipping an input device with no id");
					continue;
				}
			};
			#[cfg(all(target_os = "linux", feature = "pipewire"))]
			if microphones
				.as_ref()
				.is_some_and(|microphones| !microphones.contains(device_id.id(), device.supports_output()))
			{
				continue;
			}
			if !seen.insert(device_id.to_string()) {
				continue;
			}
			// Only the preferred host's default is the system default; the others
			// are that host's idea of one.
			let is_default = id == preferred && Some(&device_id) == default.as_ref();
			match describe(&device, &device_id, is_default) {
				Ok(device) => devices.push(device),
				Err(err) => {
					tracing::debug!(error = %err, "skipping an input device that could not be described");
				}
			}
		}
	}

	Ok(devices)
}

/// Run blocking cpal host I/O off the runtime's worker threads.
async fn blocking<T, F>(f: F) -> Result<T, Error>
where
	F: FnOnce() -> Result<T, Error> + Send + 'static,
	T: Send + 'static,
{
	tokio::task::spawn_blocking(f)
		.await
		.map_err(|err| Error::Capture(format!("audio host thread failed: {err}")))?
}

/// Resolve the input device and the format to open it at from `config`.
fn resolve(selector: Option<&str>, config: &Config) -> Result<(cpal::Device, Device, Opening), Error> {
	let host = cpal::default_host();
	let default = host.default_input_device().and_then(|device| device.id().ok());
	let (device, id) = match selector {
		// `Host::device_by_id` searches outputs too, so match against the inputs
		// ourselves: an output-only id must not resolve as a microphone. These
		// include the PipeWire monitors `devices` leaves out, so a saved monitor id
		// still opens, and can record what we play.
		Some(selector) => {
			let wanted: cpal::DeviceId = selector.parse().map_err(|err| {
				Error::Device(format!(
					"{selector:?} is not an input device id; run `devices` to list them: {err}"
				))
			})?;
			// Ids are host-qualified, so route to the host that issued this one
			// rather than searching the preferred host alone: `devices` lists
			// every host, and a device it named has to be openable.
			let host =
				cpal::host_from_id(wanted.host()).map_err(|err| Error::Device(format!("{selector:?}: {err}")))?;
			let device = host
				.input_devices()
				.map_err(capture_err)?
				.find(|device| device.id().ok().as_ref() == Some(&wanted))
				.ok_or_else(|| Error::Device(format!("input device {selector:?} not found")))?;
			(device, wanted)
		}
		None => {
			let device = host
				.default_input_device()
				.ok_or_else(|| Error::Device("no default input device".into()))?;
			let id = device.id().map_err(capture_err)?;
			(device, id)
		}
	};
	let current = describe(&device, &id, Some(&id) == default.as_ref()).map_err(capture_err)?;

	let supported = device.default_input_config().map_err(capture_err)?;
	let ranges = || Ok(device.supported_input_configs().map_err(capture_err)?.collect());
	let opening = negotiate(&device.to_string(), supported, ranges, config)?;
	Ok((device, current, opening))
}

/// The device format to open, and which of its channels to deliver.
#[derive(Debug, PartialEq)]
struct Opening {
	config: cpal::SupportedStreamConfig,
	/// [`Config::inputs`], or the inputs chosen for a device with no format a mix
	/// can remix.
	inputs: Option<Inputs>,
}

/// Pick the device format for `config` from the `ranges` the device reports,
/// refusing one it cannot capture rather than substituting the nearest one.
///
/// `ranges` is listed only when the default will not do, so a host that cannot
/// list them can still open its default, as its first pair when it has more.
fn negotiate(
	device: &str,
	default: cpal::SupportedStreamConfig,
	ranges: impl FnOnce() -> Result<Vec<cpal::SupportedStreamConfigRange>, Error>,
	config: &Config,
) -> Result<Opening, Error> {
	// The fewest channels holding every selected input. Counted in u64 so neither
	// the last input nor a channel count beyond cpal's u16 can wrap.
	let needed = config.inputs.as_ref().map_or(1, Inputs::width);
	// With neither a channel count nor a selection, any count a mix can remix
	// beats one it cannot: a microphone array declares no speaker positions.
	let remixable = |channels: u32| config.channels.is_none() && config.inputs.is_none() && channels <= 2;
	let fits = |channels: u32| match config.channels {
		Some(wanted) => channels == wanted,
		None => u64::from(channels) >= needed,
	};

	let auto = config.channels.is_none() && config.inputs.is_none();
	// The first pair is the conventional main pair of an audio interface.
	let opening = |opened: cpal::SupportedStreamConfig| {
		let inputs = match &config.inputs {
			None if auto && opened.channels() > 2 => Some(Inputs::stereo(0, 1)),
			inputs => inputs.clone(),
		};
		Opening { config: opened, inputs }
	};

	let default_channels = u32::from(default.channels());
	let default_opens = writable(default.sample_format())
		&& fits(default_channels)
		&& config.sample_rate.is_none_or(|rate| rate == default.sample_rate());
	if default_opens && (!auto || remixable(default_channels)) {
		return Ok(opening(default));
	}
	// Without overrides the default still captures as its first pair, so only a
	// mono or stereo format from the ranges improves on it.
	let fallback = (auto && default_opens).then_some(default);

	let ranges = match (ranges(), &fallback) {
		(Ok(ranges), _) => ranges,
		(Err(err), Some(_)) => {
			tracing::debug!(device, error = %err, "opening the default input format without its ranges");
			Vec::new()
		}
		(Err(err), None) => return Err(err),
	};
	let mut usable: Vec<_> = ranges
		.into_iter()
		// A range whose bounds are inverted names no rate to open.
		.filter(|range| writable(range.sample_format()) && range.min_sample_rate() <= range.max_sample_rate())
		.collect();
	let rank = |range: &cpal::SupportedStreamConfigRange| {
		let channels = u32::from(range.channels());
		(
			remixable(channels),
			channels == default_channels,
			// The default rate keeps the device's bandwidth, unless a rate is pinned.
			config.sample_rate.is_none() && range.contains_rate(default.sample_rate()),
			// Stereo over mono when remixing; otherwise the fewest channels to carry.
			if remixable(channels) {
				i64::from(channels)
			} else {
				-i64::from(channels)
			},
			// Keep the default's sample format when it can.
			range.sample_format() == default.sample_format(),
		)
	};
	let best = usable
		.iter()
		.filter(|range| {
			fits(u32::from(range.channels())) && config.sample_rate.is_none_or(|rate| range.contains_rate(rate))
		})
		// Then take cpal's preference.
		.max_by(|a, b| rank(a).cmp(&rank(b)).then_with(|| a.cmp_default_heuristics(b)));
	if let Some(best) = best {
		let rate = config.sample_rate.unwrap_or_else(|| {
			default
				.sample_rate()
				.clamp(best.min_sample_rate(), best.max_sample_rate())
		});
		return Ok(opening(best.with_sample_rate(rate)));
	}
	if let Some(default) = fallback {
		return Ok(opening(default));
	}

	let rate = match config.sample_rate {
		Some(rate) => format!("{rate} Hz"),
		None => "any rate".to_string(),
	};
	let channels = match config.channels {
		Some(channels) => format!("{channels} channels"),
		None => format!("at least {needed} channels"),
	};
	usable.sort_by_key(|range| (range.channels(), range.min_sample_rate(), range.max_sample_rate()));
	let supported: Vec<_> = usable
		.iter()
		.map(|range| {
			format!(
				"{} channels at {}-{} Hz ({})",
				range.channels(),
				range.min_sample_rate(),
				range.max_sample_rate(),
				range.sample_format()
			)
		})
		.collect();
	let supported = if supported.is_empty() {
		"no usable format".to_string()
	} else {
		supported.join(", ")
	};
	Err(Error::Unsupported(format!(
		"microphone {device} cannot capture {rate} with {channels}; it supports {supported}"
	)))
}

/// Sample formats the capture callback converts to `f32`.
fn writable(format: cpal::SampleFormat) -> bool {
	matches!(
		format,
		cpal::SampleFormat::F32 | cpal::SampleFormat::I16 | cpal::SampleFormat::I32 | cpal::SampleFormat::U16
	)
}

/// Build the listing entry for `device`, whose id the caller has already read.
fn describe(device: &cpal::Device, id: &cpal::DeviceId, default: bool) -> Result<Device, cpal::Error> {
	Ok(Device {
		default,
		name: device.description()?.name().into(),
		host: id.host().name().to_string(),
		id: id.to_string(),
	})
}

/// Longer than a live device buffer. A host that leaves `capture` at zero against
/// an absolute callback clock reports a delay of the whole uptime, which is not
/// a sample time this process can place.
const MAX_CAPTURE_DELAY: Duration = Duration::from_secs(1);

/// How much slower than `Instant` a stream clock may run and still be followed: one part in
/// this many (1000 ppm), far above the gap between a host's hardware or raw monotonic clock
/// and `Instant`.
const MAX_DRIFT: u32 = 1_000;

/// Places one open's cpal timestamps on the monotonic clock.
///
/// The host stamps a callback before the closure runs, so `Instant::now()` there overstates the
/// callback's instant by its delivery delay. The estimate is the earliest arrival the stream
/// clock predicts: a late callback cannot move it later, and it creeps by up to [`MAX_DRIFT`] so
/// a slow stream clock is still followed. Only an open's first callback, with nothing earlier to
/// predict it, carries its own delivery delay; every estimate still trails capture by the shortest
/// delay a callback was delivered with, since nothing measures that floor.
#[derive(Default)]
struct StreamClock {
	/// The estimated instant of the last usable callback, and its stream timestamp.
	anchor: Option<(Instant, cpal::StreamInstant)>,
	/// The stream's layout, which sizes a callback the host timestamp cannot place.
	channels: usize,
	sample_rate: u32,
}

impl StreamClock {
	fn new(layout: Layout) -> Self {
		Self {
			anchor: None,
			channels: layout.channels as usize,
			sample_rate: layout.sample_rate,
		}
	}

	/// The instant the first of `samples` interleaved samples was captured, for a callback
	/// running at `now`.
	///
	/// When the host timestamp cannot name one (the capture mark is after the callback, or
	/// the delay is not a device buffer), the callback is placed to end at `now`, as
	/// [`unstamped`] places any buffer without a capture time.
	fn capture(&mut self, info: &cpal::InputCallbackInfo, now: Instant, samples: usize) -> Instant {
		let frames = samples.checked_div(self.channels).unwrap_or(0);
		let length = span(frames, self.sample_rate);
		let timestamp = info.timestamp();
		self.place(timestamp.callback, timestamp.capture, now, length)
			.unwrap_or_else(|| unstamped(now, None, frames, self.sample_rate))
	}

	/// The instant a callback's first sample was captured, for a callback of `length` running
	/// at `now`, or `None` when the host timestamp cannot name one.
	///
	/// Every sample arrived by `now`, so the buffer starts no later than `length` before it,
	/// even when the host marks the capture nearer the callback than the buffer is long.
	fn place(
		&mut self,
		callback: cpal::StreamInstant,
		capture: cpal::StreamInstant,
		now: Instant,
		length: Duration,
	) -> Option<Instant> {
		let delay = callback.checked_duration_since(capture)?;
		if delay > MAX_CAPTURE_DELAY {
			return None;
		}
		let predicted = self.anchor.and_then(|(at, stream)| {
			let elapsed = callback.checked_duration_since(stream)?;
			at.checked_add(elapsed + elapsed / MAX_DRIFT)
		});
		let at = predicted.map_or(now, |predicted| predicted.min(now));
		self.anchor = Some((at, callback));
		let start = at.checked_sub(delay)?;
		Some(now.checked_sub(length).map_or(start, |latest| start.min(latest)))
	}
}

/// How long `frames` frames at `sample_rate` last, zero at no rate.
fn span(frames: usize, sample_rate: u32) -> Duration {
	let Some(micros) = (frames as u128 * 1_000_000).checked_div(u128::from(sample_rate)) else {
		return Duration::ZERO;
	};
	Duration::from_micros(u64::try_from(micros).unwrap_or(u64::MAX))
}

/// The instant the first of `frames` frames at `sample_rate` was captured, for a buffer that
/// carries no usable capture time and was read at `read`.
///
/// Every sample was captured by the read, so the buffer is placed to end there, or at `next`,
/// the start of the buffer read after it, when that is earlier. The estimate still runs late
/// by the buffer's delivery delay, but it never places audio received before an unmute, or
/// queued behind audio that was, after the unmute.
fn unstamped(read: Instant, next: Option<Instant>, frames: usize, sample_rate: u32) -> Instant {
	let end = next.map_or(read, |next| next.min(read));
	end.checked_sub(span(frames, sample_rate)).unwrap_or(end)
}

/// End capture on a fatal stream error. One the stream survives, such as an overrun, may still
/// have lost audio, so the next buffer carries a gap rather than closing over the loss: encoding
/// straight across it would shift every later sample earlier by what was lost.
fn stream_err(errors: &kio::Producer<Option<cpal::Error>>, gap: &buffer::Gap, err: cpal::Error) {
	if survivable(err.kind()) {
		tracing::warn!(error = %err, "microphone stream error does not require a restart");
		gap.mark();
		return;
	}

	tracing::error!(error = %err, "microphone stream error");
	let Ok(mut failure) = errors.write() else { return };
	if failure.is_some() {
		return;
	}
	*failure = Some(err);
	failure.close();
}

/// Errors for which cpal documents that the live stream remains usable.
fn survivable(kind: cpal::ErrorKind) -> bool {
	matches!(
		kind,
		cpal::ErrorKind::DeviceChanged | cpal::ErrorKind::RealtimeDenied | cpal::ErrorKind::Xrun
	)
}

fn capture_err(err: impl std::fmt::Display) -> Error {
	Error::Capture(err.to_string())
}

#[cfg(test)]
pub(crate) fn test_source() -> (Producer, kio::Queue<Result<Samples, Error>>) {
	test_source_with(48_000, 2)
}

#[cfg(test)]
pub(crate) fn test_source_with(sample_rate: u32, channels: u32) -> (Producer, kio::Queue<Result<Samples, Error>>) {
	let samples = kio::Queue::new();
	let producer = Producer::from_stream(
		Stream::Test {
			layout: Layout { sample_rate, channels },
			samples: samples.clone(),
		},
		Source::default(),
		None,
		#[cfg(feature = "filter")]
		&crate::filter::Chain::default(),
	)
	.unwrap();
	(producer, samples)
}

#[cfg(test)]
mod tests {
	use super::*;

	#[tokio::test(start_paused = true)]
	async fn a_stopped_source_ends_every_consumer_with_its_error() {
		let (producer, samples) = test_source();
		let mut first = producer.consume();
		let mut second = producer.consume();
		samples.close();
		let error = producer.run().await.unwrap_err().to_string();
		assert!(error.contains("stream stopped"));
		assert_eq!(first.read().await.unwrap_err().to_string(), error);
		assert_eq!(second.read().await.unwrap_err().to_string(), error);
	}

	#[tokio::test(start_paused = true)]
	async fn an_empty_gap_buffer_marks_the_next_samples() {
		let (producer, samples) = test_source();
		let mut reader = producer.consume();
		samples.try_push(Ok(Samples::plain(Vec::new(), true, 0))).unwrap();
		samples.try_push(Ok(Samples::plain(vec![0.25; 960], false, 0))).unwrap();
		samples.try_push(Ok(Samples::plain(vec![0.5; 960], false, 0))).unwrap();
		tokio::select! {
			result = producer.run() => panic!("capture stopped: {result:?}"),
			_ = async {
				assert!(reader.read().await.unwrap().gap);
				assert!(!reader.read().await.unwrap().gap);
			} => {},
		}
	}

	fn reader() -> (buffer::Writer, kio::Producer<Option<cpal::Error>>, MicrophoneReader) {
		let (tx, rx) = buffer::channel(
			1,
			None,
			48_000,
			#[cfg(all(feature = "capture", feature = "playback"))]
			None,
		);
		let failures = kio::Producer::new(None);
		let errors = failures.consume();
		(tx, failures, MicrophoneReader { rx, errors })
	}

	fn fail(errors: &kio::Producer<Option<cpal::Error>>, message: &'static str) {
		stream_err(
			errors,
			&buffer::Gap::default(),
			cpal::Error::with_message(cpal::ErrorKind::DeviceNotAvailable, message),
		);
	}

	#[tokio::test]
	async fn stream_error_wakes_a_reader_without_samples() {
		let (_samples, errors, mut reader) = reader();
		fail(&errors, "device lost");

		let err = match reader.read().await {
			Err(err) => err,
			Ok(_) => panic!("the reader ignored its stream error"),
		};
		assert!(matches!(err, Error::Capture(message) if message == "device lost"));
	}

	#[tokio::test]
	async fn replaced_stream_cannot_fail_its_replacement() {
		let (_old_samples, old_errors, old_reader) = reader();
		let (mut new_samples, _new_errors, mut new_reader) = reader();
		drop(old_reader);

		fail(&old_errors, "stale");
		new_samples.write_f32(&[1.0], Instant::now());
		let samples = new_reader.read().await.unwrap().unwrap();
		assert_eq!(samples.data, vec![1.0]);
	}

	#[tokio::test]
	async fn stream_error_wins_over_the_buffer_saved_during_open() {
		let (_samples, errors, mut reader) = reader();
		fail(&errors, "device lost");

		let result = reader.pending(Samples::plain(vec![1.0], false, 0)).await;
		let err = match result {
			Err(err) => err,
			Ok(_) => panic!("the pending sample hid a stream error"),
		};
		assert!(matches!(err, Error::Capture(message) if message == "device lost"));
	}

	#[test]
	fn survivable_errors_do_not_end_the_stream() {
		let (_samples, errors, _reader) = reader();
		stream_err(
			&errors,
			&buffer::Gap::default(),
			cpal::Error::new(cpal::ErrorKind::DeviceChanged),
		);

		assert!(errors.read().is_none());
	}

	/// An overrun the host recovered from lost audio between callbacks, so the next buffer says so
	/// and the encode re-anchors rather than closing over the loss.
	#[tokio::test]
	async fn a_survived_overrun_marks_the_next_buffer_as_a_gap() {
		let (mut samples, errors, mut reader) = reader();
		samples.write_f32(&[1.0], Instant::now());
		stream_err(&errors, &samples.gap(), cpal::Error::new(cpal::ErrorKind::Xrun));
		samples.write_f32(&[2.0], Instant::now());
		samples.write_f32(&[3.0], Instant::now());

		let gaps: Vec<bool> = [
			reader.read().await.unwrap().unwrap(),
			reader.read().await.unwrap().unwrap(),
			reader.read().await.unwrap().unwrap(),
		]
		.iter()
		.map(|samples| samples.gap)
		.collect();
		assert_eq!(gaps, [false, true, false]);
		assert!(errors.read().is_none());
	}

	fn stream(millis: u64) -> cpal::StreamInstant {
		cpal::StreamInstant::from_millis(millis)
	}

	/// A callback the host timestamp cannot place, even one larger than a pool buffer, ends
	/// where it arrived, so no piece of it reads as captured after the arrival and an unmute
	/// after it skips all of it.
	#[tokio::test]
	async fn an_unplaceable_callback_ends_where_it_arrived() {
		let mut clock = StreamClock::new(Layout {
			sample_rate: 48_000,
			channels: 1,
		});
		// A capture mark after the callback names no capture instant.
		let info = cpal::InputCallbackInfo::new(cpal::InputStreamTimestamp {
			callback: stream(10),
			capture: stream(11),
		});
		let (mut writer, _errors, mut reader) = reader();
		let arrived = Instant::now().saturating_add(Duration::from_secs(1));
		// Two pool buffers, 170.666 ms at 48 kHz.
		let input = vec![0.25f32; 8_192];
		writer.write_f32(&input, clock.capture(&info, arrived, input.len()));

		let first = reader.rx.recv().await.unwrap();
		let second = reader.rx.recv().await.unwrap();
		assert_eq!(
			first.captured,
			arrived.checked_sub(Duration::from_micros(170_666)).unwrap()
		);
		assert_eq!(
			second.captured,
			first.captured.saturating_add(Duration::from_micros(85_333))
		);
		assert!(
			second.captured < arrived,
			"the callback's tail reads as captured after it arrived"
		);
	}

	/// A buffer without a capture time ends when it was read, or where the next one starts
	/// if that is earlier.
	#[test]
	fn an_unstamped_buffer_ends_by_its_read_and_the_next_buffer() {
		let read = Instant::now().saturating_add(Duration::from_secs(1));
		let ten = Duration::from_millis(10);
		assert_eq!(unstamped(read, None, 480, 48_000), read.checked_sub(ten).unwrap());
		let next = read.checked_sub(ten * 5).unwrap();
		assert_eq!(unstamped(read, Some(next), 480, 48_000), next.checked_sub(ten).unwrap());
		assert_eq!(
			unstamped(read, Some(read.saturating_add(ten)), 480, 48_000),
			read.checked_sub(ten).unwrap()
		);
		assert_eq!(unstamped(read, None, 480, 0), read, "a buffer of no rate has no length");
	}

	#[test]
	fn a_capture_timestamp_is_the_first_sample_not_the_callback() {
		let now = Instant::now();
		let placed = StreamClock::default()
			.place(stream(1_000), stream(980), now, Duration::ZERO)
			.unwrap();
		assert_eq!(now - placed, Duration::from_millis(20));
	}

	/// A host that marks the capture nearer the callback than the buffer is long would place
	/// the buffer's tail after it arrived, so it is placed to end at the arrival instead.
	#[test]
	fn a_buffer_ends_no_later_than_its_arrival() {
		let now = Instant::now().saturating_add(Duration::from_secs(1));
		let length = Duration::from_millis(10);
		let placed = StreamClock::default().place(stream(1_000), stream(996), now, length);
		assert_eq!(placed, now.checked_sub(length));

		let placed = StreamClock::default().place(stream(1_000), stream(980), now, length);
		assert_eq!(placed, now.checked_sub(Duration::from_millis(20)));
	}

	#[test]
	fn a_capture_mark_after_the_callback_is_unusable() {
		let now = Instant::now();
		assert!(
			StreamClock::default()
				.place(stream(10), stream(11), now, Duration::ZERO)
				.is_none()
		);
	}

	#[test]
	fn an_uptime_sized_capture_delay_is_unusable() {
		let now = Instant::now();
		let placed = StreamClock::default().place(stream(60_000), cpal::StreamInstant::ZERO, now, Duration::ZERO);
		assert!(placed.is_none());
	}

	#[test]
	fn a_zero_capture_delay_stamps_the_callback() {
		let now = Instant::now();
		assert_eq!(
			StreamClock::default().place(stream(5), stream(5), now, Duration::ZERO),
			Some(now)
		);
	}

	/// A callback the scheduler runs late is placed where the stream clock says its samples
	/// were captured, not where the closure ran.
	#[test]
	fn a_late_callback_keeps_its_stream_capture_time() {
		let start = Instant::now();
		let mut clock = StreamClock::default();
		for millis in [0, 10, 20] {
			let at = start.saturating_add(Duration::from_millis(millis));
			assert_eq!(
				clock.place(stream(millis), stream(millis), at, Duration::ZERO),
				Some(at)
			);
		}

		// Captured at 25 ms, stamped by the host at 30 ms, run at 55 ms.
		let placed = clock.place(
			stream(30),
			stream(25),
			start.saturating_add(Duration::from_millis(55)),
			Duration::ZERO,
		);
		let creep = Duration::from_millis(10) / MAX_DRIFT;
		assert_eq!(
			placed,
			Some(start.saturating_add(Duration::from_millis(25)).saturating_add(creep))
		);

		let on_time = start.saturating_add(Duration::from_millis(40));
		assert_eq!(
			clock.place(stream(40), stream(40), on_time, Duration::ZERO),
			Some(on_time)
		);
	}

	/// An open's first callback has nothing to predict it, so a late one is placed at its run
	/// time. The next callback that runs on time corrects the estimate.
	#[test]
	fn an_on_time_callback_corrects_a_late_first_one() {
		let start = Instant::now();
		let mut clock = StreamClock::default();
		let late = start.saturating_add(Duration::from_millis(30));
		assert_eq!(clock.place(stream(0), stream(0), late, Duration::ZERO), Some(late));

		let on_time = start.saturating_add(Duration::from_millis(40));
		assert_eq!(
			clock.place(stream(40), stream(40), on_time, Duration::ZERO),
			Some(on_time)
		);
	}

	/// A stream clock running slower than `Instant`, within the drift bound, is followed instead
	/// of leaving every later capture early.
	#[test]
	fn a_slow_stream_clock_is_followed() {
		let start = Instant::now();
		let mut clock = StreamClock::default();
		// 500 ppm slow: 10 ms on the stream clock is 10.005 ms of `Instant`.
		for index in 0..10_000u64 {
			let at = start.saturating_add(Duration::from_micros(10_005 * index));
			assert_eq!(
				clock.place(stream(10 * index), stream(10 * index), at, Duration::ZERO),
				Some(at)
			);
		}
	}

	const MIC: &str = "Test Mic";

	fn default_config() -> cpal::SupportedStreamConfig {
		supported(2, 48_000, cpal::SampleFormat::F32)
	}

	fn supported(channels: u16, rate: u32, format: cpal::SampleFormat) -> cpal::SupportedStreamConfig {
		cpal::SupportedStreamConfig::new(channels, rate, cpal::SupportedBufferSize::Unknown, format)
	}

	fn range(channels: u16, min: u32, max: u32, format: cpal::SampleFormat) -> cpal::SupportedStreamConfigRange {
		cpal::SupportedStreamConfigRange::new(channels, min, max, cpal::SupportedBufferSize::Unknown, format)
	}

	/// A device offering mono and stereo from 8 to 48 kHz as I16, and stereo at
	/// 44.1 to 48 kHz as F32.
	fn ranges() -> Vec<cpal::SupportedStreamConfigRange> {
		vec![
			range(1, 8_000, 48_000, cpal::SampleFormat::I16),
			range(2, 8_000, 48_000, cpal::SampleFormat::I16),
			range(2, 44_100, 48_000, cpal::SampleFormat::F32),
			// Unwritable formats are never picked, even when they match.
			range(1, 96_000, 96_000, cpal::SampleFormat::F64),
		]
	}

	fn request(sample_rate: Option<u32>, channels: Option<u32>) -> Config {
		Config {
			sample_rate,
			channels,
			..Default::default()
		}
	}

	fn selecting(inputs: &[u32]) -> Config {
		Config {
			inputs: Some(Inputs::new(inputs).unwrap()),
			..Default::default()
		}
	}

	fn pick(
		default: cpal::SupportedStreamConfig,
		ranges: Vec<cpal::SupportedStreamConfigRange>,
		config: &Config,
	) -> Result<Opening, Error> {
		negotiate(MIC, default, || Ok(ranges), config)
	}

	/// Negotiate a format that must not need the device's ranges.
	fn pick_default(default: cpal::SupportedStreamConfig, config: &Config) -> Opening {
		negotiate(MIC, default, || panic!("listed the ranges for the default"), config).unwrap()
	}

	fn unsupported(result: Result<Opening, Error>) -> String {
		match result {
			Err(Error::Unsupported(message)) => message,
			other => panic!("expected an unsupported format, got {other:?}"),
		}
	}

	#[test]
	fn a_remixable_default_opens_without_listing_ranges() {
		for config in [Config::default(), request(Some(48_000), Some(2)), selecting(&[1])] {
			let opening = pick_default(default_config(), &config);
			assert_eq!(opening.config, default_config());
			assert_eq!(opening.inputs, config.inputs);
		}
	}

	#[test]
	fn an_override_keeps_the_default_sample_format_when_it_can() {
		let opening = pick(default_config(), ranges(), &request(Some(44_100), None)).unwrap();
		assert_eq!(opening.config, supported(2, 44_100, cpal::SampleFormat::F32));
		assert_eq!(opening.inputs, None);
	}

	#[test]
	fn an_override_takes_another_sample_format_from_the_device_ranges() {
		let opening = pick(default_config(), ranges(), &request(None, Some(1))).unwrap();
		assert_eq!(opening.config, supported(1, 48_000, cpal::SampleFormat::I16));

		let opening = pick(default_config(), ranges(), &request(Some(16_000), None)).unwrap();
		assert_eq!(opening.config, supported(2, 16_000, cpal::SampleFormat::I16));
	}

	/// A request pinning a rate ranks ranges by the default's sample format, not by
	/// whether they also hold the default rate.
	#[test]
	fn a_pinned_rate_keeps_the_default_sample_format() {
		let ranges = vec![
			range(2, 44_100, 44_100, cpal::SampleFormat::F32),
			range(2, 8_000, 48_000, cpal::SampleFormat::I16),
		];
		let opening = pick(default_config(), ranges, &request(Some(44_100), None)).unwrap();
		assert_eq!(opening.config, supported(2, 44_100, cpal::SampleFormat::F32));
	}

	/// A default the callback cannot convert is never opened directly: the same
	/// layout in a writable format is.
	#[test]
	fn an_unwritable_default_opens_a_writable_format() {
		let default = supported(2, 48_000, cpal::SampleFormat::F64);
		let ranges = vec![
			range(2, 48_000, 48_000, cpal::SampleFormat::F64),
			range(2, 48_000, 48_000, cpal::SampleFormat::I32),
		];
		let opening = pick(default, ranges, &Config::default()).unwrap();
		assert_eq!(opening.config, supported(2, 48_000, cpal::SampleFormat::I32));
	}

	/// Without overrides, a multichannel default still opens as its first pair
	/// when the host lists no usable range or cannot list them at all.
	#[test]
	fn a_multichannel_default_opens_without_usable_ranges() {
		let default = supported(4, 48_000, cpal::SampleFormat::F32);
		let first_pair = Opening {
			config: default,
			inputs: Some(Inputs::stereo(0, 1)),
		};
		let failing = || Err(Error::Capture("no ranges".into()));
		assert_eq!(
			negotiate(MIC, default, failing, &Config::default()).unwrap(),
			first_pair
		);
		assert_eq!(pick(default, Vec::new(), &Config::default()).unwrap(), first_pair);
		// An inverted range names no rate, so it is skipped rather than clamped.
		let inverted = vec![range(2, 48_000, 44_100, cpal::SampleFormat::F32)];
		assert_eq!(pick(default, inverted, &Config::default()).unwrap(), first_pair);

		// Overrides, or a default the callback cannot convert, still need the ranges.
		assert!(negotiate(MIC, default, failing, &request(None, Some(2))).is_err());
		let unwritable = supported(4, 48_000, cpal::SampleFormat::F64);
		assert!(negotiate(MIC, unwritable, failing, &Config::default()).is_err());
	}

	/// The default rate outranks stereo over mono: 48 kHz mono keeps more of a
	/// microphone than 16 kHz stereo.
	#[test]
	fn the_default_rate_outranks_stereo() {
		let default = supported(4, 48_000, cpal::SampleFormat::F32);
		let ranges = vec![
			range(2, 8_000, 16_000, cpal::SampleFormat::F32),
			range(1, 48_000, 48_000, cpal::SampleFormat::F32),
		];
		let opening = pick(default, ranges, &Config::default()).unwrap();
		assert_eq!(opening.config, supported(1, 48_000, cpal::SampleFormat::F32));
	}

	/// A multichannel interface defaulting to four inputs opens its stereo format
	/// rather than a layout no mix can remix.
	#[test]
	fn a_multichannel_default_opens_the_stereo_format() {
		let default = supported(4, 48_000, cpal::SampleFormat::I32);
		let ranges = vec![
			range(4, 48_000, 48_000, cpal::SampleFormat::I16),
			range(1, 48_000, 48_000, cpal::SampleFormat::I16),
			range(2, 48_000, 48_000, cpal::SampleFormat::I16),
		];
		let opening = pick(default, ranges, &Config::default()).unwrap();
		assert_eq!(opening.config, supported(2, 48_000, cpal::SampleFormat::I16));
		assert_eq!(opening.inputs, None);
	}

	/// A device offering stereo or mono only away from its default rate opens one
	/// there, the mix resampling it. The rate nearest the default within the
	/// highest range keeps the most bandwidth.
	#[test]
	fn a_remixable_format_at_another_rate_beats_the_multichannel_default() {
		let default = supported(6, 48_000, cpal::SampleFormat::F32);
		let ranges = vec![
			range(6, 48_000, 48_000, cpal::SampleFormat::F32),
			range(1, 8_000, 16_000, cpal::SampleFormat::F32),
			range(1, 96_000, 192_000, cpal::SampleFormat::F32),
		];
		let opening = pick(default, ranges, &Config::default()).unwrap();
		assert_eq!(opening.config, supported(1, 96_000, cpal::SampleFormat::F32));
		assert_eq!(opening.inputs, None);
	}

	/// With no mono or stereo format at all, the first pair is delivered as stereo.
	#[test]
	fn a_device_without_a_remixable_format_delivers_its_first_pair() {
		let default = supported(4, 48_000, cpal::SampleFormat::F32);
		let ranges = vec![
			range(8, 48_000, 48_000, cpal::SampleFormat::F32),
			range(4, 44_100, 48_000, cpal::SampleFormat::F32),
		];
		let opening = pick(default, ranges, &Config::default()).unwrap();
		assert_eq!(opening.config, default);
		assert_eq!(opening.inputs, Some(Inputs::stereo(0, 1)));
	}

	/// An explicit channel count is the caller's, so it is delivered whole.
	#[test]
	fn a_requested_channel_count_delivers_every_channel() {
		let default = supported(4, 48_000, cpal::SampleFormat::F32);
		let opening = pick_default(default, &request(None, Some(4)));
		assert_eq!(
			opening,
			Opening {
				config: default,
				inputs: None
			}
		);
	}

	#[test]
	fn selected_inputs_open_the_fewest_channels_holding_them() {
		let default = supported(2, 48_000, cpal::SampleFormat::F32);
		let ranges = vec![
			range(8, 48_000, 48_000, cpal::SampleFormat::F32),
			range(4, 48_000, 48_000, cpal::SampleFormat::F32),
			range(2, 48_000, 48_000, cpal::SampleFormat::F32),
		];
		let opening = pick(default, ranges, &selecting(&[3, 2])).unwrap();
		assert_eq!(opening.config, supported(4, 48_000, cpal::SampleFormat::F32));
		assert_eq!(opening.inputs, Some(Inputs::stereo(3, 2)));
	}

	#[test]
	fn an_input_beyond_every_format_is_refused() {
		let message = unsupported(pick(default_config(), ranges(), &selecting(&[0, 2])));
		assert!(message.contains("any rate with at least 3 channels"), "{message}");

		// The last input plus one must not wrap.
		let message = unsupported(pick(default_config(), ranges(), &selecting(&[u32::MAX])));
		assert!(message.contains("at least 4294967296 channels"), "{message}");
	}

	#[test]
	fn an_unsupported_sample_rate_is_refused_with_context() {
		let message = unsupported(pick(default_config(), ranges(), &request(Some(96_000), None)));
		assert!(message.contains(MIC), "{message}");
		assert!(message.contains("96000 Hz with at least 1 channels"), "{message}");
		assert!(message.contains("1 channels at 8000-48000 Hz (i16)"), "{message}");
		assert!(!message.contains("f64"), "{message}");
	}

	#[test]
	fn a_channel_count_beyond_u16_does_not_wrap() {
		// 65537 narrowed to u16 is 1, which the device supports.
		let message = unsupported(pick(default_config(), ranges(), &request(None, Some(65_537))));
		assert!(message.contains("any rate with 65537 channels"), "{message}");
	}

	#[test]
	fn a_device_with_no_usable_ranges_is_refused() {
		let ranges = vec![range(1, 8_000, 48_000, cpal::SampleFormat::F64)];
		let message = unsupported(pick(default_config(), ranges, &request(None, Some(1))));
		assert!(message.contains("no usable format"), "{message}");
	}

	#[test]
	fn inputs_are_never_empty_and_name_their_layout() {
		assert_eq!(Inputs::mono(3).channels(), [3]);
		assert_eq!(Inputs::mono(3).layout(), crate::Layout::Mono);
		assert_eq!(Inputs::stereo(2, 3).channels(), [2, 3]);
		assert_eq!(Inputs::stereo(2, 3).layout(), crate::Layout::Stereo);
		assert_eq!(Inputs::new([1]).unwrap(), Inputs::mono(1));
		assert_eq!(Inputs::try_from(vec![0, 1]).unwrap(), Inputs::stereo(0, 1));

		let three = Inputs::new(vec![4, 0, 4]).unwrap();
		assert_eq!(three.channels(), [4, 0, 4]);
		assert_eq!(three.layout(), crate::Layout::Discrete(3.try_into().unwrap()));
		assert_eq!(three.width(), 5);
		assert_eq!(Inputs::mono(u32::MAX).width(), 1 << 32);

		assert!(matches!(Inputs::new(Vec::new()), Err(Error::Unsupported(_))));
		assert!(matches!(Inputs::try_from(Vec::new()), Err(Error::Unsupported(_))));
	}

	#[test]
	fn selection_picks_inputs_from_every_frame() {
		let select = Select::new(4, &Inputs::new([3, 0, 3]).unwrap()).unwrap();
		let mut output = vec![9.0];
		select.extend(
			&[0.0, 1.0, 2.0, 3.0, 10.0, 11.0, 12.0, 13.0],
			|sample| sample,
			&mut output,
		);
		assert_eq!(output, [9.0, 3.0, 0.0, 3.0, 13.0, 10.0, 13.0]);
		// Eight dropped device samples are two frames, so six delivered samples.
		assert_eq!(select.samples(8), 6);
		// Saturates rather than wrapping when the selection outnumbers the frame.
		let select = Select::new(1, &Inputs::new([0, 0]).unwrap()).unwrap();
		assert_eq!(select.samples(u64::MAX), u64::MAX);

		assert!(matches!(Select::new(4, &Inputs::mono(4)), Err(Error::Unsupported(_))));
	}

	fn loopback(channels: Option<u32>, inputs: Inputs) -> Config {
		Config {
			source: Source::System,
			channels,
			inputs: Some(inputs),
			..Default::default()
		}
	}

	/// A channel count too small for the inputs is refused before any hardware
	/// opens: `open` returns without a device, so this runs on any host.
	#[tokio::test]
	async fn contradictory_inputs_are_refused_before_opening() {
		let config = Config {
			channels: Some(2),
			inputs: Some(Inputs::mono(2)),
			..request(None, None)
		};
		for config in [
			config,
			loopback(None, Inputs::stereo(1, 2)),
			loopback(Some(1), Inputs::stereo(0, 1)),
			Config {
				source: Source::App("missing".into()),
				..loopback(None, Inputs::mono(2))
			},
		] {
			let message = match open(&config).await {
				Err(Error::Unsupported(message)) => message,
				Err(other) => panic!("expected an unsupported request, got {other:?}"),
				Ok(_) => panic!("opened a contradictory request"),
			};
			assert!(message.contains("audio capture inputs"), "{message}");
		}

		// Inputs the default loopback width holds, or a microphone left free to
		// pick its width, pass.
		validate(&loopback(None, Inputs::stereo(1, 0))).unwrap();
		validate(&loopback(Some(4), Inputs::mono(3))).unwrap();
		validate(&selecting(&[7])).unwrap();
		validate(&Config {
			channels: Some(8),
			..selecting(&[7])
		})
		.unwrap();
	}

	/// A four-input interface delivering mono or stereo cancels echo at the
	/// delivered count: the canceller refuses the device's four channels, and only
	/// selected samples reach it and the readers.
	#[cfg(all(feature = "capture", feature = "playback"))]
	#[tokio::test]
	async fn echo_cancellation_attaches_at_the_delivered_channels() {
		let control = crate::aec::Control::new(
			std::sync::Arc::new(crate::playback::Shared::default()),
			crate::aec::Config::default(),
		)
		.unwrap();
		let opened = Layout {
			sample_rate: 48_000,
			channels: 4,
		};
		let config = Config {
			aec: Some(control.clone()),
			..Default::default()
		};
		assert!(pipeline(opened, None, &config).is_err());

		// 512 frames: one 480-frame (10 ms) canceller block, 32 frames left pending.
		let frames = vec![0.25f32; 512 * 4];
		for (inputs, channels) in [(Inputs::mono(1), 1), (Inputs::stereo(2, 3), 2)] {
			let (layout, mut writer, mut reader) = pipeline(opened, Some(&inputs), &config).unwrap();
			assert_eq!(layout.channels, channels);

			writer.write_f32(&frames, Instant::now());
			assert_eq!(control.pending_samples(), 32 * channels as usize);
			let samples = reader.recv().await.unwrap();
			assert_eq!(samples.data.len(), 512 * channels as usize);
			// Releases the attachment for the next pass.
			drop(writer);
		}
	}

	/// A selected pair reaches readers as stereo, the layout a bus remixes, and a
	/// device gap stays counted in delivered samples.
	#[tokio::test(start_paused = true)]
	async fn a_selected_pair_is_delivered_as_stereo() {
		let samples = kio::Queue::new();
		let producer = Producer::from_stream(
			Stream::Test {
				layout: Layout {
					sample_rate: 48_000,
					channels: 4,
				},
				samples: samples.clone(),
			},
			Source::default(),
			Some(Inputs::stereo(2, 3)),
			#[cfg(feature = "filter")]
			&crate::filter::Chain::default(),
		)
		.unwrap();
		let mut reader = producer.consume();
		assert_eq!(reader.input().layout, crate::Layout::Stereo);

		let frames: Vec<f32> = (0..8).map(|sample| sample as f32).collect();
		samples.try_push(Ok(Samples::plain(frames, false, 0))).unwrap();
		tokio::select! {
			result = producer.run() => panic!("capture stopped: {result:?}"),
			buffer = reader.read() => assert_eq!(&*buffer.unwrap().data, [2.0, 3.0, 6.0, 7.0]),
		}
	}

	fn four_inputs(inputs: Option<Inputs>) -> Producer {
		let layout = Layout {
			sample_rate: 48_000,
			channels: 4,
		};
		let stream = Stream::Test {
			layout,
			samples: kio::Queue::new(),
		};
		Producer::from_stream(
			stream,
			Source::default(),
			inputs,
			#[cfg(feature = "filter")]
			&crate::filter::Chain::default(),
		)
		.unwrap()
	}

	/// A stereo bus refuses four discrete inputs, but takes one of them.
	#[test]
	fn a_selected_input_feeds_the_bus() {
		let (bus, _driver) = crate::bus::Bus::new(crate::bus::Config::default()).unwrap();
		let strip = crate::bus::Strip::default;
		assert!(bus.capture(four_inputs(None).consume(), strip()).is_err());
		assert!(
			bus.capture(four_inputs(Some(Inputs::mono(1))).consume(), strip())
				.is_ok()
		);
	}

	#[test]
	fn a_refused_open_names_the_device_and_format() {
		let layout = Layout {
			sample_rate: 44_100,
			channels: 1,
		};

		let failure = opening_error(cpal::Error::new(cpal::ErrorKind::UnsupportedConfig), MIC, layout);
		match failure {
			Error::Unsupported(message) => {
				assert!(message.contains("Test Mic at 44100 Hz with 1 channels"), "{message}")
			}
			other => panic!("expected an unsupported format, got {other:?}"),
		}

		let failure = opening_error(cpal::Error::new(cpal::ErrorKind::DeviceBusy), MIC, layout);
		match failure {
			Error::Capture(message) => assert!(message.contains("Test Mic at 44100 Hz with 1 channels"), "{message}"),
			other => panic!("expected a capture failure, got {other:?}"),
		}
	}
}
