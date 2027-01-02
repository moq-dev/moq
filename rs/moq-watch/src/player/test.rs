//! The player through its handles, on mocked time, with a codec that pictures each frame at
//! once and audio pulled as PCM.

use std::time::Duration;

use bytes::Bytes;
use hang::catalog::{AudioCodec, AudioConfig, VideoCodec, VideoConfig};
use kio::clock::Instant;
use moq_mux::catalog::{self, hang::Wire};
use moq_mux::container::{Frame, Kind};
use moq_net::bandwidth::{Rate, Viewers};

use super::*;
use crate::fake::Passthrough;

const SAMPLE_RATE: u32 = 48_000;
const PCM_BITRATE: u64 = SAMPLE_RATE as u64 * 32;
/// Samples per audio packet: 20 ms.
const PACKET: u64 = 960;
const PACKET_DURATION: Duration = Duration::from_millis(20);
const FRAME_DURATION: Duration = Duration::from_millis(40);
/// Pictures per group, each opened by a keyframe.
const GOP: u64 = 10;

use super::fakes::Fakes;

mod delayed;

/// A broadcast at `room`, announced, with its catalog.
fn publish(origin: &moq_net::origin::Producer) -> (moq_net::origin::Route, catalog::Producer) {
	let route = origin.route("room", moq_net::origin::RouteOptions::hidden()).unwrap();
	let catalog = catalog::Producer::new(&mut route.broadcast().clone(), Default::default()).unwrap();
	route.announce().unwrap();
	(route, catalog)
}

fn video(
	route: &moq_net::origin::Route,
	catalog: &catalog::Producer,
	name: &str,
	height: u32,
	bitrate: Option<u64>,
) -> moq_mux::container::Producer<Wire, VideoConfig> {
	let track = route
		.broadcast()
		.create_track(name, hang::container::track_info(hang::catalog::PRIORITY.video))
		.unwrap();
	let mut config = VideoConfig::new(VideoCodec::VP8);
	config.coded_width = Some(height * 16 / 9);
	config.coded_height = Some(height);
	config.bitrate = bitrate;
	catalog.video(track, Wire::legacy(Kind::Video), config).unwrap()
}

/// A 9:16 rendition `width` pixels wide.
fn portrait(
	route: &moq_net::origin::Route,
	catalog: &catalog::Producer,
	name: &str,
	width: u32,
	bitrate: u64,
) -> moq_mux::container::Producer<Wire, VideoConfig> {
	let track = route
		.broadcast()
		.create_track(name, hang::container::track_info(hang::catalog::PRIORITY.video))
		.unwrap();
	let mut config = VideoConfig::new(VideoCodec::VP8);
	config.coded_width = Some(width);
	config.coded_height = Some(width * 16 / 9);
	config.bitrate = Some(bitrate);
	catalog.video(track, Wire::legacy(Kind::Video), config).unwrap()
}

fn audio(
	route: &moq_net::origin::Route,
	catalog: &catalog::Producer,
) -> moq_mux::container::Producer<Wire, AudioConfig> {
	let track = route
		.broadcast()
		.create_track("audio", hang::container::track_info(hang::catalog::PRIORITY.audio))
		.unwrap();
	catalog
		.audio(
			track,
			Wire::legacy(Kind::Audio),
			AudioConfig::new(AudioCodec::Pcm, SAMPLE_RATE, 1),
		)
		.unwrap()
}

/// The `index`th picture, a keyframe opening each group.
fn picture(index: u64) -> Frame {
	let timestamp = moq_net::Timestamp::from_micros(index * FRAME_DURATION.as_micros() as u64).unwrap();
	Frame::new(timestamp, Bytes::from_static(b"picture")).with_keyframe(index.is_multiple_of(GOP))
}

/// The `index`th audio packet, every sample set to `sample(index)` so a reader can tell which
/// packet it hears.
fn packet(index: u64) -> Frame {
	let payload: Vec<u8> = std::iter::repeat_n(sample(index).to_le_bytes(), PACKET as usize)
		.flatten()
		.collect();
	Frame::new(
		moq_net::Timestamp::from_scale(index * PACKET, SAMPLE_RATE as u64).unwrap(),
		Bytes::from(payload),
	)
	.with_keyframe(true)
}

/// What every sample of packet `index` carries, never silence.
fn sample(index: u64) -> f32 {
	(index + 1) as f32 / 1024.0
}

/// Pulled mono PCM, held at a fixed `delay` with no stretch.
fn config(delay: Duration) -> Config {
	Config {
		delay: Delay::Fixed(delay),
		stretch: Duration::ZERO,
		..Config::new(audio::Output::Pcm(audio::Format {
			sample_rate: SAMPLE_RATE,
			layout: moq_audio::Layout::Mono,
		}))
	}
}

/// What a config leaves out of [`config`]: the auto delay, the default stretch, stereo.
fn pulled() -> Config {
	Config::new(audio::Output::Pcm(Default::default()))
}

/// Video alone, claiming its slice of `estimate`.
fn granted(estimate: &moq_net::bandwidth::Producer) -> Config {
	Config {
		select: moq_mux::select::Broadcast::default().video(Default::default()),
		viewers: Some(Viewers::new(estimate.weak())),
		..config(Duration::from_millis(100))
	}
}

/// Whether the video rendition `name` plays.
fn playing(name: &str) -> impl Fn(&Player) -> bool {
	move |player| player.stats().video.is_some_and(|video| video.rendition == name)
}

/// Whether each half plays as given.
fn halves(video: bool, audio: bool) -> impl Fn(&Player) -> bool {
	move |player| {
		let stats = player.stats();
		stats.video.is_some() == video && stats.audio.is_some() == audio
	}
}

/// A player of `room` on `origin`, its driver running.
fn play(origin: &moq_net::origin::Producer, config: Config) -> Player {
	let (player, driver) = start(origin, config);
	tokio::spawn(driver.run());
	player
}

fn start(origin: &moq_net::origin::Producer, config: Config) -> (Player, Driver) {
	Player::start(origin.consume(), moq_net::Path::new("room").unwrap(), config, Fakes).unwrap()
}

/// Wait for `done` to hold, reading the player on each change.
async fn until(player: &mut Player, mut done: impl FnMut(&Player) -> bool) {
	let wait = async {
		while !done(player) {
			player.changed().await;
		}
	};
	kio::clock::timeout(Duration::from_secs(30), wait)
		.await
		.expect("the player never got there");
}

/// Write pictures to every rendition in `video` and packets to `audio` in real time, from 0.
async fn stream(
	mut video: Vec<moq_mux::container::Producer<Wire, VideoConfig>>,
	mut audio: Option<moq_mux::container::Producer<Wire, AudioConfig>>,
	length: Duration,
) {
	let start = Instant::now();
	let (mut pictures, mut packets) = (0u64, 0u64);
	loop {
		let next_picture = FRAME_DURATION * pictures as u32;
		let next_packet = PACKET_DURATION * packets as u32;
		let next = match audio {
			Some(_) => next_picture.min(next_packet),
			None => next_picture,
		};
		if next >= length {
			return;
		}
		kio::clock::sleep_until(start.saturating_add(next)).await;
		if next_picture == next {
			for rendition in &mut video {
				rendition.write(picture(pictures)).unwrap();
			}
			pictures += 1;
		}
		if next_packet == next
			&& let Some(audio) = &mut audio
		{
			audio.write(packet(packets)).unwrap();
			packets += 1;
		}
	}
}

/// A headless consumer pulls decoded pictures and PCM, both on the player's one clock: each
/// picture is handed out as its media time sounds.
#[tokio::test(start_paused = true)]
async fn pictures_and_pcm_pull_in_sync() {
	let origin = moq_tokio::origin::spawn();
	let (route, catalog) = publish(&origin);
	let rendition = video(&route, &catalog, "video", 360, None);
	let speech = audio(&route, &catalog);
	let player = play(&origin, config(Duration::from_millis(200)));
	let mut frames = player.frames();
	let mut pcm = player.pcm().expect("pulled PCM");
	let writer = tokio::spawn(stream(vec![rendition], Some(speech), Duration::from_secs(2)));

	// When each picture was handed out, and when each packet's first sample sounds.
	let mut shown = Vec::new();
	let mut heard = Vec::new();
	let mut last = 0.0;
	let end = Instant::now().saturating_add(Duration::from_secs(3));
	loop {
		tokio::select! {
			Some(frame) = frames.next() => shown.push((frame.timestamp, Instant::now())),
			Some(block) = pcm.read() => {
				for (offset, value) in block.data.iter().enumerate() {
					if *value != last && *value != 0.0 {
						let index = (*value * 1024.0).round() as u64 - 1;
						let at = Duration::from_secs_f64((block.position + offset as u64) as f64 / SAMPLE_RATE as f64);
						heard.push((PACKET_DURATION * index as u32, pcm.start().saturating_add(at)));
					}
					last = *value;
				}
			}
			() = kio::clock::sleep_until(end) => break,
		}
	}
	writer.await.unwrap();

	assert!(shown.len() >= 40, "{} pictures", shown.len());
	assert!(
		shown.windows(2).all(|pair| pair[0].0 < pair[1].0),
		"pictures out of order"
	);
	assert!(heard.len() >= 80, "{} packets", heard.len());
	// Media time against wall time: the same offset for every picture and every packet.
	let offset =
		|media: Duration, at: Instant| at.saturating_duration_since(Instant::ZERO).as_secs_f64() - media.as_secs_f64();
	let (first, at) = heard[heard.len() / 2];
	let audio = offset(first, at);
	for (timestamp, at) in &shown[shown.len() / 4..] {
		let video = offset(Duration::try_from(*timestamp).unwrap(), *at);
		assert!(
			(video - audio).abs() <= 0.005,
			"a picture {:.1} ms off the audio",
			(video - audio) * 1000.0
		);
	}
	for (media, at) in &heard[heard.len() / 4..] {
		assert!(
			(offset(*media, *at) - audio).abs() <= 0.001,
			"audio drifted {:.1} ms",
			(offset(*media, *at) - audio) * 1000.0
		);
	}
}

/// A stall longer than the delay runs pulled PCM dry once, and what arrives late after it is caught
/// up with: sped through with the stretch, trimmed without. Smooth audio counts nothing.
#[tokio::test(start_paused = true)]
async fn a_stall_is_counted_in_the_stats() {
	for stretch in [Duration::ZERO, Duration::from_millis(200)] {
		let origin = moq_tokio::origin::spawn();
		let (route, catalog) = publish(&origin);
		let mut speech = audio(&route, &catalog);
		let mut config = config(Duration::from_millis(100));
		config.stretch = stretch;
		let player = play(&origin, config);
		let start = Instant::now();
		let counts = || {
			let stats = player.stats();
			(stats.underruns, stats.skips, stats.trimmed, stats.accelerated)
		};
		for index in 0..150 {
			let mut due = PACKET_DURATION * index as u32;
			if (50..60).contains(&index) {
				due = PACKET_DURATION * 60;
			}
			kio::clock::sleep_until(start.saturating_add(due)).await;
			if index == 50 {
				assert_eq!(counts(), (0, 0, Duration::ZERO, Duration::ZERO), "{stretch:?}");
			}
			speech.write(packet(index)).unwrap();
		}
		let (underruns, skips, trimmed, accelerated) = counts();
		assert_eq!(underruns, 1, "{stretch:?}");
		assert_eq!(
			skips > 0,
			!trimmed.is_zero(),
			"{stretch:?}: {skips} skips of {trimmed:?}"
		);
		match stretch.is_zero() {
			true => assert!(
				!trimmed.is_zero() && accelerated.is_zero(),
				"{trimmed:?} {accelerated:?}"
			),
			false => assert!(!accelerated.is_zero(), "{accelerated:?}"),
		}
	}
}

/// Audio published at another rate than the pulled mix's is decoded to the mix's rate.
#[tokio::test(start_paused = true)]
async fn pcm_at_another_rate_pulls_at_the_mix_rate() {
	const RATE: u32 = 44_100;
	/// 20 ms at that rate.
	const SAMPLES: u64 = 882;
	let origin = moq_tokio::origin::spawn();
	let (route, catalog) = publish(&origin);
	let track = route
		.broadcast()
		.create_track("audio", hang::container::track_info(hang::catalog::PRIORITY.audio))
		.unwrap();
	let mut speech = catalog
		.audio(
			track,
			Wire::legacy(Kind::Audio),
			AudioConfig::new(AudioCodec::Pcm, RATE, 1),
		)
		.unwrap();
	let mut player = play(&origin, config(Duration::from_millis(100)));
	let mut pcm = player.pcm().expect("pulled PCM");
	let writer = tokio::spawn(async move {
		let start = Instant::now();
		let payload: Vec<u8> = std::iter::repeat_n(0.5f32.to_le_bytes(), SAMPLES as usize)
			.flatten()
			.collect();
		let mut index = 0u64;
		loop {
			kio::clock::sleep_until(start.saturating_add(PACKET_DURATION * index as u32)).await;
			let timestamp = moq_net::Timestamp::from_scale(index * SAMPLES, u64::from(RATE)).unwrap();
			speech
				.write(Frame::new(timestamp, Bytes::from(payload.clone())).with_keyframe(true))
				.unwrap();
			index += 1;
		}
	});

	until(&mut player, |player| player.stats().audio.is_some()).await;
	let heard = async {
		loop {
			let block = pcm.read().await.expect("the mix ended");
			if block.data.iter().any(|sample| *sample != 0.0) {
				return;
			}
		}
	};
	kio::clock::timeout(Duration::from_secs(3), heard)
		.await
		.expect("nothing sounded");
	writer.abort();
}

