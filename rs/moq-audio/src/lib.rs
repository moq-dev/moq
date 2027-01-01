// Only these builds have a backlog, so an unconditional expectation fails elsewhere.
#![cfg_attr(
	any(target_os = "windows", all(target_os = "macos", feature = "capture")),
	expect(
		clippy::undocumented_unsafe_blocks,
		reason = "legacy backlog in the Media Foundation, WASAPI, and ScreenCaptureKit backends"
	)
)]

//! Native audio capture, encoding, and decoding for Media over QUIC.
//!
//! Counterpart to [`moq-video`](https://crates.io/crates/moq-video) for audio
//! tracks, and shaped the same way. Sits on top of [`moq_mux`] and [`hang`] and
//! adds the missing piece for native callers: Rust-native Opus and uncompressed
//! PCM codecs that turn raw samples into HANG audio tracks and back, plus AAC-LC,
//! which is what the gateways (RTMP, SRT, HLS, gstreamer) publish. AAC-LC up to
//! 7.1 and HE-AAC signaled in the config decode on every platform, in software
//! where the OS has no decoder. On Apple platforms AudioToolbox also decodes MP3
//! and FLAC. AAC encodes through a platform encoder, or in software on hosts
//! without one, such as Linux.
//!
//! - `capture` describes an audio source (`capture::Config`) and grabs buffers
//!   per platform: a microphone via cpal (CoreAudio / WASAPI / ALSA) everywhere,
//!   or system audio or one application's audio via ScreenCaptureKit on macOS,
//!   WASAPI process loopback on Windows, or PipeWire on Linux (with `pipewire`).
//!   `capture::Source` picks between them, and `capture::devices` and
//!   `capture::apps` list the inputs and applications and hand back the ids it
//!   takes. Open `capture::Producer` once, give each bus or encoder a consumer,
//!   and drive its `run` alongside them. Requires the `capture` feature:
//!   they don't exist in a default build.
//! - [`encode`] encodes PCM and publishes it through `moq_mux::container`,
//!   registering the rendition in the `hang` catalog. Two entry points:
//!   - `encode::publish_capture` publishes an already-open capture consumer,
//!     returning a `Publication` that reports its state and level, and the
//!     `Driver` that encodes. Its rendition is registered before processing
//!     samples. By default (`encode::Capture::on_demand`), capture keeps
//!     running while raw audio waits for a subscriber, which then encodes that
//!     history and continues live; turn it off to encode continuously.
//!   - [`encode::Producer`] publishes PCM you hand it.
//! - [`decode`] subscribes to an encoded track and decodes it back to PCM.
//!   [`decode::Consumer`] is the mirror of [`encode::Producer`]. It reads AAC
//!   too, since a broadcast that came in through a gateway is AAC rather than one
//!   of the codecs we encode in software.
//! - `playback` plays decoded PCM out a speaker. `playback::Engine` owns the
//!   output device and mixes the `playback::Sink`s registered with it, so one
//!   device serves every track in a call. Requires the `playback` feature, so
//!   these names are unlinked here too.
//! - [`playout`] places a decoded track on a shared presentation clock, as a
//!   native player plays it beside video, writing to a [`bus`] or any
//!   [`playout::Output`]. Only its `playback` output needs the `playback` feature.
//! - `filter` runs a per-source chain of noise suppression, gate,
//!   compressor, limiter, and ducking on a capture before it fans out. Enable the
//!   `filter` feature to use it with `capture::Config::filters`.
//! - `bus` mixes any number of PCM sources, each with its own gain, mute, pan,
//!   sync delay, and meter, into several mixes advanced on the caller's own
//!   clock: a studio's program audio and its return feeds.
//! - `aec` keeps the speaker out of the microphone, which is what a conference
//!   on a laptop needs to not send itself back. [`aec::Processor`] processes PCM
//!   supplied by any audio stack without enabling device features. With both
//!   `capture` and `playback`, `playback::Engine::canceller` wires it to
//!   `capture::Config::aec`.
//!
//! [`Format`] mirrors WebCodecs `AudioData.format`; the helpers convert between
//! any supported layout and the interleaved `f32` representation libopus
//! expects. [`Frame`] is a thin owned buffer: a timestamp, a payload, and the
//! [`Activity`] it was decoded from, which is how a caller tells coded audio
//! from the frames an Opus sender withholds while its input is silent. PCM
//! layout lives on the producer / consumer via [`encode::Input`] /
//! [`decode::Output`], not on each frame, so callers can't drift between calls.

#![cfg_attr(
	test,
	expect(
		deprecated,
		reason = "tests end groups without a declared end until 0.23 removes the call"
	)
)]

#[cfg(test)]
mod allocation;

/// The one output a codec that holds nothing returns for each call.
#[cfg(test)]
pub(crate) fn single<T: std::fmt::Debug>(outputs: Vec<T>) -> T {
	let [output] = <[T; 1]>::try_from(outputs).expect("exactly one output");
	output
}

mod aac;
mod activity;
#[cfg(any(target_os = "macos", target_os = "ios"))]
mod audiotoolbox;
mod comfort;
#[cfg(test)]
mod differential;
mod error;
mod format;
mod frame;
#[cfg(test)]
mod jitter;
mod layout;
mod level;
#[cfg(target_os = "windows")]
mod mediafoundation;
mod opus;
mod pcm;
mod resample;
mod ring;
mod stretch;

pub mod aec;
pub mod bus;
#[cfg(feature = "capture")]
pub mod capture;
pub mod decode;
pub mod encode;
#[cfg(feature = "filter")]
pub mod filter;

#[cfg(feature = "playback")]
pub mod playback;
pub mod playout;

pub use activity::Activity;
pub use error::Error;
pub use format::Format;
pub use frame::Frame;
pub use layout::Layout;
pub use level::Level;
pub use resample::Converter;
