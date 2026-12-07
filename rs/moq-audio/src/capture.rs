//! Audio capture: a microphone via [`cpal`] (pure-Rust: CoreAudio / WASAPI /
//! ALSA), system audio via ScreenCaptureKit on macOS or WASAPI process loopback
//! on Windows, or one application's audio on Windows.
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

use std::task::Poll;
use std::time::Duration;

use cpal::traits::{DeviceTrait, HostTrait, StreamTrait};
use moq_net::clock::Instant;
use ringbuf::traits::Producer as _;

use crate::Error;

mod buffer;
mod fanout;
pub use fanout::{Buffer, Consumer};
#[cfg(any(target_os = "macos", target_os = "windows"))]
mod channel;
mod permission;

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

	/// System (desktop) audio: everything the machine is playing, minus this
	/// process. Supported on macOS, where it needs the Screen Recording
	/// permission since that's the API Apple exposes it through, and on Windows.
	System,

	/// One application's audio, by the id [`apps`] reports, including the
	/// processes it started. Opening fails with [`Error::Device`] unless exactly
	/// one instance of the application is running, and capture ends when that
	/// instance exits. Windows only.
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
/// of opening at another one. Leave them `None` to take the device's default;
/// the [`encode::Producer`](crate::encode::Producer) resamples and remixes to the
/// codec format either way.
///
/// `#[non_exhaustive]`: construct via [`Config::default`] and set fields, so
/// new options can be added without breaking callers.
#[derive(Clone, Debug, Default)]
#[non_exhaustive]
pub struct Config {
	/// What to capture.
	pub source: Source,
	/// Samples per second the device must capture at. `None` takes its default.
	pub sample_rate: Option<u32>,
	/// Channels the device must capture. `None` takes its default.
	pub channels: Option<u32>,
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
	#[cfg(any(target_os = "windows", target_os = "macos"))]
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
	any(target_os = "windows", all(test, not(target_os = "macos"))),
	expect(
		clippy::large_enum_variant,
		reason = "a loopback or synthetic stream holds less than a microphone; one enum per capture"
	)
)]
pub(crate) enum Stream {
	Microphone(Microphone),
	#[cfg(target_os = "macos")]
	System(screencapture::SystemAudio),
	#[cfg(target_os = "windows")]
	Loopback(wasapi::Loopback),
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
			Self::System(_) => None,
			#[cfg(target_os = "windows")]
			Self::Loopback(_) => None,
		}
	}

	/// The PCM layout this opened stream actually delivers.
	pub(crate) fn layout(&self) -> Layout {
		match self {
			Self::Microphone(mic) => mic.layout,
			#[cfg(test)]
			Self::Test { layout, .. } => *layout,
			#[cfg(target_os = "macos")]
			Self::System(system) => system.layout(),
			#[cfg(target_os = "windows")]
			Self::Loopback(loopback) => loopback.layout(),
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
			Self::System(system) => Ok(system.read().await),
			#[cfg(target_os = "windows")]
			Self::Loopback(loopback) => loopback.read().await,
		}
	}
}