/// Dropping the player, or its driver while the player is still held, ends every handle it gave
/// out, once each hands over what it holds.
#[tokio::test(start_paused = true)]
async fn dropping_the_player_or_its_driver_ends_every_handle() {
	for held in [false, true] {
		let origin = moq_tokio::origin::spawn();
		let (route, catalog) = publish(&origin);
		let rendition = video(&route, &catalog, "video", 360, None);
		let (mut player, driver) = start(&origin, config(Duration::from_millis(100)));
		let driving = tokio::spawn(driver.run());
		let mut frames = player.frames();
		let mut pcm = player.pcm().expect("pulled PCM");
		let mut utterances = player.utterances();
		let writer = tokio::spawn(stream(vec![rendition], None, Duration::from_secs(10)));
		until(&mut player, |player| player.stats().video.is_some()).await;
		assert!(frames.next().await.is_some());

		let player = match held {
			true => {
				driving.abort();
				Some(player)
			}
			false => {
				drop(player);
				None
			}
		};
		let drained = async {
			while frames.next().await.is_some() {}
			while pcm.read().await.is_some() {}
			assert!(utterances.next().await.is_none());
		};
		kio::clock::timeout(Duration::from_secs(5), drained)
			.await
			.expect("a handle outlived what it plays");
		assert!(frames.ended());
		if let Some(player) = player {
			assert_eq!(player.status(), Status::Ended);
		}
		writer.abort();
	}
}

/// Once the origin closes, the run finishes and the PCM ends, while the player and its driver,
/// polled in place as an owner's task set polls it, are still held.
#[tokio::test(start_paused = true)]
async fn a_closed_origin_ends_the_run() {
	let origin = moq_tokio::origin::spawn();
	let (player, mut driver) = start(&origin, config(Duration::from_millis(100)));
	let mut pcm = player.pcm().expect("pulled PCM");
	drop(origin);
	let ended = async {
		kio::wait(|waiter| driver.poll_run(waiter)).await;
		while pcm.read().await.is_some() {}
	};
	kio::clock::timeout(Duration::from_secs(5), ended)
		.await
		.expect("the run outlived the origin");
	assert_eq!(player.status(), Status::Ended);
}

/// A player needs no runtime until its driver runs, and dropping the driver unrun ends it.
#[test]
fn a_player_starts_outside_a_runtime() {
	let (origin, _served) = moq_net::origin::Producer::new(Default::default());
	let (player, driver) = start(&origin, config(Duration::from_millis(100)));
	assert_eq!(player.status(), Status::Offline);
	drop(driver);
	assert_eq!(player.status(), Status::Ended);
	assert!(player.frames().ended());
}

/// A publisher that restarts comes back as a new identity, which the player follows.
#[tokio::test(start_paused = true)]
async fn a_restarted_publisher_plays_again() {
	let origin = moq_tokio::origin::spawn();
	let mut player = play(&origin, config(Duration::from_millis(100)));
	assert_eq!(player.status(), Status::Offline);

	let (route, catalog) = publish(&origin);
	let rendition = video(&route, &catalog, "video", 360, None);
	let writer = tokio::spawn(stream(vec![rendition], None, Duration::from_secs(60)));
	until(&mut player, |player| player.stats().video.is_some()).await;
	let Status::Online(first) = player.status() else {
		panic!("not online: {:?}", player.status());
	};
	assert!(
		player
			.catalog()
			.is_some_and(|catalog| catalog.video.renditions.contains_key("video"))
	);

	writer.abort();
	drop((route, catalog));
	until(&mut player, |player| player.status() == Status::Offline).await;
	assert!(!player.broadcast_finished(), "disconnect without a catalog finish");
	assert_eq!(player.stats().video, None);

	let (route, catalog) = publish(&origin);
	let rendition = video(&route, &catalog, "video", 360, None);
	let writer = tokio::spawn(stream(vec![rendition], None, Duration::from_secs(60)));
	until(&mut player, |player| player.stats().video.is_some()).await;
	let Status::Online(second) = player.status() else {
		panic!("not online: {:?}", player.status());
	};
	assert_ne!(first, second, "the restart is a new identity");
	writer.abort();
	drop((route, catalog));
}

/// Muting stops the audio rendition and pausing both, each resuming once let go.
#[tokio::test(start_paused = true)]
async fn mute_and_pause_stop_renditions_until_released() {
	let origin = moq_tokio::origin::spawn();
	let (route, catalog) = publish(&origin);
	let rendition = video(&route, &catalog, "video", 360, None);
	let speech = audio(&route, &catalog);
	let mut player = play(&origin, config(Duration::from_millis(100)));
	let writer = tokio::spawn(stream(vec![rendition], Some(speech), Duration::from_secs(60)));
	until(&mut player, halves(true, true)).await;

	player.set_muted(true);
	until(&mut player, halves(true, false)).await;
	player.set_muted(false);
	until(&mut player, halves(true, true)).await;

	player.set_paused(true);
	until(&mut player, halves(false, false)).await;
	// Unmuting while paused plays nothing.
	player.set_muted(true);
	player.set_muted(false);
	kio::clock::sleep(Duration::from_secs(1)).await;
	assert!(halves(false, false)(&player));
	player.set_paused(false);
	until(&mut player, halves(true, true)).await;
	writer.abort();
}

/// Another identity taking over reports only what it plays, none of what the one before did.
#[tokio::test(start_paused = true)]
async fn a_takeover_reports_only_what_it_plays() {
	let origin = moq_tokio::origin::spawn();
	let mut player = play(&origin, config(Duration::from_millis(100)));
	let (route, catalog) = publish(&origin);
	let rendition = video(&route, &catalog, "video", 360, None);
	let speech = audio(&route, &catalog);
	let writer = tokio::spawn(stream(vec![rendition], Some(speech), Duration::from_secs(60)));
	until(&mut player, |player| player.stats().audio.is_some()).await;
	let Status::Online(first) = player.status() else {
		panic!("not online: {:?}", player.status());
	};

	let (next_route, next_catalog) = publish(&origin);
	let next = video(&next_route, &next_catalog, "video", 360, None);
	let next_writer = tokio::spawn(stream(vec![next], None, Duration::from_secs(60)));
	until(&mut player, |player| {
		matches!(player.status(), Status::Online(online) if online != first) && player.stats().video.is_some()
	})
	.await;
	assert_eq!(player.stats().audio, None);
	writer.abort();
	next_writer.abort();
	drop((route, catalog, next_route, next_catalog));
}

#[tokio::test(start_paused = true)]
async fn only_an_entirely_skipped_catalog_reports_the_required_draft() {
	let empty = "the catalog contains no playable audio or video renditions";
	for (snapshot, expected) in [
		("{}", empty),
		(
			r#"{"video":{"renditions":{"next":{"version":6}}},"json":{"tracks":{"data":{"mode":"snapshot"}}}}"#,
			empty,
		),
		(
			r#"{"video":{"renditions":{"next":{"version":6}}},"include":{"other":{"version":7}}}"#,
			"all catalog entries were skipped (moq-hang draft 7 required to read them all)",
		),
	] {
		let origin = moq_tokio::origin::spawn();
		let route = origin.route("room", moq_net::origin::RouteOptions::hidden()).unwrap();
		let track = route
			.broadcast()
			.create_track(hang::Catalog::DEFAULT_NAME, hang::Catalog::default_track_info())
			.unwrap();
		let update = |ms, json: &'static str| {
			let at = moq_net::Timestamp::from_millis(ms).unwrap();
			track
				.append_group(moq_net::frame::Frame::new(at, json))
				.unwrap()
				.finish_at(ms + 1)
				.unwrap();
		};
		update(0, r#"{"audio":{"renditions":{"future":{"version":8}}}}"#);
		route.announce().unwrap();
		let mut player = play(&origin, pulled());
		until(&mut player, |p| p.catalog().is_some()).await;
		assert!(matches!(player.status(), Status::Online(_)));

		// Only the last snapshot can explain why playback never started.
		update(1, snapshot);
		let _finished = track.finish().unwrap();
		until(&mut player, |p| p.status().is_over()).await;
		assert_eq!(
			player.status(),
			Status::Failed(Error::Unplayable(expected.into())),
			"{snapshot}"
		);
	}
}

/// A broadcast with no video, muted throughout, plays nothing for want of trying: its end is no
/// failure.
#[tokio::test(start_paused = true)]
async fn a_muted_broadcast_without_video_ends_unplayed() {
	let origin = moq_tokio::origin::spawn();
	let mut player = play(&origin, config(Duration::from_millis(100)));
	player.set_muted(true);
	let (route, mut catalog) = publish(&origin);
	let speech = audio(&route, &catalog);
	until(&mut player, |player| player.catalog().is_some()).await;

	catalog.finish().unwrap();
	until(&mut player, |player| !matches!(player.status(), Status::Online(_))).await;
	kio::clock::sleep(Duration::from_secs(1)).await;
	assert_eq!(player.status(), Status::Offline);
	drop((route, catalog, speech));
}

#[tokio::test(start_paused = true)]
async fn congested_join_restart_and_resume_open_sd_first() {
	let origin = moq_tokio::origin::spawn();
	let estimate = moq_net::bandwidth::Producer::new();
	let config = granted(&estimate);
	// Stats can coalesce a wrong first pick and a correction in one driver poll.
	#[derive(Clone, Default)]
	struct Opens(Arc<Mutex<Vec<u32>>>);
	impl Decoders for Opens {
		type Decoder = Passthrough;

		async fn open(&self, config: &VideoConfig, _: &moq_video::decode::Config) -> anyhow::Result<Passthrough> {
			self.0.lock().unwrap().push(config.coded_height.unwrap());
			Ok(Passthrough::default())
		}
	}
	let opens = Opens::default();
	let (mut player, driver) = Player::start(
		origin.consume(),
		moq_net::Path::new("room").unwrap(),
		config,
		opens.clone(),
	)
	.unwrap();
	tokio::spawn(driver.run());
	let low = Some(Rate::from_kbps(400));
	for _ in 0..2 {
		estimate.set(low).unwrap();
		let (route, catalog) = publish(&origin);
		let mut hd = video(&route, &catalog, "hd", 720, Some(2_000_000));
		let mut sd = video(&route, &catalog, "sd", 360, Some(500_000));
		hd.write(picture(0)).unwrap();
		sd.write(picture(0)).unwrap();
		until(&mut player, |p| p.stats().video.is_some()).await;
		assert_eq!(std::mem::take(&mut *opens.0.lock().unwrap()), [360]);
		assert_eq!(player.stats().grant, low);

		estimate.set(Some(Rate::from_mbps(10))).unwrap();
		until(&mut player, playing("hd")).await;
		assert_eq!(std::mem::take(&mut *opens.0.lock().unwrap()), [720]);
		player.set_paused(true);
		until(&mut player, |p| p.stats().grant.is_none() && p.stats().video.is_none()).await;
		estimate.set(low).unwrap();
		player.set_paused(false);
		until(&mut player, |p| p.stats().video.is_some()).await;
		assert_eq!(std::mem::take(&mut *opens.0.lock().unwrap()), [360]);
		assert_eq!(player.stats().grant, low);
		drop((route, catalog, hd, sd));
		until(&mut player, |p| p.status() == Status::Offline).await;
	}
}

#[tokio::test(start_paused = true)]
async fn resizing_a_live_claim_switches_to_the_newly_funded_rendition() {
	let origin = moq_tokio::origin::spawn();
	let (route, catalog) = publish(&origin);
	let mut sd = video(&route, &catalog, "sd", 360, Some(500_000));
	sd.write(picture(0)).unwrap();
	let estimate = moq_net::bandwidth::Producer::new();
	estimate.set(Some(Rate::from_mbps(10))).unwrap();
	let config = granted(&estimate);
	let mut player = play(&origin, config);
	until(&mut player, playing("sd")).await;
	assert_eq!(player.stats().grant, Some(Rate::from_kbps(625)));

	let mut hd = video(&route, &catalog, "hd", 720, Some(2_000_000));
	hd.write(picture(0)).unwrap();
	until(&mut player, playing("hd")).await;
	assert_eq!(player.stats().grant, Some(Rate::from_kbps(2500)));
}

/// A rendition switch that queues the replacement's first picture behind the poster does not
/// present that timestamp a second time.
#[tokio::test(start_paused = true)]
async fn a_rendition_switch_does_not_repeat_a_poster_timestamp() {
	let origin = moq_tokio::origin::spawn();
	let (route, catalog) = publish(&origin);
	let mut hd = video(&route, &catalog, "hd", 720, Some(2_000_000));
	let mut sd = video(&route, &catalog, "sd", 360, Some(500_000));
	hd.write(picture(0)).unwrap();
	let estimate = moq_net::bandwidth::Producer::new();
	estimate.set(Some(Rate::from_mbps(10))).unwrap();
	let mut player = play(&origin, granted(&estimate));
	let mut frames = player.frames();
	let (send, mut shown) = tokio::sync::mpsc::unbounded_channel();
	let presenter = tokio::spawn(async move {
		for _ in 0..2 {
			send.send(frames.next().await.unwrap().timestamp).unwrap();
		}
	});
	assert_eq!(shown.recv().await, Some(picture(0).timestamp));

	sd.write(picture(0)).unwrap();
	estimate.set(Some(Rate::from_kbps(400))).unwrap();
	until(&mut player, playing("sd")).await;
	tokio::time::advance(Duration::from_millis(100)).await;
	tokio::task::yield_now().await;
	assert!(shown.try_recv().is_err(), "timestamp zero was presented twice");
	sd.write(picture(1)).unwrap();
	tokio::time::advance(FRAME_DURATION).await;
	assert_eq!(shown.recv().await, Some(picture(1).timestamp));
	presenter.abort();
}

