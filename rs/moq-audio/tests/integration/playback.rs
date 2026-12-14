//! Device round trip for [`moq_audio::playback`].
//!
//! Ignored by default: these open the real output device. Nightly runs them
//! against a private PulseAudio null sink with `just rs audio-devices`; on a
//! machine with speakers, run them against the default device via:
//!
//! ```text
//! nix develop --command cargo test -p moq-audio --features playback -- --ignored
//! ```
//!
//! Through the dev shell, not bare `cargo`: reaching the default device needs
//! the ALSA plugin path the shell sets (see `alsaPlugins` in `flake.nix`).
//! Nothing here asserts on what you hear, so muting the system volume is fine:
//! the mix is metered before it reaches the device. The tests run on real time
//! because the device pulls on its own clock, which no mocked clock can drive.

#![cfg(feature = "playback")]

use std::time::Duration;

use moq_audio::playback;

const RATE: u32 = 48_000;
const CHANNELS: u32 = 2;

/// A second of 440 Hz at half scale, as interleaved `f32` bytes.
fn tone(seconds: f32) -> Vec<u8> {
	let frames = (RATE as f32 * seconds) as usize;
	let mut samples = Vec::with_capacity(frames * CHANNELS as usize * 4);
	for frame in 0..frames {
		let value = (std::f32::consts::TAU * 440.0 * frame as f32 / RATE as f32).sin() * 0.5;
		for _ in 0..CHANNELS {
			samples.extend_from_slice(&value.to_le_bytes());
		}
	}
	samples
}

fn input() -> playback::Input {
	let mut input = playback::Input::default();
	input.sample_rate = RATE;
	input.layout = moq_audio::Layout::Stereo;
	input
}

/// Open a device with [`open_any`] and wait until it pulls on its own clock.
///
/// A sink's writes are dropped until the device first reads them, and a device
/// can take a while to start: PulseAudio's null sink, while idle, renders up
/// to two seconds ahead and only picks a new stream up after that. Without the
/// wait, every test here passed or failed on how that startup fell.
pub(crate) async fn open() -> playback::Engine {
	let engine = open_any().await;
	let mut observer = engine.observe().expect("an observer");

	// The first pull fills the device's buffer at once, so only a clock that
	// keeps moving after it shows the device is playing.
	let deadline = kio::clock::Instant::now().saturating_add(Duration::from_secs(10));
	let mut first = None;
	loop {
		let clock = observer.read().expect("an observation").clock;
		if !clock.is_zero() && clock >= *first.get_or_insert(clock) + Duration::from_millis(100) {
			return engine;
		}
		assert!(
			kio::clock::Instant::now() < deadline,
			"the device never started pulling"
		);
		kio::clock::sleep(Duration::from_millis(10)).await;
	}
}

/// Open `$MOQ_AUDIO_DEVICE`, the system default, or the first device that will
/// have us.
///
/// A developer machine's default is not always openable from a test binary: a
/// sandboxed or differently-linked build may not reach the sound server that
/// backs it, while the hardware devices underneath it open fine. Falling back
/// keeps these tests about our code rather than about the box's audio routing,
/// and the environment variable pins a specific device when you want to hear
/// the result rather than only meter it.
async fn open_any() -> playback::Engine {
	if let Ok(id) = std::env::var("MOQ_AUDIO_DEVICE") {
		let mut config = playback::Config::default();
		config.device = Some(id);
		return playback::Engine::open(config).await.expect("MOQ_AUDIO_DEVICE");
	}

	if let Ok(engine) = playback::Engine::open(playback::Config::default()).await {
		return engine;
	}

	for device in playback::devices().await.expect("device enumeration") {
		let mut config = playback::Config::default();
		config.device = Some(device.id.clone());
		if let Ok(engine) = playback::Engine::open(config).await {
			eprintln!("default device unusable, playing through {}", device.name);
			return engine;
		}
	}

	panic!("no usable output device");
}

/// The whole path: open the default device, play a tone, and confirm the mixer
/// saw it and the device drained it.
#[tokio::test]
#[ignore = "needs an output device; run by just rs audio-devices"]
async fn plays_a_tone_through_the_default_device() {
	let engine = open().await;
	let mut sink = engine.sink(input()).expect("a sink");

	// Write in chunks, as a decoder would, so the buffer stays bounded instead
	// of overflowing the channel in one go.
	let tone = tone(0.1);
	let mut peaked = false;
	let mut drained = false;

	for _ in 0..10 {
		let _ = sink.write(&tone).expect("write");
		kio::clock::sleep(Duration::from_millis(100)).await;

		peaked |= sink.control().peak() > 0.4;
		// The device is consuming if what is buffered stays near the target
		// latency rather than growing by a full chunk every write. It runs to the
		// speaker, so it counts the device's own latency too.
		let output = sink.output_latency().unwrap_or_default();
		drained |= sink.buffered() < Duration::from_millis(250) + output;
	}

	assert!(peaked, "the mixer never saw the tone");
	assert!(drained, "the device never drained the queue");
}

