//! Play decoded PCM out a speaker, via [`cpal`] (CoreAudio / WASAPI / ALSA).
//!
//! The playback counterpart to `capture`, and where a
// `capture` is deliberately not a doc link: the module is behind its own
// feature, so a link to it fails the `-D warnings` rustdoc build of a
// playback-only build (what `moq-cli`'s `play` enables).
//! [`decode::Consumer`](crate::decode::Consumer) ends up:
//!
//! ```no_run
//! # async fn example(mut audio: moq_audio::decode::Consumer) -> Result<(), moq_audio::Error> {
//! use moq_audio::playback;
//!
//! let engine = playback::Engine::open(playback::Config::default()).await?;
//! let mut input = playback::Input::default();
//! input.sample_rate = audio.sample_rate();
//! input.layout = audio.layout();
//!
//! let mut sink = engine.sink(input)?;
//!
//! while let Some(event) = audio.read().await? {
//!     let moq_audio::decode::Read::Frame(frame) = event else { continue };
//!     let write = sink.write(&frame.data)?;
//!     if write.dropped_sample_frames > 0 {
//!         eprintln!("dropped {} live audio frames", write.dropped_sample_frames);
//!     }
//! }
//! sink.finish().await;
//! # Ok(())
//! # }
//! ```
//!
//! [`Engine`] owns the output device and [`Sink`] is one stream playing through
//! it. That split is deliberate: a call with several participants mixes into one
//! device stream rather than opening one per speaker, which is what the device
//! wants and what echo cancellation will need a single mixed reference from.
//!
//! The device is not the caller's problem. Opening it, renegotiating its format,
//! resampling to its rate, and reopening it after it disappears all happen on a
//! driver thread behind [`Engine`]; a [`Sink`] keeps taking writes throughout,
//! and its samples land wherever the device currently is.

mod device;
mod driver;
mod mixer;
mod observe;
mod sink;

use std::sync::Arc;

pub use device::{Device, devices};
pub use observe::{Gap, Observation, Observer, Stall};
pub use sink::{Control, Drain, Input, Sink, Stats, Write};

#[cfg(all(feature = "capture", feature = "playback"))]
pub(crate) use driver::Shared;
#[cfg(all(feature = "capture", feature = "playback"))]
pub(crate) use mixer::REFERENCE_CHANNELS;

use crate::Error;

/// Playback configuration.
///
/// `#[non_exhaustive]`: construct via [`Config::default`] and set fields, so new
/// options can be added without breaking callers.
#[derive(Clone, Debug, Default)]
#[non_exhaustive]
pub struct Config {
	/// Output device, by the id [`devices`] reports. `None` opens the system
	/// default.
	pub device: Option<String>,
}

/// An open output device, mixing up to 64 [`Sink`]s into it.
///
/// Cheap to clone; every clone drives the same device. The device closes once
/// the last clone and the last [`Sink`] are dropped.
#[derive(Clone)]
pub struct Engine {
	shared: Arc<driver::Shared>,
	handle: Arc<Handle>,
}

/// The driver thread's lifeline, shared by every [`Engine`] clone and every
/// [`Sink`]. Dropping the last one shuts the thread down and closes the device,
/// which is why a `Sink` outliving its `Engine` still plays.
pub(crate) struct Handle {
	commands: driver::Commands,
}

impl Handle {
	/// Nudge the driver to collect retired sinks and retry anything the mixer's
	/// command queue was too full to take.
	pub(crate) fn wake(&self) {
		self.commands.sync();
	}
}

impl Drop for Handle {
	fn drop(&mut self) {
		self.commands.shutdown();
	}
}

impl Engine {
	/// Open the output device described by `config`.
	///
	/// Fails if there is no such device, or none at all. Later failures are the
	/// driver's problem, not the caller's: it reopens the device with backoff
	/// and existing sinks pick up where they left off.
	pub async fn open(config: Config) -> Result<Self, Error> {
		let (commands, requests) = driver::channel();
		let (opened, ready) = tokio::sync::oneshot::channel();

		let shared = Arc::new(driver::Shared::default());
		// The audio thread cannot wake the observer itself, so it asks the driver to.
		shared.observe.wake_with(commands.clone());
		// A canceller holds no `Handle`, so `Shared` is where it reaches the
		// driver to ask for a retry.
		#[cfg(all(feature = "capture", feature = "playback"))]
		shared.wake_with(commands.clone());

		let engine = Self {
			handle: Arc::new(Handle {
				commands: commands.clone(),
			}),
			shared: shared.clone(),
		};

		// Everything slow or fallible about the device happens here, off the async
		// runtime: opening it, switching it, and rebuilding it after an error.
		std::thread::Builder::new()
			.name("moq-audio-playback".into())
			.spawn(move || driver::run(requests, commands, shared, config.device, opened))
			.map_err(|err| Error::Playback(format!("cannot spawn the playback thread: {err}")))?;

		ready
			.await
			.map_err(|_| Error::Playback("the playback thread stopped".into()))??;

		Ok(engine)
	}

	/// Add a stream to the mix, taking PCM in the layout `input` describes.
	///
	/// Independent of the device: several sinks can play at different rates and
	/// layouts, and each is resampled and remixed to the device's on its way to
	/// the mix. One device
	/// mixes up to 64 of them, past which this returns an error rather than
	/// handing back a sink that plays nothing.
	pub fn sink(&self, input: Input) -> Result<Sink, Error> {
		let sink = self
			.shared
			.add(|id, rate, bus| sink::new(id, rate, bus, input, self.shared.clone(), self.handle.clone()))?;

		// Covers the case where the mixer's command queue was momentarily full,
		// so a sink is never left silently unmixed.
		self.handle.wake();
		Ok(sink)
	}

	/// Watch what this engine plays: every buffer the device pulls, counted in
	/// 128-frame quanta on the audio thread without blocking it.
	///
	/// Returns [`Error::Busy`] while another observer from this engine is alive.
	pub fn observe(&self) -> Result<Observer, Error> {
		Observer::new(self.shared.observe.clone())
	}

	/// Build echo-cancellation controls for this engine and one microphone.
	///
	/// Hand a clone to [`capture::Config::aec`](crate::capture::Config::aec) and
	/// keep another for UI toggles. Only one control set can own this engine's
	/// reference; a second call returns [`Error::Busy`] until every control and
	/// microphone attachment from the first is dropped.
	///
	/// Requires the `capture` and `playback` features.
	#[cfg(all(feature = "capture", feature = "playback"))]
	pub fn canceller(&self, config: crate::aec::Config) -> Result<crate::aec::Control, Error> {
		crate::aec::Control::new(self.shared.clone(), config)
	}

	/// Move playback to the device `config` names, or back to the system default
	/// when [`Config::device`] is `None`.
	///
	/// Takes the same [`Config`] as [`open`](Self::open) rather than a bare
	/// device id, so a future playback option applies to a switch without
	/// changing this signature.
	///
	/// Sinks survive the move: they keep the same handles and resample to the
	/// new device's rate. Returns an error, and stays on no device, if the
	/// requested one can't be opened. Also returns immediately with an error if
	/// the driver already has its bounded maximum of switches waiting.
	pub async fn switch(&self, config: Config) -> Result<(), Error> {
		let (reply, response) = tokio::sync::oneshot::channel();
		self.handle.commands.switch(config.device, reply)?;

		response
			.await
			.map_err(|_| Error::Playback("the playback thread stopped".into()))?
	}
}