/// Video plays the best rendition the player's slice of the receive estimate funds: it
/// switches down within a few seconds of the estimate dropping, and back up once it recovers.
#[tokio::test(start_paused = true)]
async fn the_grant_switches_video_down_and_back_up() {
	let origin = moq_tokio::origin::spawn();
	let (route, catalog) = publish(&origin);
	let hd = video(&route, &catalog, "hd", 720, Some(2_000_000));
	let sd = video(&route, &catalog, "sd", 360, Some(500_000));
	let writer = tokio::spawn(stream(vec![hd, sd], None, Duration::from_secs(60)));
	let estimate = moq_net::bandwidth::Producer::new();
	estimate.set(Some(Rate::from_mbps(10))).unwrap();
	let config = granted(&estimate);
	let mut player = play(&origin, config);
	let mut frames = player.frames();
	let presenter = tokio::spawn(async move { while frames.next().await.is_some() {} });

	until(&mut player, playing("hd")).await;
	// Claimed up to what the best rendition needs over the margin.
	until(&mut player, |player| {
		player.stats().grant == Some(Rate::from_bps(2_500_000))
	})
	.await;

	estimate.set(Some(Rate::from_kbps(400))).unwrap();
	let dropped = Instant::now();
	until(&mut player, playing("sd")).await;
	assert!(dropped.elapsed() <= Duration::from_secs(2), "{:?}", dropped.elapsed());

	estimate.set(Some(Rate::from_mbps(10))).unwrap();
	let recovered = Instant::now();
	until(&mut player, playing("hd")).await;
	assert!(
		recovered.elapsed() <= Duration::from_secs(2),
		"{:?}",
		recovered.elapsed()
	);

	// A gap in the estimate holds what plays.
	estimate.set(None).unwrap();
	kio::clock::sleep(Duration::from_secs(2)).await;
	assert!(playing("hd")(&player));
	writer.abort();
	presenter.abort();
}

/// A switch down that the grant took back before its rendition answered leaves the next drop
/// free to switch down again.
#[tokio::test(start_paused = true)]
async fn a_switch_taken_back_switches_down_again() {
	let origin = moq_tokio::origin::spawn();
	let (route, catalog) = publish(&origin);
	let mut hd = video(&route, &catalog, "hd", 720, Some(2_000_000));
	let mut sd = video(&route, &catalog, "sd", 360, Some(500_000));
	let gate = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
	let writer = tokio::spawn({
		let gate = gate.clone();
		async move {
			let start = Instant::now();
			let mut open = false;
			let mut index = 0u64;
			loop {
				kio::clock::sleep_until(start.saturating_add(FRAME_DURATION * index as u32)).await;
				hd.write(picture(index)).unwrap();
				// The low rendition answers from the first keyframe once the gate opens.
				open |= gate.load(std::sync::atomic::Ordering::Relaxed) && index.is_multiple_of(GOP);
				if open {
					sd.write(picture(index)).unwrap();
				}
				index += 1;
			}
		}
	});
	let estimate = moq_net::bandwidth::Producer::new();
	estimate.set(Some(Rate::from_mbps(10))).unwrap();
	let config = granted(&estimate);
	let mut player = play(&origin, config);
	let mut frames = player.frames();
	let presenter = tokio::spawn(async move { while frames.next().await.is_some() {} });
	until(&mut player, playing("hd")).await;

	// The switch down waits on a rendition that never answers, until the grant takes it back.
	estimate.set(Some(Rate::from_kbps(400))).unwrap();
	kio::clock::sleep(Duration::from_secs(2)).await;
	estimate.set(Some(Rate::from_mbps(10))).unwrap();
	kio::clock::sleep(Duration::from_secs(1)).await;
	assert!(playing("hd")(&player));

	gate.store(true, std::sync::atomic::Ordering::Relaxed);
	kio::clock::sleep(FRAME_DURATION * GOP as u32).await;
	estimate.set(Some(Rate::from_kbps(400))).unwrap();
	let dropped = Instant::now();
	until(&mut player, playing("sd")).await;
	assert!(dropped.elapsed() <= Duration::from_secs(2), "{:?}", dropped.elapsed());
	writer.abort();
	presenter.abort();
}

/// An aborted bandwidth upgrade waits for continuous headroom before retrying.
#[tokio::test(start_paused = true)]
async fn an_aborted_bandwidth_upgrade_backs_off() {
	let origin = moq_tokio::origin::spawn();
	let (route, catalog) = publish(&origin);
	let mut hd = video(&route, &catalog, "hd", 720, Some(2_000_000));
	let mut sd = video(&route, &catalog, "sd", 360, Some(500_000));
	let gate = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
	let writer = tokio::spawn({
		let gate = gate.clone();
		async move {
			let start = Instant::now();
			for index in 0u64..=u64::MAX {
				kio::clock::sleep_until(start.saturating_add(FRAME_DURATION * index as u32)).await;
				sd.write(picture(index)).unwrap();
				if gate.load(std::sync::atomic::Ordering::Relaxed) && index.is_multiple_of(GOP) {
					hd.write(picture(index)).unwrap();
				}
			}
		}
	});
	let estimate = moq_net::bandwidth::Producer::new();
	estimate.set(Some(Rate::from_kbps(400))).unwrap();
	let mut player = play(&origin, granted(&estimate));
	let mut frames = player.frames();
	let presenter = tokio::spawn(async move { while frames.next().await.is_some() {} });
	until(&mut player, playing("sd")).await;

	estimate.set(Some(Rate::from_mbps(10))).unwrap();
	kio::clock::sleep(FRAME_DURATION).await;
	estimate.set(Some(Rate::from_kbps(400))).unwrap();
	kio::clock::sleep(FRAME_DURATION).await;
	assert!(playing("sd")(&player));

	gate.store(true, std::sync::atomic::Ordering::Relaxed);
	estimate.set(Some(Rate::from_mbps(10))).unwrap();
	kio::clock::sleep(Duration::from_secs(1)).await;
	assert!(playing("sd")(&player));
	until(&mut player, playing("hd")).await;

	writer.abort();
	presenter.abort();
}

/// A promoted upgrade that immediately loses its grant is held back before retrying.
#[tokio::test(start_paused = true)]
async fn a_rapid_promotion_downswitch_backs_off() {
	let origin = moq_tokio::origin::spawn();
	let (route, catalog) = publish(&origin);
	let hd = video(&route, &catalog, "hd", 720, Some(2_000_000));
	let sd = video(&route, &catalog, "sd", 360, Some(500_000));
	let writer = tokio::spawn(stream(vec![hd, sd], None, Duration::from_secs(60)));
	let estimate = moq_net::bandwidth::Producer::new();
	estimate.set(Some(Rate::from_kbps(400))).unwrap();
	let mut player = play(&origin, granted(&estimate));
	let mut frames = player.frames();
	let presenter = tokio::spawn(async move { while frames.next().await.is_some() {} });
	until(&mut player, playing("sd")).await;

	estimate.set(Some(Rate::from_mbps(10))).unwrap();
	until(&mut player, playing("hd")).await;
	estimate.set(Some(Rate::from_kbps(400))).unwrap();
	until(&mut player, playing("sd")).await;

	// The rapid descent records a failed HD promotion, so the exact ceiling does not reopen it yet.
	estimate.set(Some(Rate::from_mbps(10))).unwrap();
	kio::clock::sleep(Duration::from_secs(1)).await;
	assert!(playing("sd")(&player));
	kio::clock::sleep(Duration::from_secs(1)).await;
	until(&mut player, playing("hd")).await;

	writer.abort();
	presenter.abort();
}

/// A dip that ends before the lower rendition answers charges nothing to the one still playing.
#[tokio::test(start_paused = true)]
async fn a_cancelled_down_switch_does_not_back_off() {
	let origin = moq_tokio::origin::spawn();
	let (route, catalog) = publish(&origin);
	let high = video(&route, &catalog, "high", 1080, Some(4_000_000));
	let _mid = video(&route, &catalog, "mid", 720, Some(2_400_000));
	let low = video(&route, &catalog, "low", 360, Some(800_000));
	let writer = tokio::spawn(stream(vec![high, low], None, Duration::from_secs(60)));
	let estimate = moq_net::bandwidth::Producer::new();
	estimate.set(Some(Rate::from_kbps(400))).unwrap();
	let mut player = play(&origin, granted(&estimate));
	let mut frames = player.frames();
	let presenter = tokio::spawn(async move { while frames.next().await.is_some() {} });
	until(&mut player, playing("low")).await;
	estimate.set(Some(Rate::from_mbps(10))).unwrap();
	until(&mut player, playing("high")).await;

	// The middle rung never answers, so the switch down is still waiting when the grant recovers.
	kio::clock::sleep(Duration::from_secs(2)).await;
	estimate.set(Some(Rate::from_mbps(3))).unwrap();
	kio::clock::sleep(Duration::from_millis(200)).await;
	estimate.set(Some(Rate::from_mbps(10))).unwrap();
	kio::clock::sleep(Duration::from_secs(6)).await;
	assert!(playing("high")(&player));

	// A real drop long after the promotion recovers without a cooldown.
	estimate.set(Some(Rate::from_mbps(1))).unwrap();
	until(&mut player, playing("low")).await;
	estimate.set(Some(Rate::from_mbps(10))).unwrap();
	let recovered = Instant::now();
	until(&mut player, playing("high")).await;
	assert!(
		recovered.elapsed() <= Duration::from_secs(1),
		"{:?}",
		recovered.elapsed()
	);

	writer.abort();
	presenter.abort();
}

/// A cooldown that ends while the viewport turns is acted on once the turn is over, rather than
/// lost until the exponent resets.
#[tokio::test(start_paused = true)]
async fn a_cooldown_ending_during_a_turn_still_retries() {
	use hang::catalog::Orientation;

	let origin = moq_tokio::origin::spawn();
	let (route, catalog) = publish(&origin);
	let mut hd = video(&route, &catalog, "hd", 720, Some(2_000_000));
	let mut sd = video(&route, &catalog, "sd", 360, Some(500_000));
	// Never writes a picture, so a turn to it stays under way.
	let _tall = portrait(&route, &catalog, "tall", 720, 2_000_000);
	let gate = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
	let writer = tokio::spawn({
		let gate = gate.clone();
		async move {
			let start = Instant::now();
			let mut open = false;
			for index in 0u64..=u64::MAX {
				kio::clock::sleep_until(start.saturating_add(FRAME_DURATION * index as u32)).await;
				sd.write(picture(index)).unwrap();
				open |= gate.load(std::sync::atomic::Ordering::Relaxed) && index.is_multiple_of(GOP);
				if open {
					hd.write(picture(index)).unwrap();
				}
			}
		}
	});
	let estimate = moq_net::bandwidth::Producer::new();
	estimate.set(Some(Rate::from_kbps(400))).unwrap();
	let mut player = play(&origin, granted(&estimate));
	player.set_video_target(crate::video::Target::new(Some(Orientation::Landscape)));
	let mut frames = player.frames();
	let presenter = tokio::spawn(async move { while frames.next().await.is_some() {} });
	until(&mut player, playing("sd")).await;

	// An aborted upgrade, then headroom that holds from here on.
	estimate.set(Some(Rate::from_mbps(10))).unwrap();
	kio::clock::sleep(FRAME_DURATION).await;
	estimate.set(Some(Rate::from_kbps(400))).unwrap();
	kio::clock::sleep(FRAME_DURATION).await;
	gate.store(true, std::sync::atomic::Ordering::Relaxed);
	estimate.set(Some(Rate::from_mbps(10))).unwrap();

	// The two-second cooldown ends while the turn is under way.
	kio::clock::sleep(Duration::from_secs(1)).await;
	player.set_video_target(crate::video::Target::new(Some(Orientation::Portrait)));
	kio::clock::sleep(Duration::from_secs(2)).await;
	assert!(playing("sd")(&player));
	player.set_video_target(crate::video::Target::new(Some(Orientation::Landscape)));
	let turned = Instant::now();
	until(&mut player, playing("hd")).await;
	assert!(turned.elapsed() <= Duration::from_secs(1), "{:?}", turned.elapsed());

	writer.abort();
	presenter.abort();
}

