use moq_mux::catalog::Stream as _;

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

/// Every line written to the `--metrics` file so far.
fn metrics(path: &Path) -> Vec<serde_json::Value> {
	let written = std::fs::read_to_string(path).unwrap();
	assert!(written.is_empty() || written.ends_with('\n'), "{written:?}");
	written
		.lines()
		.map(|line| serde_json::from_str(line).unwrap())
		.collect()
}

/// Loop the file `flags` names with `--demand --metrics`, subscribing to its track seven seconds in,
/// and check what the metrics file holds before, during, and after playback.
async fn records_the_start(flags: &[&str]) {
	let directory = tempfile::tempdir().unwrap();
	let path = directory.path().join("start.ndjson");
	let mut argv = vec!["--loop", "--demand", "--metrics", path.to_str().unwrap()];
	argv.extend_from_slice(flags);
	let args = crate::publish::tests::raw_args(&argv);

	let mut broadcast = moq_net::broadcast::Info::new().produce();
	let catalog = moq_mux::catalog::Producer::new(&mut broadcast, moq_mux::catalog::Config::default()).unwrap();
	let files = Files::open(&args, moq_net::bandwidth::Allocator::unlimited()).unwrap();
	assert!(path.exists(), "created before anything is published");
	let stop = moq_mux::Stop::default();
	let running = files.run(&broadcast, &catalog, &stop, catalog.reserve());

	let watching = async {
		// The video encoder opens on a thread the paused clock would run ahead of.
		let mut listed = catalog.consume().unwrap();
		let name = loop {
			let update = listed.next().await.unwrap().unwrap().value;
			let video = update.video.renditions.into_keys();
			if let Some(name) = video.chain(update.audio.renditions.into_keys()).next() {
				break name;
			}
		};
		kio::clock::sleep(Duration::from_secs(7)).await;
		assert!(metrics(&path).is_empty(), "nothing plays before it is wanted");

		let wall = crate::moq::unix_micros(kio::clock::wall());
		let mut track = broadcast.consume().track(&name).unwrap().subscribe(None).await.unwrap();
		let mut group = track.recv_group().await.unwrap().unwrap();
		let first = group.next_frame().await.unwrap().unwrap();

		// The files loop until stopped, so this reads the line while they play.
		let lines = metrics(&path);
		let [start] = lines.as_slice() else {
			panic!("expected one line: {lines:?}");
		};
		assert_eq!(start["type"], "start");
		let pts = start["pts"].as_u64().unwrap();
		assert_eq!(u128::from(pts), first.timestamp.as_micros().unwrap());
		let clock = start["clock"].as_u64().unwrap();
		let zero = catalog.snapshot().sync.clock.unwrap();
		let zero = zero.wall_clock(moq_net::Timestamp::from_micros(0).unwrap()).unwrap();
		assert_eq!(clock, crate::moq::unix_micros(zero));
		assert_eq!(clock + pts, wall, "it started when it was wanted");
		stop.stop();
	};
	let (finished, ()) = tokio::join!(running, watching);
	finished.unwrap();
	assert_eq!(
		metrics(&path).len(),
		1,
		"one line for the whole run, however often it looped"
	);
}

/// A second of silence in `directory`.
fn silence(directory: &Path) -> std::path::PathBuf {
	let path = directory.join("clip.wav");
	let mut writer = wav::Writer::new(File::create(&path).unwrap(), 1).unwrap();
	writer.silence(u64::from(wav::SAMPLE_RATE)).unwrap();
	writer.finish().unwrap();
	path
}

/// `--metrics` records the first audio block's start once it is wanted, readable while it plays.
#[tokio::test(start_paused = true)]
async fn metrics_record_when_the_audio_starts() {
	let directory = tempfile::tempdir().unwrap();
	let clip = silence(directory.path());
	records_the_start(&["--audio-file", clip.to_str().unwrap()]).await;
}

/// Stopped before anyone wanted a track, the files never played, so `--metrics` stays empty.
#[tokio::test(start_paused = true)]
async fn metrics_stay_empty_without_demand() {
	let directory = tempfile::tempdir().unwrap();
	let clip = silence(directory.path());
	let path = directory.path().join("start.ndjson");
	let argv = ["--demand", "--audio-file", clip.to_str().unwrap()];
	let args = crate::publish::tests::raw_args(&[&argv[..], &["--metrics", path.to_str().unwrap()]].concat());

	let mut broadcast = moq_net::broadcast::Info::new().produce();
	let catalog = moq_mux::catalog::Producer::new(&mut broadcast, moq_mux::catalog::Config::default()).unwrap();
	let files = Files::open(&args, moq_net::bandwidth::Allocator::unlimited()).unwrap();
	let stop = moq_mux::Stop::default();
	let (finished, ()) = tokio::join!(files.run(&broadcast, &catalog, &stop, catalog.reserve()), async {
		kio::clock::sleep(Duration::from_secs(7)).await;
		stop.stop();
	});
	finished.unwrap();
	assert!(metrics(&path).is_empty());
}

/// A metrics file that can't be created is refused before anything is published, and a refused
/// input leaves an existing one alone.
#[test]
fn metrics_open_with_the_files() {
	let directory = tempfile::tempdir().unwrap();
	let clip = silence(directory.path());
	let open = |clip: &Path, metrics: &Path| {
		let argv = ["--audio-file", clip.to_str().unwrap(), "--metrics"];
		let args = crate::publish::tests::raw_args(&[&argv[..], &[metrics.to_str().unwrap()]].concat());
		Files::open(&args, moq_net::bandwidth::Allocator::unlimited())
	};
	assert!(open(&clip, &directory.path().join("missing/start.ndjson")).is_err());

	let kept = directory.path().join("kept.ndjson");
	std::fs::write(&kept, "kept").unwrap();
	assert!(open(&directory.path().join("missing.wav"), &kept).is_err());
	assert_eq!(std::fs::read_to_string(&kept).unwrap(), "kept");
}
