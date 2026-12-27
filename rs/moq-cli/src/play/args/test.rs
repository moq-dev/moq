use super::*;

#[derive(usage_rs::Cli)]
struct Cli {
	#[usage(flatten)]
	args: Args,
}

fn parse(flags: &[&str]) -> Args {
	let argv: Vec<&std::ffi::OsStr> = flags.iter().map(std::ffi::OsStr::new).collect();
	Cli::parse_from(&argv).expect("parse the play flags").args
}

/// The selection flags are shared with the stdout exports, which pass every
/// codec through, so a codec the local decoders can't open is only caught
/// here. Missing it leaves a blank window rather than an error.
#[test]
fn undecodable_video_codecs_are_refused() {
	parse(&[]).validate().unwrap();
	parse(&["--video-codec", "h264"]).validate().unwrap();
	parse(&["--video-codec", "av1"]).validate().unwrap();

	// VP8 and VP9 decode only through the opt-in libvpx backend.
	for codec in ["vp8", "vp9"] {
		let result = parse(&["--video-codec", codec]).validate();
		if cfg!(feature = "vpx") {
			result.unwrap();
		} else {
			let err = result.unwrap_err().to_string();
			assert!(err.contains("vp8 or vp9"), "{err}");
		}
	}
}

/// Playback can leave a role out, but not both, and not one it also narrows.
#[test]
fn a_role_can_be_left_out() {
	let selection = parse(&["--video", "off"]).select.selection(None);
	assert!(!selection.has_video());
	assert!(selection.has_audio());

	for refused in [
		["--video", "off", "--audio", "off"].as_slice(),
		&["--video", "off", "--video-codec", "h264"],
		&["--audio", "off", "--audio-name", "stereo"],
	] {
		assert!(parse(refused).validate().is_err(), "{refused:?} must be refused");
	}
}

/// The metrics count the speaker alone, so they need audio-only playback.
#[test]
fn metrics_need_audio_only_playback() {
	let args = parse(&["--video", "off", "--metrics", "play.ndjson"]);
	assert_eq!(args.metrics, Some(PathBuf::from("play.ndjson")));
	args.validate().unwrap();
	for flags in [
		["--metrics", "play.ndjson"].as_slice(),
		&["--video", "on", "--metrics", "play.ndjson"],
		&["--video", "off", "--audio", "off", "--metrics", "play.ndjson"],
	] {
		assert!(parse(flags).validate().is_err(), "{flags:?}");
	}
}

/// The flags reach the player: a fixed delay, the stretch, the lookahead, and the selection.
#[test]
fn the_flags_configure_the_player() {
	let pcm = || moq_watch::audio::Output::Pcm(Default::default());
	let args = parse(&[
		"--delay",
		"500ms",
		"--stretch",
		"0",
		"--lookahead",
		"30s",
		"--video",
		"off",
	]);
	let config = args.config(moq_video::Output::Cpu, pcm(), None);
	assert_eq!(config.delay, moq_watch::Delay::Fixed(Duration::from_millis(500)));
	assert_eq!(config.stretch, Duration::ZERO);
	assert_eq!(config.lookahead, Duration::from_secs(30));
	assert!(!config.select.has_video());
	assert!(config.select.has_audio());

	let config = parse(&[]).config(moq_video::Output::Cpu, pcm(), None);
	assert_eq!(config.delay, moq_watch::Delay::Auto { min: None, max: None });
	assert_eq!(config.stretch, moq_audio::playout::DEFAULT_STRETCH);
	assert_eq!(config.lookahead, moq_watch::Config::new(pcm()).lookahead);
	assert!(config.select.has_video());
	assert!(config.select.has_audio());
}

/// Playing into files plays only the media that has a file.
#[test]
fn file_output_plays_what_it_writes() {
	let pcm = || moq_watch::audio::Output::Pcm(Default::default());
	let config = parse(&["--output-video", "out.y4m"]).config(moq_video::Output::Cpu, pcm(), None);
	assert!(config.select.has_video());
	assert!(!config.select.has_audio());

	let config = parse(&["--output-audio", "out.wav"]).config(moq_video::Output::Cpu, pcm(), None);
	assert!(!config.select.has_video());
	assert!(config.select.has_audio());

	let config =
		parse(&["--output-video", "out.y4m", "--output-audio", "out.wav"]).config(moq_video::Output::Cpu, pcm(), None);
	assert!(config.select.has_video());
	assert!(config.select.has_audio());
}