/// A cheaper portrait that fails before its first frame must not price the landscape
/// rendition still playing out of its own grant.
#[tokio::test(start_paused = true)]
async fn a_failed_turn_keeps_the_running_rendition_funded() {
	use hang::catalog::Orientation;

	for (congested, switching) in [(false, false), (true, false), (false, true)] {
		let origin = moq_tokio::origin::spawn();
		let (route, mut catalog) = publish(&origin);
		let mut high = video(&route, &catalog, "high", 1080, Some(4_000_000));
		let mut low = video(&route, &catalog, "low", 360, Some(800_000));
		let mid = video(&route, &catalog, "mid", 720, Some(2_400_000));
		high.write(picture(0)).unwrap();
		low.write(picture(0)).unwrap();
		// Keep the catalog unchanged when the portrait track fails.
		let info = hang::container::track_info(hang::catalog::PRIORITY.video);
		let tall = route.broadcast().create_track("tall", info).unwrap();
		let mut config = VideoConfig::new(VideoCodec::VP8);
		config.container = hang::catalog::Container::Legacy;
		config.coded_width = Some(720);
		config.coded_height = Some(1280);
		config.bitrate = Some(1_000_000);
		catalog
			.mutate(|c| c.video.insert("tall", config).unwrap(), None)
			.unwrap();

		let estimate = moq_net::bandwidth::Producer::new();
		estimate.set(Some(Rate::from_mbps(10))).unwrap();
		let mut player = play(&origin, granted(&estimate));
		player.set_video_target(crate::video::Target::new(Some(Orientation::Landscape)));
		until(&mut player, playing("high")).await;
		if switching {
			// A turn can also interrupt a bandwidth switch whose replacement hasn't answered.
			estimate.set(Some(Rate::from_mbps(3))).unwrap();
			mid.demand().refresh().await.unwrap();
		}
		player.set_video_target(crate::video::Target::new(Some(Orientation::Portrait)));
		tall.demand().refresh().await.unwrap();
		if switching {
			estimate.set(Some(Rate::from_mbps(10))).unwrap();
		}
		until(&mut player, |p| p.stats().grant == Some(Rate::from_mbps(4))).await;
		if congested {
			estimate.set(Some(Rate::from_mbps(1))).unwrap();
			until(&mut player, |p| p.stats().grant == Some(Rate::from_mbps(1))).await;
		}
		drop(tall);
		if !congested {
			// The landscape ladder can claim its upgrade margin again after the failure.
			until(&mut player, |p| p.stats().grant == Some(Rate::from_mbps(5))).await;
			assert!(playing("high")(&player));
			// A new label must not retry the failed turn or hide the next grant drop.
			catalog
				.mutate(
					|c| c.video.renditions.get_mut("tall").unwrap().label = Some("updated".into()),
					None,
				)
				.unwrap();
			until(&mut player, |p| {
				p.catalog().is_some_and(|c| c.video.renditions["tall"].label.is_some())
			})
			.await;
			assert_eq!(player.stats().grant, Some(Rate::from_mbps(5)));
			estimate.set(Some(Rate::from_mbps(1))).unwrap();
		}

		// A real dip must reach the landscape ladder whether it preceded or followed the failure.
		until(&mut player, playing("low")).await;
		estimate.set(Some(Rate::from_mbps(10))).unwrap();
		until(&mut player, playing("high")).await;
	}
}

/// The grant rose while the portrait was opening. Neither viewport changes the ceiling.
#[tokio::test(start_paused = true)]
async fn an_abandoned_turn_applies_a_grant_rise() {
	use hang::catalog::Orientation;

	let origin = moq_tokio::origin::spawn();
	let (route, catalog) = publish(&origin);
	let mut high = video(&route, &catalog, "high", 1080, Some(4_000_000));
	let mut low = video(&route, &catalog, "low", 360, Some(800_000));
	let tall = portrait(&route, &catalog, "tall", 1080, 4_000_000);
	high.write(picture(0)).unwrap();
	low.write(picture(0)).unwrap();
	let estimate = moq_net::bandwidth::Producer::new();
	estimate.set(Some(Rate::from_mbps(1))).unwrap();
	let mut player = play(&origin, granted(&estimate));
	player.set_video_target(crate::video::Target::new(Some(Orientation::Landscape)));
	until(&mut player, playing("low")).await;
	player.set_video_target(crate::video::Target::new(Some(Orientation::Portrait)));
	tall.demand().refresh().await.unwrap();
	estimate.set(Some(Rate::from_mbps(5))).unwrap();
	until(&mut player, |p| p.stats().grant == Some(Rate::from_mbps(5))).await;
	assert!(playing("low")(&player));

	player.set_video_target(crate::video::Target::new(Some(Orientation::Landscape)));
	until(&mut player, playing("high")).await;
}

/// The turn finishes on the portrait that was affordable when it started. Its first
/// picture must also wake selection for the grant that arrived while it was opening.
#[tokio::test(start_paused = true)]
async fn a_completed_turn_applies_a_grant_drop() {
	use hang::catalog::Orientation;

	let origin = moq_tokio::origin::spawn();
	let (route, catalog) = publish(&origin);
	let mut wide = video(&route, &catalog, "wide", 1080, Some(4_000_000));
	let mut tall = portrait(&route, &catalog, "tall", 1080, 4_000_000);
	let mut small = portrait(&route, &catalog, "small", 360, 800_000);
	wide.write(picture(0)).unwrap();
	small.write(picture(0)).unwrap();
	let estimate = moq_net::bandwidth::Producer::new();
	estimate.set(Some(Rate::from_mbps(5))).unwrap();
	let mut player = play(&origin, granted(&estimate));
	player.set_video_target(crate::video::Target::new(Some(Orientation::Landscape)));
	until(&mut player, playing("wide")).await;
	player.set_video_target(crate::video::Target::new(Some(Orientation::Portrait)));
	tall.demand().refresh().await.unwrap();
	estimate.set(Some(Rate::from_mbps(1))).unwrap();
	until(&mut player, |p| p.stats().grant == Some(Rate::from_mbps(1))).await;
	assert!(playing("wide")(&player));

	tall.write(picture(0)).unwrap();
	until(&mut player, playing("small")).await;
}

/// A turn taken back leaves no mark on the rendition that played through it, though the turn
/// shrank the budget within the stability window.
#[tokio::test(start_paused = true)]
async fn an_abandoned_turn_does_not_back_off() {
	use hang::catalog::Orientation;

	let origin = moq_tokio::origin::spawn();
	let (route, catalog) = publish(&origin);
	let high = video(&route, &catalog, "high", 1080, Some(4_000_000));
	let low = video(&route, &catalog, "low", 360, Some(800_000));
	// Never writes a picture, so a turn to it stays under way.
	let _tall = portrait(&route, &catalog, "tall", 720, 1_000_000);
	let writer = tokio::spawn(stream(vec![high, low], None, Duration::from_secs(60)));
	let estimate = moq_net::bandwidth::Producer::new();
	estimate.set(Some(Rate::from_kbps(400))).unwrap();
	let mut player = play(&origin, granted(&estimate));
	player.set_video_target(crate::video::Target::new(Some(Orientation::Landscape)));
	let mut frames = player.frames();
	let presenter = tokio::spawn(async move { while frames.next().await.is_some() {} });
	until(&mut player, playing("low")).await;
	estimate.set(Some(Rate::from_mbps(10))).unwrap();
	until(&mut player, playing("high")).await;

	// The budget falls while the turn is under way, and recovers only after it is taken back.
	kio::clock::sleep(Duration::from_secs(1)).await;
	player.set_video_target(crate::video::Target::new(Some(Orientation::Portrait)));
	kio::clock::sleep(Duration::from_secs(1)).await;
	estimate.set(Some(Rate::from_mbps(1))).unwrap();
	until(&mut player, |p| p.stats().grant == Some(Rate::from_mbps(1))).await;
	kio::clock::sleep(Duration::from_secs(6)).await;
	assert!(playing("high")(&player));
	player.set_video_target(crate::video::Target::new(Some(Orientation::Landscape)));
	let turned = Instant::now();
	until(&mut player, playing("low")).await;
	assert!(turned.elapsed() <= Duration::from_secs(1), "{:?}", turned.elapsed());

	// The high rendition played past the window, so leaving it charged nothing.
	estimate.set(Some(Rate::from_mbps(10))).unwrap();
	let recovered = Instant::now();
	until(&mut player, playing("high")).await;
	assert!(
		recovered.elapsed() <= Duration::from_secs(1),
		"{:?}",
		recovered.elapsed()
	);

	writer.abort();
	presenter.abort();
}

/// A two-step congestion descent never marks the intermediate rendition as a promotion.
#[tokio::test(start_paused = true)]
async fn a_congestion_descent_does_not_backoff_the_intermediate_rung() {
	let origin = moq_tokio::origin::spawn();
	let (route, catalog) = publish(&origin);
	let high = video(&route, &catalog, "high", 1080, Some(4_000_000));
	let mid = video(&route, &catalog, "mid", 720, Some(2_400_000));
	let low = video(&route, &catalog, "low", 360, Some(800_000));
	let writer = tokio::spawn(stream(vec![high, mid, low], None, Duration::from_secs(60)));
	let estimate = moq_net::bandwidth::Producer::new();
	estimate.set(Some(Rate::from_mbps(10))).unwrap();
	let mut player = play(&origin, granted(&estimate));
	let mut frames = player.frames();
	let presenter = tokio::spawn(async move { while frames.next().await.is_some() {} });
	until(&mut player, playing("high")).await;

	// Two congestion descents happen within the promotion-stability window.
	estimate.set(Some(Rate::from_mbps(3))).unwrap();
	until(&mut player, playing("mid")).await;
	estimate.set(Some(Rate::from_mbps(1))).unwrap();
	until(&mut player, playing("low")).await;

	// The middle rung was reached by a descent, so it has no cooldown on recovery.
	estimate.set(Some(Rate::from_mbps(3))).unwrap();
	kio::clock::sleep(Duration::from_millis(100)).await;
	assert!(playing("mid")(&player));

	writer.abort();
	presenter.abort();
}

/// A slow retry still opening past BACKOFF_RESET keeps its failure count and doubles on abort.
#[tokio::test(start_paused = true)]
async fn a_stalled_retry_past_backoff_reset_still_doubles_cooldown() {
	let origin = moq_tokio::origin::spawn();
	let (route, catalog) = publish(&origin);
	let mut hd = video(&route, &catalog, "hd", 720, Some(2_000_000));
	let mut sd = video(&route, &catalog, "sd", 360, Some(500_000));
	let gate = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
	let writer = tokio::spawn({
		let gate = gate.clone();
		async move {
			let start = Instant::now();
			for index in 0u64..=u64::MAX {
				kio::clock::sleep_until(start.saturating_add(FRAME_DURATION * index as u32)).await;
				sd.write(picture(index)).unwrap();
				if gate.load(std::sync::atomic::Ordering::Relaxed) && index.is_multiple_of(GOP) {
					hd.write(picture(index)).unwrap();
				}
			}
		}
	});
	let estimate = moq_net::bandwidth::Producer::new();
	estimate.set(Some(Rate::from_kbps(400))).unwrap();
	let mut player = play(&origin, granted(&estimate));
	let mut frames = player.frames();
	let presenter = tokio::spawn(async move { while frames.next().await.is_some() {} });
	until(&mut player, playing("sd")).await;

	// First abort -> failures = 1 (2s cooldown).
	estimate.set(Some(Rate::from_mbps(10))).unwrap();
	kio::clock::sleep(FRAME_DURATION).await;
	estimate.set(Some(Rate::from_kbps(400))).unwrap();
	kio::clock::sleep(FRAME_DURATION).await;

	// Regain headroom, wait past cooldown (2s) + BACKOFF_RESET (12s) while hd stays stalled opening.
	estimate.set(Some(Rate::from_mbps(10))).unwrap();
	kio::clock::sleep(Duration::from_secs(15)).await;
	assert!(playing("sd")(&player));

	// Second abort must double the cooldown to 4s instead of resetting back to 2s.
	estimate.set(Some(Rate::from_kbps(400))).unwrap();
	kio::clock::sleep(FRAME_DURATION).await;
	gate.store(true, std::sync::atomic::Ordering::Relaxed);
	estimate.set(Some(Rate::from_mbps(10))).unwrap();
	kio::clock::sleep(Duration::from_secs(3)).await;
	assert!(playing("sd")(&player));
	until(&mut player, playing("hd")).await;

	writer.abort();
	presenter.abort();
}

/// Aborting a multi-candidate upgrade after the top candidate was rejected charges the active one.
#[tokio::test(start_paused = true)]
async fn aborting_a_multi_candidate_upgrade_charges_the_active_candidate() {
	let origin = moq_tokio::origin::spawn();
	let (route, mut catalog) = publish(&origin);
	let mut mid = video(&route, &catalog, "mid", 720, Some(2_000_000));
	let mut low = video(&route, &catalog, "low", 360, Some(500_000));
	// Top candidate fails decoder open immediately so open_first moves on to `mid`.
	let mut unsupported = VideoConfig::new(VideoCodec::Unknown("unsupported".into()));
	unsupported.coded_width = Some(1920);
	unsupported.coded_height = Some(1080);
	unsupported.bitrate = Some(4_000_000);
	catalog
		.mutate(
			|c| {
				c.video.insert("high", unsupported).unwrap();
			},
			None,
		)
		.unwrap();

	let gate = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
	let writer = tokio::spawn({
		let gate = gate.clone();
		async move {
			let start = Instant::now();
			for index in 0u64..=u64::MAX {
				kio::clock::sleep_until(start.saturating_add(FRAME_DURATION * index as u32)).await;
				low.write(picture(index)).unwrap();
				if gate.load(std::sync::atomic::Ordering::Relaxed) && index.is_multiple_of(GOP) {
					mid.write(picture(index)).unwrap();
				}
			}
		}
	});
	let estimate = moq_net::bandwidth::Producer::new();
	estimate.set(Some(Rate::from_kbps(400))).unwrap();
	let (mut player, driver) = Player::start(
		origin.consume(),
		moq_net::Path::new("room").unwrap(),
		granted(&estimate),
		VideoAttempts::default(),
	)
	.unwrap();
	tokio::spawn(driver.run());
	let mut frames = player.frames();
	let presenter = tokio::spawn(async move { while frames.next().await.is_some() {} });
	until(&mut player, playing("low")).await;

	// Upgrade sees [high, mid]: `high` is rejected immediately, leaving `mid` actively opening.
	estimate.set(Some(Rate::from_mbps(10))).unwrap();
	kio::clock::sleep(FRAME_DURATION).await;
	// Drop budget to abort the upgrade while stuck on `mid`.
	estimate.set(Some(Rate::from_kbps(400))).unwrap();
	kio::clock::sleep(FRAME_DURATION).await;
	assert!(playing("low")(&player));

	// Restore budget to fund `mid` (not `high`) and let `mid` produce frames: `mid` must wait its 2s cooldown.
	gate.store(true, std::sync::atomic::Ordering::Relaxed);
	estimate.set(Some(Rate::from_mbps(3))).unwrap();
	kio::clock::sleep(Duration::from_secs(1)).await;
	assert!(playing("low")(&player));
	until(&mut player, playing("mid")).await;

	writer.abort();
	presenter.abort();
}