/// Open the capture source described by `config`.
pub(crate) async fn open(config: &Config) -> Result<Stream, Error> {
	match &config.source {
		Source::Microphone(device) => Ok(Stream::Microphone(Microphone::open(device.as_deref(), config).await?)),
		#[cfg(target_os = "macos")]
		Source::System => Ok(Stream::System(
			screencapture::SystemAudio::open(config.sample_rate, config.channels).await?,
		)),
		#[cfg(target_os = "windows")]
		Source::System => Ok(Stream::Loopback(
			wasapi::Loopback::open(wasapi::Target::System, config.sample_rate, config.channels).await?,
		)),
		#[cfg(not(any(target_os = "macos", target_os = "windows")))]
		Source::System => Err(Error::Unsupported(
			"system audio capture is only supported on macOS and Windows".into(),
		)),
		#[cfg(target_os = "windows")]
		Source::App(id) => Ok(Stream::Loopback(
			wasapi::Loopback::open(wasapi::Target::App(id.clone()), config.sample_rate, config.channels).await?,
		)),
		#[cfg(not(target_os = "windows"))]
		Source::App(_) => Err(Error::Unsupported(
			"application audio capture is only supported on Windows".into(),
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
}

impl Producer {
	/// Open the selected device once and fix the layout for all consumers.
	pub async fn open(config: Config) -> Result<Self, Error> {
		let stream = open(&config).await?;
		Self::from_stream(stream, config.source)
	}

	fn from_stream(stream: Stream, source: Source) -> Result<Self, Error> {
		let layout = stream.layout();
		let mut input = crate::encode::Input::new(layout.sample_rate, device_layout(layout.channels)?);
		input.format = crate::Format::F32;
		let shared = fanout::Producer::new(input, source, stream.device().cloned());
		Ok(Self { stream, shared })
	}

	/// Start an independent reader at the next captured buffer.
	pub fn consume(&self) -> Consumer {
		self.shared.consume()
	}

	/// Deliver capture until the device stops or fails, reporting the same error to every reader.
	///
	/// Dropping this future releases the device. On macOS, run it on a local
	/// task because ScreenCaptureKit owns Objective-C handles across awaits.
	pub async fn run(mut self) -> Result<(), Error> {
		// A gap reported by an empty buffer still belongs before the next samples.
		let mut gap = false;
		let mut dropped_samples = 0u64;
		let error = loop {
			match self.stream.read().await {
				Ok(Some(samples)) => {
					gap |= samples.gap;
					dropped_samples = dropped_samples.saturating_add(samples.dropped_samples);
					if samples.data.is_empty() {
						continue;
					}
					// Return the callback pool allocation before publishing. A retained reader
					// can own an Arc indefinitely without starving the realtime buffer pool.
					let buffer = Buffer {
						data: samples.data.as_slice().into(),
						captured: samples.captured,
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

/// Native device futures must remain spawnable wherever the backend permits it.
#[cfg(not(target_os = "macos"))]
#[allow(dead_code, reason = "compile-time Send assertions, never called")]
fn assert_capture_send(config: Config, producer: Producer) {
	fn is_send<T: Send>(_: &T) {}
	is_send(&Producer::open(config));
	is_send(&producer.run());
}

/// A channel count alone cannot identify the speakers of a microphone array.
fn device_layout(channels: u32) -> Result<crate::Layout, Error> {
	match std::num::NonZeroU32::new(channels) {
		Some(count) if channels > 2 => Ok(crate::Layout::Discrete(count)),
		_ => crate::Layout::from_channels(channels),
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
	/// The format cpal negotiated for this stream generation.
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

		let (device, current, sample_format, stream_config) = resolve(selector, config)?;
		let sample_rate = stream_config.sample_rate;
		let channels = u32::from(stream_config.channels);
		let layout = Layout { sample_rate, channels };
		let opening = |err| opening_error(err, &device.to_string(), layout);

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

		let (mut writer, rx) = buffer::channel(
			channels as usize,
			sample_rate,
			#[cfg(all(feature = "capture", feature = "playback"))]
			aec,
		);
		let error_tx = kio::Producer::new(None);
		let errors = error_tx.consume();
		let mut reader = MicrophoneReader { rx, errors };

		// The callback runs on cpal's realtime audio thread. Every format writes
		// into the same preallocated bounded pool.
		let mut clock = StreamClock::new(layout);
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

		tracing::info!(device = %device, sample_rate, channels, "opened microphone");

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
pub async fn devices() -> Result<Vec<Device>, Error> {
	blocking(list).await
}

/// An application reported by [`apps`].
#[derive(Clone, Debug, PartialEq, Eq)]
#[non_exhaustive]
pub struct App {
	/// Opaque identifier that stays the same when the application restarts: pass
	/// to [`Source::App`]. On Windows, a packaged app's application user model id,
	/// otherwise the executable's path.
	pub id: String,
	/// Human-readable name: the executable's file stem, e.g. "chrome".
	pub name: String,
}

impl App {
	/// The [`Source`] that captures this application's audio.
	pub fn source(&self) -> Source {
		Source::App(self.id.clone())
	}
}

/// List the applications whose audio [`Source::App`] can capture: those with a
/// running process that has opened an audio output, quiet or not, and exactly
/// one running instance, so each opens. Windows only.
pub async fn apps() -> Result<Vec<App>, Error> {
	#[cfg(target_os = "windows")]
	{
		wasapi::apps().await
	}
	#[cfg(not(target_os = "windows"))]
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
		for device in inputs {
			let device_id = match device.id() {
				Ok(device_id) => device_id,
				Err(err) => {
					tracing::debug!(host = id.name(), error = %err, "skipping an input device with no id");
					continue;
				}
			};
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

/// Resolve the input device and its negotiated stream config from `config`.
fn resolve(
	selector: Option<&str>,
	config: &Config,
) -> Result<(cpal::Device, Device, cpal::SampleFormat, cpal::StreamConfig), Error> {
	let host = cpal::default_host();
	let default = host.default_input_device().and_then(|device| device.id().ok());
	let (device, id) = match selector {
		// `Host::device_by_id` searches outputs too, so match against the inputs
		// ourselves: an output id must not resolve as a microphone.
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
	// Enumerate only for an override: the default needs no range check, and a
	// host that cannot list its ranges can still open its default.
	let supported = if config.sample_rate.is_none() && config.channels.is_none() {
		supported
	} else {
		let ranges = device.supported_input_configs().map_err(capture_err)?;
		negotiate(&device.to_string(), supported, ranges, config)?
	};
	Ok((device, current, supported.sample_format(), supported.config()))
}

/// Pick the device format matching `config`'s overrides from the `ranges` the
/// device reports, refusing a format it cannot capture rather than substituting
/// the nearest one.
fn negotiate(
	device: &str,
	default: cpal::SupportedStreamConfig,
	ranges: impl IntoIterator<Item = cpal::SupportedStreamConfigRange>,
	config: &Config,
) -> Result<cpal::SupportedStreamConfig, Error> {
	// Compare in u32 so an out-of-range channel count matches nothing instead of
	// wrapping when narrowed to cpal's u16.
	let sample_rate = config.sample_rate.unwrap_or(default.sample_rate());
	let channels = config.channels.unwrap_or(u32::from(default.channels()));
	if sample_rate == default.sample_rate() && channels == u32::from(default.channels()) {
		return Ok(default);
	}

	let mut usable: Vec<_> = ranges
		.into_iter()
		.filter(|range| writable(range.sample_format()))
		.collect();
	let preferred = |range: &cpal::SupportedStreamConfigRange| range.sample_format() == default.sample_format();
	let best = usable
		.iter()
		.filter(|range| u32::from(range.channels()) == channels && range.contains_rate(sample_rate))
		// Keep the default's sample format when it can, then take cpal's preference.
		.max_by(|a, b| {
			preferred(a)
				.cmp(&preferred(b))
				.then_with(|| a.cmp_default_heuristics(b))
		});
	if let Some(best) = best {
		return Ok(best.with_sample_rate(sample_rate));
	}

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
		"microphone {device} cannot capture {sample_rate} Hz with {channels} channels; it supports {supported}"
	)))
}

/// Sample formats the capture callback converts to `f32`.
fn writable(format: cpal::SampleFormat) -> bool {
	matches!(
		format,
		cpal::SampleFormat::F32 | cpal::SampleFormat::I16 | cpal::SampleFormat::U16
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
		cpal::SupportedStreamConfig::new(2, 48_000, cpal::SupportedBufferSize::Unknown, cpal::SampleFormat::F32)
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
			range(1, 96_000, 96_000, cpal::SampleFormat::I32),
		]
	}

	fn request(sample_rate: Option<u32>, channels: Option<u32>) -> Config {
		Config {
			sample_rate,
			channels,
			..Default::default()
		}
	}

	fn unsupported(result: Result<cpal::SupportedStreamConfig, Error>) -> String {
		match result {
			Err(Error::Unsupported(message)) => message,
			other => panic!("expected an unsupported format, got {other:?}"),
		}
	}

	#[test]
	fn requesting_the_default_keeps_it() {
		let config = negotiate(MIC, default_config(), [], &request(Some(48_000), Some(2))).unwrap();
		assert_eq!(config, default_config());
	}

	#[test]
	fn an_override_keeps_the_default_sample_format_when_it_can() {
		let config = negotiate(MIC, default_config(), ranges(), &request(Some(44_100), None)).unwrap();
		assert_eq!(config.sample_rate(), 44_100);
		assert_eq!(config.channels(), 2);
		assert_eq!(config.sample_format(), cpal::SampleFormat::F32);
	}

	#[test]
	fn an_override_takes_another_sample_format_from_the_device_ranges() {
		let config = negotiate(MIC, default_config(), ranges(), &request(None, Some(1))).unwrap();
		assert_eq!(config.sample_rate(), 48_000);
		assert_eq!(config.channels(), 1);
		assert_eq!(config.sample_format(), cpal::SampleFormat::I16);

		let config = negotiate(MIC, default_config(), ranges(), &request(Some(16_000), None)).unwrap();
		assert_eq!(config.sample_rate(), 16_000);
		assert_eq!(config.channels(), 2);
		assert_eq!(config.sample_format(), cpal::SampleFormat::I16);
	}

	#[test]
	fn an_unsupported_sample_rate_is_refused_with_context() {
		let message = unsupported(negotiate(MIC, default_config(), ranges(), &request(Some(96_000), None)));
		assert!(message.contains(MIC), "{message}");
		assert!(message.contains("96000 Hz with 2 channels"), "{message}");
		assert!(message.contains("1 channels at 8000-48000 Hz (i16)"), "{message}");
		assert!(!message.contains("i32"), "{message}");
	}

	#[test]
	fn a_channel_count_beyond_u16_does_not_wrap() {
		// 65537 narrowed to u16 is 1, which the device supports.
		let message = unsupported(negotiate(MIC, default_config(), ranges(), &request(None, Some(65_537))));
		assert!(message.contains("48000 Hz with 65537 channels"), "{message}");
	}

	#[test]
	fn a_device_with_no_usable_ranges_is_refused() {
		let ranges = [range(1, 8_000, 48_000, cpal::SampleFormat::I32)];
		let message = unsupported(negotiate(MIC, default_config(), ranges, &request(None, Some(1))));
		assert!(message.contains("no usable format"), "{message}");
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
