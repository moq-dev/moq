use super::*;

/// Measure the four half-scale tones independently. Each 100 ms window
/// holds an integer number of periods, so they are orthogonal even if the
/// players' phases differ. Keep the peak across windows to catch leaks.
async fn tones(capture: &mut Capture) -> [f32; 4] {
	let mut samples = Vec::new();
	while samples.len() < 48_000 {
		samples.extend_from_slice(&capture.read().await.unwrap().expect("capture stopped").data);
	}
	[1000, 2000, 3000, 4000].map(|hz| {
		let period = 48_000 / hz;
		samples
			.as_chunks::<4800>()
			.0
			.iter()
			.map(|window| {
				let (mut x, mut y) = (0.0, 0.0);
				for (i, sample) in window.iter().enumerate() {
					let phase = std::f32::consts::TAU * (i % period) as f32 / period as f32;
					x += sample * phase.cos();
					y += sample * phase.sin();
				}
				x.hypot(y) * 2.0 / window.len() as f32
			})
			.fold(0.0, f32::max)
	})
}

#[tokio::test]
#[ignore = "needs a private PipeWire daemon; run by just rs audio-devices"]
async fn system_audio_excludes_our_playback_and_our_children() {
	use cpal::traits::{DeviceTrait, HostTrait, StreamTrait};
	use std::process::Command;

	kio::clock::host_time();
	let runtime = std::env::var("PIPEWIRE_RUNTIME_DIR").expect("run by just rs audio-devices");
	let scratch = Scratch::new("system");
	let play = |hz| {
		Child::spawn(
			Command::new("pw-cat")
				.args([
					"--playback",
					"--raw",
					"--format",
					"f32",
					"--rate",
					"48000",
					"--channels",
					"2",
					"--target",
					"moq-null",
				])
				.arg(scratch.tone(30.0, hz)),
		)
	};

	// Give the recorder a sibling. Spawning the other player from the
	// recorder itself would put both players in the excluded process tree.
	let exe = std::env::current_exe().unwrap();
	const RECORDER: &str = "MOQ_PIPEWIRE_RECORDER";
	if std::env::var_os(RECORDER).is_none() {
		let _other = play(1000.0);
		let output = Command::new(exe)
			.args([
				std::thread::current().name().unwrap(),
				"--exact",
				"--ignored",
				"--nocapture",
			])
			.env(RECORDER, "1")
			.output()
			.unwrap();
		let stdout = String::from_utf8_lossy(&output.stdout);
		assert!(
			output.status.success() && stdout.contains("running 1 test"),
			"{stdout}\n{}",
			String::from_utf8_lossy(&output.stderr)
		);
		return;
	}

	let mut system = Capture::open(Target::System, None, Some(1)).await.unwrap();
	let host = cpal::host_from_id(cpal::HostId::PipeWire).unwrap();
	let sink = host
		.output_devices()
		.unwrap()
		.find(|device| device.id().unwrap().id() == "moq-null")
		.expect("private null sink");
	let mut frame = 0;
	let output = sink
		.build_output_stream(
			cpal::StreamConfig {
				channels: 2,
				sample_rate: 48_000,
				buffer_size: cpal::BufferSize::Default,
			},
			move |samples: &mut [f32], _| {
				for pair in samples.as_chunks_mut::<2>().0 {
					pair.fill((std::f32::consts::TAU * frame as f32 / 24.0).sin() * 0.5);
					frame = (frame + 1) % 24;
				}
			},
			|err| eprintln!("playback failed: {err}"),
			None,
		)
		.unwrap();
	output.play().unwrap();
	let _child = play(3000.0);

	// Supply the marker pipewire-pulse reads from a Flatpak peer. Start
	// this player as our child so interpreting its PID in our namespace
	// would wrongly silence it. Only the private server can receive it.
	let _sandbox = Child::spawn(
		Command::new("pacat")
			.env("PULSE_PROP", "pipewire.access.portal.app_id=org.example.Player")
			.arg(format!("--server=unix:{runtime}/moq-pulse"))
			.args([
				"--playback",
				"--raw",
				"--format=float32le",
				"--rate=48000",
				"--channels=2",
				"--device=moq-null",
			])
			.arg(scratch.tone(30.0, 4000.0)),
	);

	// A positive control proves both excluded tones really played, through
	// the same ports. An app capture deliberately includes its children.
	let mut app = Capture::open(Target::App(exe.to_str().unwrap().into()), None, Some(1))
		.await
		.unwrap();
	let (theirs, ours) = tokio::join!(tones(&mut system), tones(&mut app));
	// A full window of each half-scale tone should measure 0.5. Require
	// at least half that, and less than a tenth of it for excluded tones.
	assert!(ours[1] > 0.25 && ours[2] > 0.25, "missing control tones: {ours:?}");
	assert!(
		theirs[0] > 0.25 && theirs[1] < 0.05 && theirs[2] < 0.05 && theirs[3] > 0.25,
		"system tones: {theirs:?}"
	);
}

#[test]
fn virtual_relays_and_monitors_are_never_players() {
	for (key, value) in [
		("media.class", "Audio/Source"),
		("media.class", "Audio/Sink"),
		("media.class", "Stream/Input/Audio"),
		("node.virtual", "true"),
		("node.link-group", "echo-cancel-1"),
		("node.link-group", "combine-sink-2"),
		("node.link-group", "loopback-3"),
		("stream.monitor", "true"),
		("stream.capture.sink", "true"),
	] {
		assert!(!direct_playback(|name| if name == key {
			Some(value)
		} else {
			(name == "media.class").then_some("Stream/Output/Audio")
		}));
	}
	assert!(direct_playback(
		|name| (name == "media.class").then_some("Stream/Output/Audio")
	));
}