/// Repicking from an unavailable top rung fails that rung and holds it back on recovery.
#[tokio::test(start_paused = true)]
async fn a_repicked_bandwidth_upgrade_backs_off_the_top_rung() {
	let origin = moq_tokio::origin::spawn();
	let (route, catalog) = publish(&origin);
	let mut high = video(&route, &catalog, "high", 1080, Some(4_000_000));
	let mut mid = video(&route, &catalog, "mid", 720, Some(2_400_000));
	let mut low = video(&route, &catalog, "low", 360, Some(800_000));
	let gate = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
	let writer = tokio::spawn({
		let gate = gate.clone();
		async move {
			let start = Instant::now();
			let mut open = false;
			for index in 0u64..=u64::MAX {
				kio::clock::sleep_until(start.saturating_add(FRAME_DURATION * index as u32)).await;
				low.write(picture(index)).unwrap();
				mid.write(picture(index)).unwrap();
				open |= gate.load(std::sync::atomic::Ordering::Relaxed) && index.is_multiple_of(GOP);
				if open {
					high.write(picture(index)).unwrap();
				}
			}
		}
	});
	let estimate = moq_net::bandwidth::Producer::new();
	estimate.set(Some(Rate::from_kbps(400))).unwrap();
	let mut player = play(&origin, granted(&estimate));
	let mut frames = player.frames();
	let presenter = tokio::spawn(async move { while frames.next().await.is_some() {} });
	until(&mut player, playing("low")).await;

	// The top rung is selected but cannot answer, then the grant only funds the middle rung.
	estimate.set(Some(Rate::from_mbps(10))).unwrap();
	kio::clock::sleep(Duration::from_millis(100)).await;
	estimate.set(Some(Rate::from_mbps(3))).unwrap();
	until(&mut player, playing("mid")).await;

	gate.store(true, std::sync::atomic::Ordering::Relaxed);
	estimate.set(Some(Rate::from_mbps(10))).unwrap();
	kio::clock::sleep(Duration::from_secs(1)).await;
	assert!(playing("mid")(&player));
	kio::clock::sleep(Duration::from_secs(1)).await;
	until(&mut player, playing("high")).await;

	writer.abort();
	presenter.abort();
}

/// A pending higher upgrade does not hide a rapid descent of the promoted rendition below it.
#[tokio::test(start_paused = true)]
async fn a_pending_upgrade_keeps_the_promoted_rung_backed_off() {
	let origin = moq_tokio::origin::spawn();
	let (route, catalog) = publish(&origin);
	let _high = video(&route, &catalog, "high", 1080, Some(4_000_000));
	let mut mid = video(&route, &catalog, "mid", 720, Some(2_400_000));
	let mut low = video(&route, &catalog, "low", 360, Some(800_000));
	let writer = tokio::spawn(async move {
		let start = Instant::now();
		for index in 0u64..=u64::MAX {
			kio::clock::sleep_until(start.saturating_add(FRAME_DURATION * index as u32)).await;
			low.write(picture(index)).unwrap();
			mid.write(picture(index)).unwrap();
		}
	});
	let estimate = moq_net::bandwidth::Producer::new();
	estimate.set(Some(Rate::from_kbps(400))).unwrap();
	let mut player = play(&origin, granted(&estimate));
	let mut frames = player.frames();
	let presenter = tokio::spawn(async move { while frames.next().await.is_some() {} });
	until(&mut player, playing("low")).await;

	// Promote the middle rung, then start a top-rung opening that cannot answer.
	estimate.set(Some(Rate::from_mbps(3))).unwrap();
	until(&mut player, playing("mid")).await;
	estimate.set(Some(Rate::from_mbps(10))).unwrap();
	kio::clock::sleep(Duration::from_millis(100)).await;
	estimate.set(Some(Rate::from_mbps(1))).unwrap();
	until(&mut player, playing("low")).await;

	// The promoted middle rung is held back when the grant recovers, despite the pending top opening.
	estimate.set(Some(Rate::from_mbps(3))).unwrap();
	kio::clock::sleep(Duration::from_secs(1)).await;
	assert!(playing("low")(&player));
	kio::clock::sleep(Duration::from_secs(1)).await;
	until(&mut player, playing("mid")).await;

	writer.abort();
	presenter.abort();
}

/// A switch to a rendition whose encoder just restarted keeps the picture until that rendition has
/// a newer one: its declared stop says nothing about the picture another rendition put up.
#[tokio::test(start_paused = true)]
async fn a_switch_to_a_restarted_rendition_never_steps_back() {
	// The low rendition stops here, and an unscheduled keyframe resumes it five pictures below what
	// the high one has shown by the switch, as when the uplink grant disables a rung and resumes it.
	const RESTART: u64 = 26;
	const SHOWN: u64 = 30;
	let origin = moq_tokio::origin::spawn();
	let (route, catalog) = publish(&origin);
	let mut hd = video(&route, &catalog, "hd", 720, Some(2_000_000));
	let mut sd = video(&route, &catalog, "sd", 360, Some(500_000));
	let estimate = moq_net::bandwidth::Producer::new();
	estimate.set(Some(Rate::from_mbps(10))).unwrap();
	let mut player = play(&origin, granted(&estimate));
	let mut frames = player.frames();
	let (send, mut shown) = tokio::sync::mpsc::unbounded_channel();
	let presenter = tokio::spawn(async move {
		while let Some(frame) = frames.next().await {
			let index = frame.timestamp.as_micros().unwrap() / FRAME_DURATION.as_micros();
			send.send((u64::try_from(index).unwrap(), frame.size().height)).unwrap();
		}
	});

	let start = Instant::now();
	for index in 0..=SHOWN {
		kio::clock::sleep_until(start.saturating_add(FRAME_DURATION * index as u32)).await;
		hd.write(picture(index)).unwrap();
		if index < RESTART {
			sd.write(picture(index)).unwrap();
		}
	}
	let mut seen = Vec::new();
	while seen.last() != Some(&(SHOWN, 720)) {
		seen.push(shown.recv().await.unwrap());
	}

	// The low rendition answers the switch with its last pictures before the stop.
	estimate.set(Some(Rate::from_kbps(400))).unwrap();
	until(&mut player, playing("sd")).await;
	sd.discontinuity().unwrap();
	let last = SHOWN + 10;
	for index in RESTART..=last {
		sd.write(picture(index).with_keyframe(index == RESTART)).unwrap();
		if index >= SHOWN {
			kio::clock::sleep(FRAME_DURATION).await;
		}
	}
	while seen.last() != Some(&(last, 360)) {
		seen.push(shown.recv().await.unwrap());
	}
	assert!(seen.is_sorted_by(|a, b| a.0 < b.0), "stepped back: {seen:?}");
	assert!(seen.contains(&(SHOWN + 1, 360)), "skipped ahead: {seen:?}");
	presenter.abort();
}

/// A fixed delay skips the estimator's 2 s reach, sizing audio's staleness budget to
/// `delay + stretch`.
#[test]
fn a_fixed_delay_sets_the_staleness_budget() {
	let mut config = pulled();
	assert_eq!(config.fixed_delay(), None);
	assert_eq!(config.max_delay(), Duration::from_secs(2));
	config.delay = Delay::Fixed(Duration::from_millis(500));
	assert_eq!(config.fixed_delay(), Some(Duration::from_millis(500)));
	for (stretch, expected) in [(0, 500), (200, 700), (5000, 5500)] {
		config.stretch = Duration::from_millis(stretch);
		assert_eq!(config.max_delay(), Duration::from_millis(expected), "{stretch}");
	}
	config.delay = Delay::Auto {
		min: None,
		max: Some(Duration::from_millis(500)),
	};
	config.lookahead = Duration::from_secs(30);
	assert_eq!(config.max_delay(), Duration::from_secs(30) + Duration::from_millis(500));
	config.delay = Delay::Auto {
		min: Some(Duration::from_secs(5)),
		max: None,
	};
	config.lookahead = Duration::ZERO;
	assert_eq!(config.max_delay(), Duration::from_secs(5) + config.stretch);
}

/// A config no player can play with is refused before anything opens.
#[test]
fn an_unplayable_config_is_refused() {
	let origin = moq_tokio::origin::spawn();
	let start = |config: Config| Player::new(origin.consume(), moq_net::Path::new("room").unwrap(), config);
	let late = Config {
		delay: Delay::Fixed(moq_mux::container::DELAY_MAX + Duration::from_millis(1)),
		..pulled()
	};
	assert!(matches!(start(late), Err(Error::Config(_))));
	for delay in [
		Delay::Auto {
			min: Some(Duration::from_millis(500)),
			max: Some(Duration::from_millis(100)),
		},
		Delay::Auto {
			min: Some(moq_mux::container::DELAY_MAX + Duration::from_millis(1)),
			max: None,
		},
	] {
		assert!(matches!(start(Config { delay, ..pulled() }), Err(Error::Config(_))));
	}
	let blind = Config {
		select: moq_mux::select::Broadcast::default(),
		..pulled()
	};
	assert!(matches!(start(blind), Err(Error::Config(_))));
	// The pulled mix glides no further than its bus can.
	let gliding = Config {
		stretch: moq_audio::bus::MAX_STRETCH + Duration::from_millis(1),
		..pulled()
	};
	assert!(matches!(start(gliding.clone()), Err(Error::Config(_))));
	// Without audio nothing glides, and nothing is mixed to pull.
	let silent = Config {
		select: moq_mux::select::Broadcast::default().video(Default::default()),
		..gliding
	};
	assert!(start(silent).unwrap().0.pcm().is_none());
}

#[cfg(test)]
mod shaped;

/// Eight seconds arrive in 1.5 seconds, then the network goes quiet for two seconds.
#[tokio::test(start_paused = true)]
async fn lookahead_plays_through_a_blackout() {
	let origin = moq_tokio::origin::spawn();
	let (route, catalog) = publish(&origin);
	let mut speech = audio(&route, &catalog);
	let mut settings = config(Duration::ZERO);
	settings.delay = Delay::Auto { min: None, max: None };
	settings.lookahead = Duration::from_secs(30);
	let player = play(&origin, settings);
	let mut pcm = player.pcm().unwrap();
	let writer = tokio::spawn(async move {
		let start = Instant::now();
		for index in 0..400 {
			kio::clock::sleep_until(start.saturating_add(Duration::from_micros(3750 * index))).await;
			speech.write(packet(index)).unwrap();
		}
		kio::clock::sleep_until(start.saturating_add(Duration::from_millis(3500))).await;
		speech.write(packet(400)).unwrap();
		speech
	});
	let mut count = 0;
	while count < 401 * PACKET && Instant::now() < pcm.start().saturating_add(Duration::from_secs(9)) {
		let block = pcm.read().await.unwrap();
		for &value in block.data.iter() {
			if count == 0 && value == 0.0 {
				continue;
			}
			if count == 401 * PACKET {
				break;
			}
			assert_eq!(value, sample(count / PACKET), "sample {count}");
			count += 1;
		}
	}
	writer.await.unwrap();
	assert_eq!(count, 401 * PACKET);
}

/// Pull PCM until `end`, returning every packet that sounded, in order.
async fn listen(pcm: &mut audio::Pcm, end: Instant) -> Vec<u64> {
	let mut heard = Vec::new();
	while Instant::now() < end {
		let Some(block) = pcm.read().await else { break };
		for &value in block.data.iter().filter(|value| **value != 0.0) {
			let index = (value * 1024.0).round() as u64 - 1;
			if heard.last() != Some(&index) {
				heard.push(index);
			}
		}
	}
	heard
}

/// Whether `subscription` asks for media further behind the live edge, group `edge`, than any
/// playout delay in these tests needs, headroom included.
fn reaches_back(subscription: &moq_net::track::Subscription, edge: u64) -> bool {
	(subscription.ranges.iter()).any(|range| match range.start {
		moq_net::track::Start::Live { max: Some(max), .. } => max >= REACH,
		moq_net::track::Start::Time(start) => u128::from(edge.saturating_sub(start)) >= REACH.as_micros(),
		_ => true,
	})
}

/// Write the first second of an eight second burst, join it, then write the rest, and return
/// every packet that sounded, in order, with the subscription it joined on.
async fn join_burst(delay: Delay, lookahead: Duration) -> (Vec<u64>, moq_net::track::Subscription) {
	let origin = moq_tokio::origin::spawn();
	let (route, catalog) = publish(&origin);
	let mut speech = audio(&route, &catalog);
	for index in 0..50 {
		speech.write(packet(index)).unwrap();
	}
	let mut settings = config(Duration::ZERO);
	settings.delay = delay;
	settings.lookahead = lookahead;
	let mut player = play(&origin, settings);
	let mut pcm = player.pcm().unwrap();
	until(&mut player, |player| player.stats().audio.is_some()).await;
	let joined = speech.subscription().expect("subscribed");
	for index in 50..400 {
		speech.write(packet(index)).unwrap();
	}
	let _finished = speech.finish().unwrap();

	let end = pcm.start().saturating_add(Duration::from_secs(10));
	(listen(&mut pcm, end).await, joined)
}