/// The device runs a period or two ahead of the speaker, not seconds.
///
/// PulseAudio's unconfigured buffer is two seconds, filled in bursts, so a
/// sink's first writes were dropped until the next burst read it, and every
/// test above passed or failed on how the bursts happened to fall.
#[tokio::test]
#[ignore = "needs an output device; run by just rs audio-devices"]
async fn the_device_buffers_periods_not_seconds() {
	let engine = open().await;
	let mut observer = engine.observe().expect("an observer");

	let mut latency = None;
	for _ in 0..20 {
		kio::clock::sleep(Duration::from_millis(50)).await;
		latency = observer.read().expect("an observation").latency;
		if latency.is_some() {
			break;
		}
	}

	let latency = latency.expect("the host never reported a latency");
	assert!(
		latency < Duration::from_millis(500),
		"the device runs {latency:?} ahead of the speaker"
	);
}

/// Two sinks on one device, which is the case a call with several participants
/// hits and the reason `Engine` and `Sink` are separate types.
#[tokio::test]
#[ignore = "needs an output device; run by just rs audio-devices"]
async fn mixes_two_sinks_and_honors_volume() {
	let engine = open().await;

	let mut loud = engine.sink(input()).expect("a sink");
	let mut quiet = engine.sink(input()).expect("a second sink");
	quiet.control().set_volume(0.0);

	let tone = tone(0.1);
	let mut loud_peak: f32 = 0.0;
	let mut quiet_peak: f32 = 0.0;

	for _ in 0..10 {
		let _ = loud.write(&tone).expect("write");
		let _ = quiet.write(&tone).expect("write");
		kio::clock::sleep(Duration::from_millis(100)).await;
		loud_peak = loud_peak.max(loud.control().peak());
		quiet_peak = quiet_peak.max(quiet.control().peak());
	}

	assert!(loud_peak > 0.4, "the audible sink never registered: {loud_peak}");
	// Not exactly zero: the ramp to silence spans the first few milliseconds.
	assert!(quiet_peak < 0.1, "the muted sink was still audible: {quiet_peak}");
}

/// Switching devices must not disturb a sink that is already playing.
///
/// Walks everything [`devices`] reports, skipping the ones that won't open:
/// enumeration is not a promise, since a device can be listed but held
/// exclusively or backed by nothing.
#[tokio::test]
#[ignore = "needs an output device; run by just rs audio-devices"]
async fn switches_devices_without_dropping_sinks() {
	let devices = playback::devices().await.expect("device enumeration");
	assert!(!devices.is_empty(), "no output devices");
	assert!(devices.iter().any(|d| d.default), "no default output device");

	let engine = open().await;
	let mut sink = engine.sink(input()).expect("a sink");

	let tone = tone(0.1);
	let mut switched = 0;

	for device in devices {
		let mut config = playback::Config::default();
		config.device = Some(device.id.clone());

		if engine.switch(config).await.is_err() {
			// Devices can be listed but unopenable (exclusive use, a virtual
			// node with no backing hardware). Enumeration is not a promise.
			continue;
		}

		switched += 1;
		let _ = sink.write(&tone).expect("write");
		kio::clock::sleep(Duration::from_millis(200)).await;
		assert!(
			sink.buffered() < Duration::from_secs(1) + sink.output_latency().unwrap_or_default(),
			"{} did not drain after the switch",
			device.name
		);
	}

	// One is enough to exercise the rebuild: a machine with a single output still
	// switches onto it from whatever `open` picked.
	assert!(switched > 0, "no device could be opened, so nothing was switched");
}

/// The driver thread belongs to the sinks as much as the engine, so playback
/// survives dropping the handle it was created from.
#[tokio::test]
#[ignore = "needs an output device; run by just rs audio-devices"]
async fn sink_outlives_its_engine() {
	let mut sink = {
		let engine = open().await;
		engine.sink(input()).expect("a sink")
	};

	let tone = tone(0.1);
	let mut peaked = false;
	for _ in 0..5 {
		let _ = sink.write(&tone).expect("write");
		kio::clock::sleep(Duration::from_millis(100)).await;
		peaked |= sink.control().peak() > 0.4;
	}

	assert!(peaked, "playback stopped when the engine was dropped");
}
