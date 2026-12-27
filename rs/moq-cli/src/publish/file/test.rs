use super::*;

#[cfg(any(feature = "openh264", feature = "kodecs-h264-encode"))]
mod ladder;

/// The file's own channel count is what gets coded and advertised.
#[tokio::test(start_paused = true)]
async fn wav_layout_reaches_the_catalog() {
	for channels in [1, 2] {
		let directory = tempfile::tempdir().unwrap();
		let path = directory.path().join("clip.wav");
		let mut writer = wav::Writer::new(File::create(&path).unwrap(), channels).unwrap();
		writer.silence(960).unwrap();
		writer.finish().unwrap();
		let args = crate::publish::tests::raw_args(&["--audio-file", path.to_str().unwrap()]);

		let mut broadcast = moq_net::broadcast::Info::new().produce();
		let catalog = moq_mux::catalog::Producer::new(&mut broadcast, moq_mux::catalog::Config::default()).unwrap();
		let audio = Audio::open(&path, &args, moq_net::bandwidth::Allocator::unlimited()).unwrap();
		let _speaker = audio.publish(&broadcast, &catalog).unwrap();

		let renditions = catalog.snapshot().audio.renditions;
		let coded: Vec<_> = renditions.values().map(|config| config.channel_count).collect();
		assert_eq!(coded, [u32::from(channels)]);
	}
}

/// The audio is coded as music unless the flag says it is voice.
#[test]
fn the_audio_kind_reaches_the_encoder() {
	use moq_audio::encode::Kind;

	let directory = tempfile::tempdir().unwrap();
	let path = directory.path().join("clip.wav");
	let mut writer = wav::Writer::new(File::create(&path).unwrap(), 1).unwrap();
	writer.silence(960).unwrap();
	writer.finish().unwrap();
	let file = path.to_str().unwrap();
	for (flags, kind) in [
		([].as_slice(), Kind::Music),
		(&["--audio-kind", "music"], Kind::Music),
		(&["--audio-kind", "voice"], Kind::Voice),
	] {
		let args = crate::publish::tests::raw_args(&[&["--audio-file", file], flags].concat());
		let audio = Audio::open(&path, &args, moq_net::bandwidth::Allocator::unlimited()).unwrap();
		assert_eq!(audio.options.config.kind, Some(kind), "{flags:?}");
	}
}