/// A buffered player that joins a burst already arriving plays it from its opening.
#[tokio::test(start_paused = true)]
async fn lookahead_joins_a_burst_at_its_start() {
	for delay in [
		Delay::Auto { min: None, max: None },
		Delay::Fixed(Duration::from_millis(100)),
	] {
		let (heard, _) = join_burst(delay, Duration::from_secs(30)).await;
		assert_eq!(heard, (0..400).collect::<Vec<_>>(), "{delay:?}");
	}
}

/// Without lookahead a player joins at the live edge, skipping the backlog.
#[tokio::test(start_paused = true)]
async fn no_lookahead_joins_a_burst_live() {
	for delay in [
		Delay::Auto { min: None, max: None },
		Delay::Fixed(Duration::from_millis(100)),
	] {
		let (heard, joined) = join_burst(delay, Duration::ZERO).await;
		// The clock skips a backlog either way, so check that none was asked for.
		assert!(!reaches_back(&joined, 49 * 20_000), "{delay:?}: {joined:?}");
		assert!(heard.first().is_some_and(|first| *first >= 40), "{delay:?}: {heard:?}");
	}
}

/// A buffered rendition switch reaches back over media the retired rendition already played, which
/// it resumes past rather than replay.
#[tokio::test(start_paused = true)]
async fn a_lookahead_switch_replays_nothing() {
	// Longer than any playout delay could reach back ([`moq_mux::container::DELAY_MAX`]).
	const SWITCH: u64 = 550;
	const END: u64 = 700;
	let origin = moq_tokio::origin::spawn();
	let (route, mut catalog) = publish(&origin);
	let track = route
		.broadcast()
		.create_track("other", hang::container::track_info(hang::catalog::PRIORITY.audio))
		.unwrap();
	let other = catalog
		.audio(
			track,
			Wire::legacy(Kind::Audio),
			AudioConfig::new(AudioCodec::Pcm, SAMPLE_RATE, 1),
		)
		.unwrap();
	let mut tracks = vec![("audio", audio(&route, &catalog)), ("other", other)];
	let mut settings = config(Duration::from_millis(100));
	settings.lookahead = Duration::from_secs(30);
	let player = play(&origin, settings);
	let mut pcm = player.pcm().unwrap();
	let writer = tokio::spawn(async move {
		let start = Instant::now();
		let current = || player.stats().audio.unwrap().rendition;
		let mut retired = None;
		for index in 0..END {
			kio::clock::sleep_until(start.saturating_add(PACKET_DURATION * index as u32)).await;
			for (_, track) in &mut tracks {
				track.write(packet(index)).unwrap();
			}
			if index == SWITCH {
				let name = current();
				catalog
					.mutate(
						|catalog| {
							catalog.audio.renditions.remove(&name);
						},
						None,
					)
					.unwrap();
				let at = tracks.iter().position(|(track, _)| *track == name).unwrap();
				retired = Some((name, tracks.remove(at).1.finish().unwrap()));
			}
		}
		let (name, finished) = retired.unwrap();
		assert_ne!(name, current(), "never switched");
		// Held until the last packets sound.
		(player, tracks, catalog, finished)
	});
	let end = pcm.start().saturating_add(PACKET_DURATION * (END as u32 + 50));
	let heard = listen(&mut pcm, end).await;
	let _held = writer.await.unwrap();
	assert_eq!(heard, (0..END).collect::<Vec<_>>());
}

/// Letting go of a pause or a mute joins at the live edge, rather than ask again for the lookahead
/// that already played. In process a replay is silent, since the clock times the backlog by when it
/// was cached, so this reads the subscriptions.
#[tokio::test(start_paused = true)]
async fn lookahead_resumes_at_the_live_edge() {
	for (control, pauses_video) in [
		(Player::set_paused as fn(&Player, bool), true),
		(Player::set_muted, false),
	] {
		let origin = moq_tokio::origin::spawn();
		let (route, catalog) = publish(&origin);
		let mut pictures = video(&route, &catalog, "video", 360, None);
		let mut speech = audio(&route, &catalog);
		pictures.write(picture(0)).unwrap();
		speech.write(packet(0)).unwrap();
		let mut settings = config(Duration::from_millis(100));
		settings.lookahead = Duration::from_secs(30);
		let mut player = play(&origin, settings);
		until(&mut player, halves(true, true)).await;
		assert!(reaches_back(&pictures.subscription().unwrap(), 0));
		assert!(reaches_back(&speech.subscription().unwrap(), 0));

		control(&player, true);
		until(&mut player, halves(!pauses_video, false)).await;
		// The subscription goes once its reader does.
		kio::clock::sleep(Duration::from_secs(1)).await;
		control(&player, false);
		until(&mut player, halves(true, true)).await;
		assert!(!reaches_back(&speech.subscription().unwrap(), 0));
		if pauses_video {
			assert!(!reaches_back(&pictures.subscription().unwrap(), 0));
		}
	}
}

/// A buffered player joining a burst of both shows its pictures from the opening, in sync with
/// the audio.
#[tokio::test(start_paused = true)]
async fn lookahead_joins_both_halves_at_the_start() {
	const PICTURES: u64 = 100;
	for delay in [
		Delay::Auto { min: None, max: None },
		Delay::Fixed(Duration::from_millis(100)),
	] {
		let origin = moq_tokio::origin::spawn();
		let (route, catalog) = publish(&origin);
		let mut rendition = video(&route, &catalog, "video", 360, None);
		let mut speech = audio(&route, &catalog);
		for index in 0..PICTURES {
			rendition.write(picture(index)).unwrap();
			speech.write(packet(index * 2)).unwrap();
			speech.write(packet(index * 2 + 1)).unwrap();
		}
		let mut settings = config(Duration::ZERO);
		settings.delay = delay;
		settings.lookahead = Duration::from_secs(30);
		let player = play(&origin, settings);
		let mut frames = player.frames();
		let mut pcm = player.pcm().unwrap();
		let start = pcm.start();
		let presenter = tokio::spawn(async move {
			let mut shown = Vec::new();
			while let Ok(Some(frame)) = kio::clock::timeout(Duration::from_secs(5), frames.next()).await {
				let media = Duration::try_from(frame.timestamp).unwrap();
				shown.push((media, Instant::now().saturating_duration_since(start)));
			}
			shown
		});
		let mut opening = None;
		while opening.is_none() {
			let block = pcm.read().await.unwrap();
			opening = (block.data.iter().position(|value| *value != 0.0)).map(|offset| {
				assert_eq!(block.data[offset], sample(0), "{delay:?}");
				Duration::from_secs_f64((block.position + offset as u64) as f64 / SAMPLE_RATE as f64)
			});
		}
		let heard = listen(&mut pcm, start.saturating_add(Duration::from_secs(6))).await;
		assert_eq!(heard.last(), Some(&(PICTURES * 2 - 1)), "{delay:?}");
		let shown = presenter.await.unwrap();
		assert_eq!(shown.len() as u64, PICTURES, "{delay:?}");
		for (media, at) in &shown[1..] {
			let sounded = opening.unwrap() + *media;
			assert!(
				at.abs_diff(sounded) <= Duration::from_millis(20),
				"{delay:?}: {media:?} shown at {at:?}, heard at {sounded:?}"
			);
		}
	}
}

/// List a video rendition whose track nothing serves, so subscribing to it fails.
fn missing(catalog: &mut catalog::Producer, name: &str, height: u32) {
	let mut config = VideoConfig::new(VideoCodec::VP8);
	config.container = hang::catalog::Container::Legacy;
	config.coded_width = Some(height * 16 / 9);
	config.coded_height = Some(height);
	catalog
		.mutate(
			|catalog| {
				catalog.video.renditions.insert(name.to_string(), config);
			},
			None,
		)
		.unwrap();
}

/// Keep the tracks independent of the catalog so dropping one publishes no new snapshot.
fn independent_audio(
	route: &moq_net::origin::Route,
	catalog: &mut catalog::Producer,
	name: &str,
	preference: i32,
) -> moq_mux::container::Producer<Wire> {
	let info = hang::container::track_info(hang::catalog::PRIORITY.audio);
	let track = route.broadcast().create_track(name, info).unwrap();
	let mut config = AudioConfig::new(AudioCodec::Pcm, SAMPLE_RATE, 1);
	config.container = hang::catalog::Container::Legacy;
	config.preference = preference;
	config.bitrate = Some(PCM_BITRATE);
	catalog.mutate(|c| c.audio.insert(name, config).unwrap(), None).unwrap();
	let mut producer = moq_mux::container::Producer::new(track, Wire::legacy(Kind::Audio));
	producer.write(packet(0)).unwrap();
	producer
}

fn independent_video(
	route: &moq_net::origin::Route,
	catalog: &mut catalog::Producer,
	name: &str,
) -> moq_mux::container::Producer<Wire> {
	let info = hang::container::track_info(hang::catalog::PRIORITY.video);
	let track = route.broadcast().create_track(name, info).unwrap();
	let mut config = VideoConfig::new(VideoCodec::VP8);
	config.container = hang::catalog::Container::Legacy;
	config.bitrate = Some(500_000);
	catalog.mutate(|c| c.video.insert(name, config).unwrap(), None).unwrap();
	let mut producer = moq_mux::container::Producer::new(track, Wire::legacy(Kind::Video));
	producer.write(picture(0)).unwrap();
	producer
}

fn offline(player: &Player) -> String {
	assert_eq!(player.status(), Status::Offline);
	assert!(!player.broadcast_finished());
	assert!(player.catalog().is_none());
	player.failure().expect("why playback stopped")
}

/// The only track failing takes the player offline. Another publisher clears the failure
/// once it plays, not as soon as it comes online.
#[tokio::test(start_paused = true)]
async fn a_failure_lasts_until_another_publisher_plays() {
	let origin = moq_tokio::origin::spawn();
	let mut player = play(&origin, config(Duration::from_millis(100)));
	let (route, mut catalog) = publish(&origin);
	let mut rendition = video(&route, &catalog, "video", 360, None);
	rendition.write(picture(0)).unwrap();
	until(&mut player, |player| player.stats().video.is_some()).await;
	assert_eq!(player.failure(), None);

	drop(rendition);
	until(&mut player, |player| player.status() == Status::Offline).await;
	let failure = offline(&player);
	assert!(failure.contains("video `video`"), "{failure}");
	catalog.finish().unwrap();
	until(&mut player, Player::broadcast_finished).await;
	assert_eq!(player.status(), Status::Offline);
	assert_eq!(
		player.failure(),
		Some(failure),
		"finishing cannot repair a cut-short track"
	);
	drop((route, catalog));

	let (route, catalog) = publish(&origin);
	let mut rendition = video(&route, &catalog, "video", 360, None);
	until(&mut player, |player| player.catalog().is_some()).await;
	assert!(!player.broadcast_finished(), "a new identity has its own end");
	assert!(player.failure().is_some(), "nothing played yet");
	rendition.write(picture(0)).unwrap();
	until(&mut player, |player| player.failure().is_none()).await;
	assert!(player.stats().video.is_some());
	drop((route, catalog));
}

/// A translation fails while the original is available. Only the next snapshot can switch
/// listeners back to the original, even when that snapshot arrives before the failure.
#[tokio::test(start_paused = true)]
async fn cut_short_audio_keeps_video_playing_and_reads_the_replacement_once() {
	for snapshot_first in [false, true] {
		let origin = moq_tokio::origin::spawn();
		let (route, mut catalog) = publish(&origin);
		let mut pictures = independent_video(&route, &mut catalog, "video");
		let primary = independent_audio(&route, &mut catalog, "primary", 0);
		let secondary = independent_audio(&route, &mut catalog, "secondary", 1);
		let estimate = moq_net::bandwidth::Producer::new();
		estimate.set(Some(Rate::from_mbps(10))).unwrap();
		let mut settings = config(Duration::from_millis(100));
		settings.viewers = Some(Viewers::new(estimate.weak()));
		let mut player = play(&origin, settings);
		let mut frames = player.frames();
		until(&mut player, halves(true, true)).await;
		let online = player.status();
		assert!(matches!(online, Status::Online(_)));
		assert_eq!(player.stats().audio.unwrap().rendition, "secondary");
		let grant = player.stats().grant;
		assert_eq!(grant, Some(Rate::from_bps(625_000 + PCM_BITRATE)));
		if snapshot_first {
			catalog
				.mutate(
					|c| {
						c.audio.remove("secondary");
					},
					None,
				)
				.unwrap();
			until(&mut player, |p| {
				p.catalog()
					.is_some_and(|c| !c.audio.renditions.contains_key("secondary"))
			})
			.await;
			assert_eq!(player.stats().audio.unwrap().rendition, "secondary");
		}
		drop(secondary);
		if !snapshot_first {
			until(&mut player, |p| p.failure().is_some()).await;
			assert!(player.failure().unwrap().contains("audio `secondary`"));
			assert_eq!(player.status(), online);
			assert!(halves(true, false)(&player));
			assert_eq!(player.stats().grant, Some(Rate::from_kbps(625)));
			pictures.write(picture(1)).unwrap();
			while frames.next().await.unwrap().timestamp < picture(1).timestamp {}
			assert!(primary.subscription().is_none(), "no immediate fallback");
			assert!(halves(true, false)(&player));
			catalog
				.mutate(
					|c| {
						c.audio.renditions.get_mut("secondary").unwrap().enabled = false;
						c.audio.renditions.get_mut("primary").unwrap().enabled = true;
					},
					None,
				)
				.unwrap();
		}
		until(&mut player, |p| {
			p.stats().audio.is_some_and(|a| a.rendition == "primary")
		})
		.await;
		assert_eq!(player.status(), online);
		assert_eq!(player.failure(), None);
		assert!(playing("video")(&player));
		assert_eq!(player.stats().grant, grant);
		pictures.write(picture(2)).unwrap();
		while frames.next().await.unwrap().timestamp < picture(2).timestamp {}
	}
}