/// File output takes video metrics, and refuses what would leave a file empty.
#[test]
fn file_output_validates() {
	let args = parse(&[
		"--output-video",
		"out.y4m",
		"--output-audio",
		"out.wav",
		"--metrics",
		"m.ndjson",
	]);
	assert!(args.files());
	args.validate().unwrap();
	args.supported().unwrap();
	parse(&["--output-audio", "out.wav", "--video", "off"])
		.validate()
		.unwrap();
	for flags in [
		["--output-video", "out.y4m", "--video", "off"].as_slice(),
		&["--output-audio", "out.wav", "--audio", "off"],
		&["--output-video", "out.y4m", "--render", "kitty"],
	] {
		assert!(parse(flags).validate().is_err(), "{flags:?}");
	}
}

/// A build without `play` draws in a terminal and refuses what needs a window or speaker.
#[test]
fn devices_need_the_play_feature() {
	for flags in [
		[].as_slice(),
		&["--render", "window"],
		&["--video", "off"],
		&["--render", "terminal", "--audio", "on"],
		&["--render", "halfblock", "--audio-codec", "opus"],
	] {
		let supported = parse(flags).supported();
		assert_eq!(supported.is_ok(), cfg!(feature = "play"), "{flags:?}");
		if let Err(err) = supported {
			assert!(err.to_string().contains("the `play` feature"), "{flags:?}: {err}");
		}
	}
	for render in ["terminal", "kitty", "halfblock"] {
		for flags in [["--render", render].as_slice(), &["--render", render, "--audio", "off"]] {
			let supported = parse(flags).supported();
			assert_eq!(supported.is_ok(), cfg!(feature = "play-terminal"), "{flags:?}");
		}
	}
}

/// The default measures the delay and skips audio past the library's default stretch
/// onto the clock.
#[test]
fn the_delay_defaults_to_the_estimate() {
	let args = parse(&[]);
	assert_eq!(args.delay, Delay::Auto);
	assert_eq!(args.fixed_delay(), None);
	assert_eq!(Duration::from(args.stretch), moq_audio::playout::DEFAULT_STRETCH);
	assert_eq!(parse(&["--delay", "auto"]).delay, Delay::Auto);
	assert_eq!(Delay::Auto.to_string(), "auto");
	assert_eq!(Delay::Fixed(Duration::from_millis(250)).to_string(), "250ms");
}

#[test]
fn automatic_delay_bounds_reach_the_player() {
	let config = parse(&["--delay-min", "100ms", "--delay-max", "500ms"]).config(
		moq_video::Output::Cpu,
		moq_watch::audio::Output::Pcm(Default::default()),
		None,
	);
	assert_eq!(
		config.delay,
		moq_watch::Delay::Auto {
			min: Some(Duration::from_millis(100)),
			max: Some(Duration::from_millis(500)),
		}
	);
	parse(&["--delay-min", "100ms", "--delay-max", "500ms"])
		.validate()
		.unwrap();
}

/// The playout budget has one spelling because it always controls both
/// presentation delay and media staleness.
#[test]
fn the_playout_budget_has_one_flag() {
	for removed in [["--max-age", "500ms"], ["--latency-max", "500ms"]] {
		let argv: Vec<&std::ffi::OsStr> = removed.iter().map(std::ffi::OsStr::new).collect();
		assert!(Cli::parse_from(&argv).is_err(), "{} still parsed", removed[0]);
	}
}

/// A depth the speaker cannot hold is refused up front, rather than after the
/// pipeline has opened a device.
#[test]
fn the_delay_is_bounded_by_the_speakers_ring() {
	let err = parse(&["--delay", "11s"]).validate().unwrap_err().to_string();
	assert!(err.contains("--delay must be at most"), "{err}");
	parse(&["--delay", "10s"]).validate().unwrap();
	parse(&["--delay", "auto"]).validate().unwrap();
	for flags in [
		["--delay", "500ms", "--delay-min", "100ms"].as_slice(),
		["--delay-min", "500ms", "--delay-max", "100ms"].as_slice(),
		["--delay-min", "11s"].as_slice(),
	] {
		assert!(parse(flags).validate().is_err(), "{flags:?}");
	}
}

/// The suffix picks the format, and the flag overrides it.
#[test]
fn the_catalog_format_follows_the_broadcast_suffix() {
	assert_eq!(parse(&[]).catalog_format("room.hang"), CatalogFormat::Hang);
	assert_eq!(parse(&[]).catalog_format("room.msf"), CatalogFormat::Msf);
	assert_eq!(parse(&[]).catalog_format("room"), CatalogFormat::DEFAULT);
	assert_eq!(
		parse(&["--catalog-format", "hang"]).catalog_format("room.msf"),
		CatalogFormat::Hang
	);
}

