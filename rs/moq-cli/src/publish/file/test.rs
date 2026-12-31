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

/// When every frame a finished track kept was stamped, from `start`, in order.
async fn kept(broadcast: &moq_net::broadcast::Producer, name: &str, start: moq_net::Timestamp) -> Vec<Duration> {
	let since_zero = |at: moq_net::Timestamp| Duration::try_from(at).unwrap();
	let history = moq_net::track::Subscription::default().with_ranges([moq_net::track::Range::ALL]);
	let mut track = broadcast
		.consume()
		.track(name)
		.unwrap()
		.subscribe(history)
		.await
		.unwrap();
	let mut kept = Vec::new();
	while let Some(mut group) = track.recv_group().await.unwrap() {
		while let Some(frame) = group.read_frame().await.unwrap() {
			kept.push(since_zero(frame.timestamp) - since_zero(start));
		}
	}
	// Newest group first otherwise.
	kept.sort();
	kept
}

/// The time a slot shows is the one its timestamp names, however far the host's monotonic clock
/// has run off UTC and however long the host slept.
#[kio::test]
async fn a_slot_shows_its_timestamp() {
	let clock = moq_mux::Clock::new();
	let pace = Pace::start(clock.clone());
	let stop = moq_mux::Stop::default();
	let since = |at: moq_net::Timestamp| Duration::try_from(at).unwrap();
	let start = pace.until(0, 1, 1, &stop).await.unwrap().unwrap();

	kio::clock::sim::set_drift(200);
	let mut slot = start;
	for index in 1..=3600 {
		slot = pace.until(index, 1, 1, &stop).await.unwrap().unwrap();
		assert_eq!(slot.wall, clock.wall_clock(slot.timestamp).unwrap());
	}
	// 200 ppm over an hour is 720 ms, which the clock follows to within its settling error.
	let gained = since(slot.timestamp) - since(start.timestamp) - slot.elapsed;
	assert!((715..=721).contains(&gained.as_millis()), "{gained:?}");

	kio::clock::sim::suspend(Duration::from_secs(600));
	let woken = pace.until(3601, 1, 1, &stop).await.unwrap().unwrap();
	assert_eq!(woken.wall, clock.wall_clock(woken.timestamp).unwrap());
	assert!(since(woken.timestamp) - since(slot.timestamp) >= Duration::from_secs(600));
}

/// The beep follows the clock that stamps the pictures, so the two never drift apart, where a
/// file's samples are only counted.
#[test]
fn the_beep_follows_the_host_clock() {
	use moq_audio::encode::Clock;

	let files = Files::testsrc(&testsrc::test::args(&[]), moq_net::bandwidth::Allocator::unlimited()).unwrap();
	assert_eq!(files.audio.unwrap().options.clock, Some(Clock::Host));
}

/// `--audio demand` encodes the beep only between a viewer's arrival and its exit, on the
/// timeline it would have had all along.
#[tokio::test(start_paused = true)]
async fn an_unwatched_beep_is_not_encoded() {
	let args = testsrc::test::args(&["--audio", "demand", "--duration", "3s"]);
	let mut broadcast = moq_net::broadcast::Info::new().produce();
	let catalog = moq_mux::catalog::Producer::new(&mut broadcast, moq_mux::catalog::Config::default()).unwrap();
	let files = Files::testsrc(&args, moq_net::bandwidth::Allocator::unlimited()).unwrap();
	let mut speaker = files.audio.unwrap().publish(&broadcast, &catalog).unwrap();
	let name = speaker.producer.track_name().to_owned();

	let pace = Pace::start(catalog.clock());
	let start = pace.clock.capture(pace.start).unwrap();
	let stop = moq_mux::Stop::default();
	let consumer = broadcast.consume();
	let viewer = async {
		kio::clock::sleep(Duration::from_millis(990)).await;
		let viewer = consumer.track(&name).unwrap().subscribe(None).await.unwrap();
		kio::clock::sleep(Duration::from_secs(1)).await;
		drop(viewer);
	};
	let (ran, ()) = tokio::join!(speaker.run(&pace, &stop), viewer);
	ran.unwrap();
	let _finished = speaker.producer.finish().unwrap();

	let kept = kept(&broadcast, &name, start).await;
	let (first, last) = (kept[0], kept[kept.len() - 1]);
	assert!((950..=1000).contains(&first.as_millis()), "{first:?}");
	assert!((1950..=2050).contains(&last.as_millis()), "{last:?}");
}

/// A late start leaves the test pattern's missed pictures out, where a file plays every one.
#[cfg(any(feature = "openh264", feature = "kodecs-h264-encode"))]
#[tokio::test(start_paused = true)]
async fn late_generated_pictures_are_skipped() {
	let flags = ["--width", "320", "--height", "240", "--fps", "10", "--duration", "2s"];
	let args = testsrc::test::args(&flags);
	let mut broadcast = moq_net::broadcast::Info::new().produce();
	let catalog = moq_mux::catalog::Producer::new(&mut broadcast, moq_mux::catalog::Config::default()).unwrap();
	let source = Pictures::Test(testsrc::Pictures::new(&args).unwrap());
	let mut config = config(&source);
	config.backend = moq_video::encode::Backend::Software;
	let video = Video::new(source, config, false, moq_net::bandwidth::Allocator::unlimited());
	let mut ladder = video.publish(&broadcast, &catalog).await.unwrap();
	let name = ladder.demands().next().unwrap().name().to_owned();

	let pace = Pace::start(catalog.clock());
	let start = pace.clock.capture(pace.start).unwrap();
	kio::clock::sleep(Duration::from_secs(1)).await;
	ladder.run(&pace, &moq_mux::Stop::default()).await.unwrap();
	let _finished = ladder.producers.remove(0).finish(None).await.unwrap();

	let kept = kept(&broadcast, &name, start).await;
	let times: Vec<_> = kept.iter().map(Duration::as_millis).collect();
	let expected: Vec<_> = std::iter::once(0).chain((1000..2000).step_by(100)).collect();
	assert_eq!(times, expected);
}