#[tokio::test(start_paused = true)]
async fn pausing_after_an_audio_failure_keeps_the_video_online() {
	let origin = moq_tokio::origin::spawn();
	let (route, mut catalog) = publish(&origin);
	let mut pictures = independent_video(&route, &mut catalog, "video");
	let speech = independent_audio(&route, &mut catalog, "audio", 0);
	let mut player = play(&origin, config(Duration::from_millis(100)));
	until(&mut player, halves(true, true)).await;
	let online = player.status();
	drop(speech);
	until(&mut player, halves(true, false)).await;
	let failure = player.failure().unwrap();
	player.set_paused(true);
	until(&mut player, halves(false, false)).await;
	assert!(matches!(player.status(), Status::Online(_)));
	assert!(player.catalog().is_some());
	player.set_paused(false);
	pictures.write(picture(GOP)).unwrap();
	until(&mut player, halves(true, false)).await;
	assert_eq!(player.status(), online);
	assert_eq!(player.failure(), Some(failure));
}

#[tokio::test(start_paused = true)]
async fn a_muted_viewer_still_sees_the_broadcast_finish() {
	let origin = moq_tokio::origin::spawn();
	let (route, mut catalog) = publish(&origin);
	let pictures = independent_video(&route, &mut catalog, "video");
	let speech = independent_audio(&route, &mut catalog, "audio", 0);
	let mut player = play(&origin, config(Duration::from_millis(100)));
	player.set_muted(true);
	until(&mut player, halves(true, false)).await;
	let _finished = (pictures.finish().unwrap(), speech.finish().unwrap());
	catalog.finish().unwrap();
	until(&mut player, Player::broadcast_finished).await;
	assert_eq!(player.status(), Status::Offline);
	assert_eq!(player.failure(), None);
}

#[tokio::test(start_paused = true)]
async fn a_catalog_disconnect_cannot_mask_the_track_that_failed() {
	let origin = moq_tokio::origin::spawn();
	let (route, mut catalog) = publish(&origin);
	let pictures = independent_video(&route, &mut catalog, "video");
	let (mut player, mut driver) = start(&origin, config(Duration::from_millis(100)));
	tokio::select! {
		() = kio::wait(|waiter| driver.poll_run(waiter)) => panic!("the driver stopped"),
		() = async {
			until(&mut player, playing("video")).await;
			drop(pictures);
			until(&mut player, |p| p.status() == Status::Offline).await;
		} => {}
	}
	let failure = offline(&player);
	assert!(failure.contains("video `video`"));
	// Drive the disconnect in place. Neither another failure nor another offline event is due.
	let revision = player.shared.state.read().revision;
	drop((route, catalog));
	assert!(driver.poll_run(&kio::Waiter::noop()).is_pending());
	assert_eq!(offline(&player), failure);
	assert_eq!(player.shared.state.read().revision, revision);
}

#[tokio::test(start_paused = true)]
async fn a_failed_video_reopen_still_follows_a_new_publisher() {
	let origin = moq_tokio::origin::spawn();
	let (route, mut catalog) = publish(&origin);
	let pictures = independent_video(&route, &mut catalog, "video");
	let mut player = play(&origin, config(Duration::from_millis(100)));
	until(&mut player, playing("video")).await;
	let online = player.status();
	drop(pictures);
	until(&mut player, |p| p.status() == Status::Offline).await;
	missing(&mut catalog, "video-2", 360);
	until(&mut player, |p| {
		p.failure().is_some_and(|f| f.contains("video `video-2`"))
	})
	.await;
	let failure = offline(&player);
	drop((route, catalog));
	let (next, mut catalog) = publish(&origin);
	until(&mut player, |p| matches!(p.status(), Status::Online(_))).await;
	assert_ne!(player.status(), online);
	assert_eq!(
		player.failure(),
		Some(failure),
		"a catalog disconnect hid the last failure"
	);
	let _pictures = independent_video(&next, &mut catalog, "video");
	until(&mut player, playing("video")).await;
	assert_eq!(player.failure(), None);
}

#[tokio::test(start_paused = true)]
async fn unmuting_recovers_an_offline_broadcast_without_clearing_the_other_failure() {
	let origin = moq_tokio::origin::spawn();
	let (route, mut catalog) = publish(&origin);
	let pictures = independent_video(&route, &mut catalog, "video");
	let mut player = play(&origin, config(Duration::from_millis(100)));
	player.set_muted(true);
	until(&mut player, playing("video")).await;
	let online = player.status();
	drop(pictures);
	until(&mut player, |p| p.status() == Status::Offline).await;
	let _speech = independent_audio(&route, &mut catalog, "audio", 0);
	missing(&mut catalog, "video-2", 360);
	until(&mut player, |p| p.failure().is_some_and(|f| f.contains("video-2"))).await;
	let failure = offline(&player);
	player.set_muted(false);
	until(&mut player, halves(false, true)).await;
	assert_eq!(player.status(), online);
	assert!(player.catalog().unwrap().audio.renditions.contains_key("audio"));
	assert_eq!(player.failure(), Some(failure));
}

#[tokio::test(start_paused = true)]
async fn both_halves_cut_short_recover_independently_or_finish_with_both_failures() {
	for recover in [false, true] {
		let origin = moq_tokio::origin::spawn();
		let (route, mut catalog) = publish(&origin);
		let pictures = independent_video(&route, &mut catalog, "video");
		let speech = independent_audio(&route, &mut catalog, "audio", 0);
		let mut player = play(&origin, config(Duration::from_millis(100)));
		until(&mut player, halves(true, true)).await;
		let online = player.status();
		drop(speech);
		until(&mut player, halves(true, false)).await;
		let audio_failure = player.failure().unwrap();
		drop(pictures);
		until(&mut player, |p| p.status() == Status::Offline).await;
		let both = offline(&player);
		assert!(
			both.contains("video `video`") && both.contains("audio `audio`"),
			"{both}"
		);
		if recover {
			let _pictures = independent_video(&route, &mut catalog, "new-video");
			until(&mut player, playing("new-video")).await;
			assert_eq!(player.status(), online);
			assert!(player.catalog().unwrap().video.renditions.contains_key("new-video"));
			assert_eq!(player.failure(), Some(audio_failure));
			let _speech = independent_audio(&route, &mut catalog, "new-audio", 0);
			until(&mut player, halves(true, true)).await;
			assert_eq!(player.failure(), None);
		} else {
			catalog.finish().unwrap();
			until(&mut player, Player::broadcast_finished).await;
			assert_eq!(player.status(), Status::Offline);
			assert_eq!(player.failure(), Some(both));
		}
	}
}

/// Record attempts as well as successes: retrying a broken track can leave stats unchanged.
#[derive(Clone, Default)]
struct VideoAttempts(Arc<Mutex<Vec<VideoCodec>>>);

impl Decoders for VideoAttempts {
	type Decoder = Passthrough;

	async fn open(&self, config: &VideoConfig, decode: &moq_video::decode::Config) -> anyhow::Result<Passthrough> {
		self.0.lock().unwrap().push(config.codec.clone());
		if let VideoCodec::Unknown(codec) = &config.codec {
			anyhow::bail!("unsupported codec {codec}");
		}
		Fakes.open(config, decode).await
	}
}

impl VideoAttempts {
	fn play(&self, origin: &moq_net::origin::Producer) -> Player {
		let (player, driver) = Player::start(
			origin.consume(),
			moq_net::Path::new("room").unwrap(),
			config(Duration::from_millis(100)),
			self.clone(),
		)
		.unwrap();
		tokio::spawn(driver.run());
		player
	}
}

#[tokio::test(start_paused = true)]
async fn cut_short_video_leaves_audio_playing_and_skips_the_failed_track_until_replaced() {
	let origin = moq_tokio::origin::spawn();
	let (route, mut catalog) = publish(&origin);
	let pictures = independent_video(&route, &mut catalog, "video");
	let mut speech = independent_audio(&route, &mut catalog, "audio", 0);
	let attempts = VideoAttempts::default();
	let mut player = attempts.play(&origin);
	let mut pcm = player.pcm().unwrap();
	until(&mut player, halves(true, true)).await;
	let online = player.status();
	drop(pictures);
	until(&mut player, halves(false, true)).await;
	let failure = player.failure().unwrap();
	assert!(failure.contains("video `video`"), "{failure}");
	for index in 1..=3 {
		let label = format!("update {index}");
		catalog
			.mutate(
				|c| c.video.renditions.get_mut("video").unwrap().label = Some(label.clone()),
				None,
			)
			.unwrap();
		until(&mut player, |p| {
			p.catalog()
				.is_some_and(|c| c.video.renditions["video"].label.as_ref() == Some(&label))
		})
		.await;
		assert_eq!(player.status(), online);
		assert_eq!(player.failure().as_ref(), Some(&failure));
		assert!(halves(false, true)(&player));
		// Pace live PCM by its sample clock so the mix has room for each packet.
		kio::clock::sleep_until(pcm.start().saturating_add(PACKET_DURATION * index as u32)).await;
		speech.write(packet(index)).unwrap();
	}
	assert_eq!(*attempts.0.lock().unwrap(), [VideoCodec::VP8]);
	let end = pcm.start().saturating_add(player.clock().delay() + PACKET_DURATION * 4);
	assert_eq!(listen(&mut pcm, end).await, [0, 1, 2, 3]);

	let _replacement = independent_video(&route, &mut catalog, "video-2");
	until(&mut player, playing("video-2")).await;
	assert!(halves(true, true)(&player));
	assert_eq!(player.failure(), None);
	assert_eq!(player.status(), online);
}

/// An unsupported replacement is silent while audio plays, whether audio ends before
/// or after the refusal. The player must still follow the same catalog while offline.
#[tokio::test(start_paused = true)]
async fn a_skipped_replacement_is_reported_when_both_halves_are_idle() {
	for with_audio in [false, true] {
		let origin = moq_tokio::origin::spawn();
		let (route, mut catalog) = publish(&origin);
		let pictures = independent_video(&route, &mut catalog, "video");
		let speech = with_audio.then(|| independent_audio(&route, &mut catalog, "audio", 0));
		let attempts = VideoAttempts::default();
		let mut player = attempts.play(&origin);
		until(&mut player, halves(true, with_audio)).await;
		let online = player.status();
		let _finished = pictures.finish().unwrap();
		until(&mut player, halves(false, with_audio)).await;
		assert_eq!(player.failure(), None);
		catalog
			.mutate(
				|c| {
					c.video.remove("video");
					let config = VideoConfig::new(VideoCodec::Unknown("nothing".into()));
					c.video.insert("unsupported", config).unwrap();
				},
				None,
			)
			.unwrap();
		let _finished_audio = if let Some(speech) = speech {
			until(&mut player, |_| attempts.0.lock().unwrap().len() == 2).await;
			assert_eq!(player.status(), online);
			assert_eq!(player.failure(), None);
			Some(speech.finish().unwrap())
		} else {
			None
		};
		until(&mut player, |p| p.status() == Status::Offline).await;
		let reason = offline(&player);
		assert!(
			reason.contains("video `unsupported`: unsupported codec nothing"),
			"{reason}"
		);
		let _replacement = independent_video(&route, &mut catalog, "replacement");
		until(&mut player, playing("replacement")).await;
		assert_eq!(player.status(), online);
		assert_eq!(player.failure(), None);
		assert!(player.catalog().unwrap().video.renditions.contains_key("replacement"));
	}
}

/// A better sibling was pending in the original snapshot. It can still win, but a
/// lower rung cannot take over just because the current track failed.
#[tokio::test(start_paused = true)]
async fn a_pending_broadcast_recovers_the_same_identity_catalog_and_grant() {
	let origin = moq_tokio::origin::spawn();
	let (route, mut catalog) = publish(&origin);
	let low = independent_video(&route, &mut catalog, "low");
	let lower = independent_video(&route, &mut catalog, "lower");
	let _ignored = independent_audio(&route, &mut catalog, "ignored", 0);
	let sibling = origin.route("other", moq_net::origin::RouteOptions::hidden()).unwrap();
	let mut other = catalog::Producer::new(&mut sibling.broadcast().clone(), Default::default()).unwrap();
	let _high = independent_video(&sibling, &mut other, "high");
	let mut high = other.snapshot().video.renditions["high"].clone();
	high.broadcast = Some(moq_net::path::Relative::new("./other").unwrap());
	high.preference = 1;
	catalog
		.mutate(
			|c| {
				c.video.renditions.get_mut("lower").unwrap().preference = -1;
				c.video.insert("high", high).unwrap();
			},
			None,
		)
		.unwrap();
	let estimate = moq_net::bandwidth::Producer::new();
	estimate.set(Some(Rate::from_mbps(10))).unwrap();
	let mut player = play(&origin, granted(&estimate));
	until(&mut player, playing("low")).await;
	let online = player.status();
	let generation = player.shared.state.read().identity_generation;
	let published = player.catalog().unwrap();
	assert!(published.audio.renditions.contains_key("ignored"));
	assert_eq!(player.stats().grant, Some(Rate::from_kbps(625)));
	drop(low);
	until(&mut player, |p| p.status() == Status::Offline).await;
	assert!(offline(&player).contains("video `low`"));
	assert!(!estimate.demand().wanted(), "idle siblings reserved bandwidth");
	assert!(lower.subscription().is_none());

	sibling.announce().unwrap();
	until(&mut player, playing("high")).await;
	assert_eq!(player.status(), online);
	assert_eq!(player.shared.state.read().identity_generation, generation);
	assert_eq!(player.catalog().as_ref(), Some(&published));
	assert_eq!(player.stats().grant, Some(Rate::from_kbps(625)));
	assert_eq!(player.failure(), None);
}