#[test]
fn terminal_output_needs_video() {
	assert_eq!(parse(&[]).render, Render::Window);
	parse(&["--render", "window", "--video", "off"]).validate().unwrap();
	for (name, render) in [
		("terminal", Render::Terminal),
		("kitty", Render::Kitty),
		("halfblock", Render::Halfblock),
	] {
		let args = parse(&["--render", name, "--audio", "off"]);
		assert_eq!(args.render, render);
		args.validate().unwrap();
		assert!(parse(&["--render", name, "--video", "off"]).validate().is_err());
		assert!(
			parse(&["--render", name, "--video", "off", "--metrics", "out.ndjson"])
				.validate()
				.is_err()
		);
	}
}

/// The channel flag shapes the PCM pulled for `--output-audio`, stereo by default, and is refused
/// where it would do nothing.
#[test]
fn output_audio_channels_shape_the_file() {
	let layout = |flags: &[&str]| {
		let args = parse(&[&["--output-audio", "out.wav"], flags].concat());
		args.validate().unwrap();
		args.format().layout
	};
	assert_eq!(layout(&[]), moq_audio::Layout::Stereo);
	assert_eq!(
		layout(&["--output-audio-channels", "stereo"]),
		moq_audio::Layout::Stereo
	);
	assert_eq!(layout(&["--output-audio-channels", "mono"]), moq_audio::Layout::Mono);

	for flags in [
		["--output-audio-channels", "mono"].as_slice(),
		&["--output-audio-channels", "stereo", "--output-video", "out.y4m"],
	] {
		let err = parse(flags).validate().unwrap_err().to_string();
		assert!(err.contains("needs --output-audio"), "{err}");
	}
}

/// `--decoder` picks the backend the player decodes video with, hardware first by default.
#[test]
fn the_decoder_flag_picks_the_backend() {
	use moq_video::decode::Backend;

	let backend = |flags: &[&str]| {
		let args = parse(flags);
		args.validate().unwrap();
		let pcm = moq_watch::audio::Output::Pcm(Default::default());
		args.config(moq_video::Output::Cpu, pcm, None).video.backend
	};
	assert_eq!(backend(&[]), Backend::Auto);
	assert_eq!(backend(&["--decoder", "auto"]), Backend::Auto);
	assert_eq!(backend(&["--decoder", "hardware"]), Backend::Hardware);
	assert_eq!(backend(&["--decoder", "software"]), Backend::Software);
	for name in moq_video::decode::NAMES {
		assert_eq!(backend(&["--decoder", name]), Backend::Named(name.to_string()));
	}
}

/// The player skips video it cannot decode while audio plays, so a decoder that can never
/// open is refused up front.
#[test]
fn a_decoder_that_cannot_open_is_refused() {
	for name in ["", "sofware", "Software", "nvenc"] {
		let err = parse(&["--decoder", name]).validate().unwrap_err().to_string();
		assert!(
			err.contains(&format!("unknown --decoder `{name}`")) && err.contains("kodecs-h264"),
			"{err}"
		);
	}

	for codec in ["h265", "av1"] {
		let flags = ["--video-codec", codec, "--decoder"];
		let err = parse(&[&flags[..], &["software"]].concat())
			.validate()
			.unwrap_err()
			.to_string();
		assert!(err.contains("cannot decode h265 or av1"), "{err}");
		for decoder in ["auto", "hardware"] {
			parse(&[&flags[..], &[decoder]].concat()).validate().unwrap();
		}
	}
	parse(&["--video-codec", "h264", "--decoder", "software"])
		.validate()
		.unwrap();
}

/// Software and a named device parse together, whichever way the device was named.
fn software_allows(device: &[&str], expected: &moq_video::Device) {
	for decoder in ["software", "kodecs-h264"] {
		let args = parse(&[&["--decoder", decoder], device].concat());
		args.validate().unwrap();
		let pcm = moq_watch::audio::Output::Pcm(Default::default());
		let config = args.config(moq_video::Output::Cpu, pcm, None);
		assert_eq!(config.video.backend, crate::decoder(decoder));
		assert_eq!(&config.video.device, expected);
	}
}

/// An exported device must not stop a caller from asking for software, which ignores it.
#[test]
fn software_allows_a_render_node() {
	let device = moq_video::Device::Render("/dev/dri/renderD129".into());
	if test_env::Env::without(&["MOQ_V4L2_DECODER"])
		.set("MOQ_VAAPI_DEVICE", "/dev/dri/renderD129")
		.isolate()
	{
		software_allows(&[], &device);
		software_allows(&["--vaapi-device", "/dev/dri/renderD129"], &device);
	}
}

/// As for a render node.
#[test]
fn software_allows_a_v4l2_node() {
	let device = moq_video::Device::Video("/dev/video10".into());
	if test_env::Env::without(&["MOQ_VAAPI_DEVICE"])
		.set("MOQ_V4L2_DECODER", "/dev/video10")
		.isolate()
	{
		software_allows(&[], &device);
		software_allows(&["--v4l2-decoder", "/dev/video10"], &device);
	}
}