#[tokio::test(start_paused = true)]
async fn dropping_an_already_replaced_rendition_cannot_fail_its_successor() {
	let origin = moq_tokio::origin::spawn();
	let (route, mut catalog) = publish(&origin);
	let mut hd = video(&route, &catalog, "hd", 720, Some(2_000_000));
	let mut sd = video(&route, &catalog, "sd", 360, Some(500_000));
	hd.write(picture(0)).unwrap();
	sd.write(picture(0)).unwrap();
	let estimate = moq_net::bandwidth::Producer::new();
	estimate.set(Some(Rate::from_mbps(10))).unwrap();
	let mut player = play(&origin, granted(&estimate));
	until(&mut player, playing("hd")).await;
	let online = player.status();
	estimate.set(Some(Rate::from_kbps(400))).unwrap();
	until(&mut player, playing("sd")).await;
	drop(hd);
	catalog
		.mutate(
			|c| {
				c.video.remove("hd");
			},
			None,
		)
		.unwrap();
	until(&mut player, |p| {
		p.catalog().is_some_and(|c| !c.video.renditions.contains_key("hd"))
	})
	.await;
	assert!(playing("sd")(&player));
	assert_eq!(player.status(), online);
	assert_eq!(player.failure(), None);
}

/// A half whose only rendition failed before its first frame is a failure while the other
/// plays on, and once it finishes.
#[tokio::test(start_paused = true)]
async fn a_half_that_never_opens_is_a_failure() {
	let origin = moq_tokio::origin::spawn();
	let mut player = play(&origin, config(Duration::from_millis(100)));
	let (route, mut catalog) = publish(&origin);
	missing(&mut catalog, "video", 360);
	let mut speech = audio(&route, &catalog);
	speech.write(packet(0)).unwrap();
	until(&mut player, |player| player.failure().is_some()).await;
	assert!(player.failure().unwrap().contains("video `video`"));
	assert!(matches!(player.status(), Status::Online(_)));

	let _finished = speech.finish().unwrap();
	catalog.finish().unwrap();
	until(&mut player, |player| player.status() == Status::Offline).await;
	assert!(player.failure().is_some());
}

/// Falling back past a rendition that failed is no failure, nor is a codec nothing decodes or a
/// container nothing reads.
#[tokio::test(start_paused = true)]
async fn a_fallback_or_an_unplayable_rendition_is_no_failure() {
	let origin = moq_tokio::origin::spawn();
	let mut player = play(&origin, config(Duration::from_millis(100)));
	let (route, mut catalog) = publish(&origin);
	missing(&mut catalog, "high", 1080);
	let mut low = video(&route, &catalog, "low", 360, None);
	catalog
		.mutate(
			|catalog| {
				let config = AudioConfig::new(AudioCodec::Unknown("nothing".into()), SAMPLE_RATE, 1);
				catalog.audio.renditions.insert("codec".to_string(), config);
				let mut config = AudioConfig::new(AudioCodec::Opus, SAMPLE_RATE, 1);
				config.container = hang::catalog::Container::Cmaf {
					init: b"garbage".as_slice().into(),
				};
				catalog.audio.renditions.insert("container".to_string(), config);
			},
			None,
		)
		.unwrap();
	low.write(picture(0)).unwrap();
	until(&mut player, |player| player.stats().video.is_some()).await;
	// Reconsidering audio on a metadata update still isn't a lost audio track.
	catalog
		.mutate(
			|c| c.audio.renditions.get_mut("codec").unwrap().label = Some("updated".into()),
			None,
		)
		.unwrap();
	until(&mut player, |p| {
		p.catalog().is_some_and(|c| c.audio.renditions["codec"].label.is_some())
	})
	.await;
	assert_eq!(player.failure(), None);

	let _finished = low.finish().unwrap();
	catalog.finish().unwrap();
	until(&mut player, Player::broadcast_finished).await;
	assert_eq!(player.status(), Status::Offline);
	assert_eq!(player.failure(), None);
}

/// What the catalog does around a rendition that plays to its end.
#[derive(Clone, Copy)]
enum Ladder {
	/// Lists it throughout, beside the other.
	Kept,
	/// Drops it before it ends, leaving the other to play on.
	Replaced,
	/// Drops it, and then the other too.
	Retracted,
}

/// Play one video rendition to its end, with another listed that fails to open once the half
/// picks again, and return the failure reported. `speech` plays audio throughout.
async fn after_a_finish(ladder: Ladder, speech: bool) -> Option<String> {
	let origin = moq_tokio::origin::spawn();
	let mut player = play(&origin, config(Duration::from_millis(100)));
	let (route, mut catalog) = publish(&origin);
	let speech = speech.then(|| audio(&route, &catalog)).map(|mut speech| {
		speech.write(packet(0)).unwrap();
		speech
	});
	let mut rendition = video(&route, &catalog, "video", 1080, None);
	rendition.write(picture(0)).unwrap();
	until(&mut player, |player| {
		player.stats().video.is_some() && player.stats().audio.is_some() == speech.is_some()
	})
	.await;

	let retract = |catalog: &mut catalog::Producer, name: &str| {
		catalog
			.mutate(
				|catalog| {
					catalog.video.renditions.remove(name);
				},
				None,
			)
			.unwrap();
	};
	missing(&mut catalog, "other", 360);
	if !matches!(ladder, Ladder::Kept) {
		retract(&mut catalog, "video");
	}
	kio::clock::sleep(Duration::from_secs(1)).await;
	let _finished = rendition.finish().unwrap();
	kio::clock::sleep(Duration::from_secs(1)).await;
	if matches!(ladder, Ladder::Retracted) {
		retract(&mut catalog, "other");
		kio::clock::sleep(Duration::from_secs(1)).await;
	}
	let _finished_speech = speech.map(|speech| speech.finish().unwrap());
	catalog.finish().unwrap();
	until(&mut player, |player| !matches!(player.status(), Status::Online(_))).await;
	assert_eq!(player.status(), Status::Offline);
	player.failure()
}

/// A rendition that played to its end leaves nothing for the rest of its ladder to lose, unless
/// the catalog replaced it.
#[tokio::test(start_paused = true)]
async fn only_a_replacement_failing_after_a_finish_is_a_failure() {
	for speech in [false, true] {
		assert_eq!(after_a_finish(Ladder::Kept, speech).await, None);
		assert!(after_a_finish(Ladder::Replaced, speech).await.is_some());
		assert_eq!(after_a_finish(Ladder::Retracted, speech).await, None);
	}
}

/// A rendition moved to a track that fails, then back onto the one it still plays, lost nothing.
#[tokio::test(start_paused = true)]
async fn a_failed_move_taken_back_is_no_failure() {
	let origin = moq_tokio::origin::spawn();
	let mut player = play(&origin, config(Duration::from_millis(100)));
	let (route, mut catalog) = publish(&origin);
	let mut rendition = video(&route, &catalog, "video", 360, None);
	rendition.write(picture(0)).unwrap();
	until(&mut player, |player| player.stats().video.is_some()).await;
	for track in [Some("nowhere"), None] {
		catalog
			.mutate(
				|catalog| {
					catalog.video.renditions.get_mut("video").unwrap().track = track.map(Into::into);
				},
				None,
			)
			.unwrap();
		kio::clock::sleep(Duration::from_secs(1)).await;
	}
	assert_eq!(player.failure(), None);

	let _finished = rendition.finish().unwrap();
	catalog.finish().unwrap();
	until(&mut player, |player| player.status() == Status::Offline).await;
	assert_eq!(player.failure(), None);
}

/// How far each packet of a clean link sounds behind its arrival, by position on the mix, and
/// the longest a block took to be read past where its first sample sounds. Packets carry 20 ms
/// each and arrive `every`.
async fn clean_link(config: Config, count: u64, every: Duration) -> (Vec<(u64, Duration)>, Duration) {
	let origin = moq_tokio::origin::spawn();
	let (route, catalog) = publish(&origin);
	let mut speech = audio(&route, &catalog);
	let player = play(&origin, config);
	let mut pcm = player.pcm().expect("pulled PCM");
	// Long enough to subscribe, on a mocked clock.
	kio::clock::sleep(Duration::from_millis(100)).await;
	let first = Instant::now();
	let writer = tokio::spawn(async move {
		for index in 0..count {
			kio::clock::sleep_until(first.saturating_add(every * index as u32)).await;
			speech.write(packet(index)).unwrap();
		}
		speech
	});

	let mut heard = Vec::new();
	let mut read = Duration::ZERO;
	let mut last = None;
	let length = (every.max(PACKET_DURATION) * count as u32).saturating_add(Duration::from_millis(500));
	let end = first.saturating_add(length);
	while Instant::now() < end {
		let block = pcm.read().await.unwrap();
		let sounds = |offset: usize| {
			let position = (block.position + offset as u64) * 1_000_000 / u64::from(SAMPLE_RATE);
			pcm.start().saturating_add(Duration::from_micros(position))
		};
		// Blocks mixed while subscribing were left queued.
		if sounds(0) >= first {
			read = read.max(Instant::now().saturating_duration_since(sounds(0)));
		}
		for (offset, &value) in block.data.iter().enumerate().filter(|(_, value)| **value != 0.0) {
			let index = (value * 1024.0).round() as u64 - 1;
			if last != Some(index) {
				last = Some(index);
				let arrived = first.saturating_add(every * index as u32);
				heard.push((index, sounds(offset).saturating_duration_since(arrived)));
			}
		}
	}
	writer.await.unwrap();
	(heard, read)
}

/// How long a mix block is, which is all a pulled read adds to where its audio sounds.
const BLOCK: Duration = Duration::from_millis(10);

/// `Delay::Auto { min: None, max: None }` over a clean link adds the estimator's target and nothing else: its 40 ms cold
/// start, then the 20 ms bucket it settles on, each plus one packet.
#[tokio::test(start_paused = true)]
async fn auto_adds_only_the_measured_target() {
	let mut settings = config(Duration::ZERO);
	settings.delay = Delay::Auto { min: None, max: None };
	let (heard, read) = clean_link(settings, 500, PACKET_DURATION).await;
	assert_eq!(heard[0], (0, Duration::from_millis(60)));
	assert!(heard.len() >= 495, "{} packets", heard.len());
	for &(index, behind) in &heard[heard.len() / 2..] {
		assert_eq!(behind, Duration::from_millis(40), "packet {index}");
	}
	assert!(read <= BLOCK, "read {read:?} late");
}

/// An automatic minimum keeps a clean stream buffered at least that far behind its arrivals.
#[tokio::test(start_paused = true)]
async fn auto_minimum_holds_a_clean_link() {
	let mut settings = config(Duration::ZERO);
	settings.delay = Delay::Auto {
		min: Some(Duration::from_millis(100)),
		max: None,
	};
	let (heard, _) = clean_link(settings, 120, PACKET_DURATION).await;
	assert!(heard.len() >= 100, "{} packets", heard.len());
	for &(index, behind) in &heard[heard.len() / 2..] {
		assert!(
			behind >= Duration::from_millis(100),
			"packet {index} was only {behind:?} behind"
		);
	}
}

/// An automatic maximum keeps a clean stream from growing beyond its configured schedule.
#[tokio::test(start_paused = true)]
async fn auto_maximum_caps_a_clean_link() {
	let max = Duration::from_millis(50);
	let mut settings = config(Duration::ZERO);
	settings.delay = Delay::Auto {
		min: None,
		max: Some(max),
	};
	let (heard, _) = clean_link(settings, 120, PACKET_DURATION).await;
	assert!(heard.len() >= 100, "{} packets", heard.len());
	for &(index, behind) in &heard[heard.len() / 2..] {
		assert!(behind <= max + PACKET_DURATION, "packet {index} was {behind:?} behind");
	}
}

/// A reply synthesized six times faster than real time starts at the cold-start target, since no
/// interval has measured the path when it does.
#[tokio::test(start_paused = true)]
async fn a_buffered_burst_starts_at_the_cold_start_target() {
	let mut settings = config(Duration::ZERO);
	settings.delay = Delay::Auto { min: None, max: None };
	settings.lookahead = Duration::from_secs(30);
	let (heard, read) = clean_link(settings, 400, PACKET_DURATION / 6).await;
	assert_eq!(heard[0], (0, Duration::from_millis(60)));
	let packets: Vec<u64> = heard.iter().map(|&(index, _)| index).collect();
	assert_eq!(packets, (0..400).collect::<Vec<_>>());
	assert!(read <= BLOCK, "read {read:?} late");
}

/// Pulled PCM holds a fixed delay below the speaker's floor exactly.
#[tokio::test(start_paused = true)]
async fn a_short_fixed_delay_is_not_floored() {
	let delay = Duration::from_millis(20);
	let (heard, read) = clean_link(config(delay), 50, PACKET_DURATION).await;
	let expected: Vec<_> = (0..50).map(|index| (index, delay)).collect();
	assert_eq!(heard, expected);
	assert!(read <= BLOCK, "read {read:?} late");
}
