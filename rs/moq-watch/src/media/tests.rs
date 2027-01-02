use bytes::Bytes;
use hang::catalog::{AudioCodec, AudioConfig};
use moq_audio::playout::Sink as _;
use moq_mux::catalog::hang::Wire;

use super::*;
// The ambient clock, which follows tokio's paused clock when a test drives the
// playout clock itself.
use kio::clock::Instant;

use crate::fake::{Buffered, Passthrough, Recorder, behind, legacy, present, stamps, video, video_track};

const SAMPLE_RATE: u32 = 48_000;
/// Samples per packet.
const PACKET: u64 = 960;
const PACKET_DURATION: Duration = Duration::from_millis(20);

/// Audio that stalls and lands late in one burst never holds video. With no stretch the burst ages
/// out, the gap exceeding the sink's capacity to fill it, so audio resumes on a fresh sink. An
/// explicit longer budget lets the burst continue on the original one.
#[tokio::test(start_paused = true)]
async fn stalled_audio_never_holds_video() {
	for (extra, sinks) in [(Duration::ZERO, 2), (Duration::from_secs(2), 1)] {
		let start = Instant::now();
		let delay = Duration::from_millis(200);
		let mut av = Av::start(delay, delay + extra, delay, Passthrough::default()).await;
		let (mut audio, mut video) = (av.audio.take().unwrap(), av.video.take().unwrap());
		let shown = present(&av.media, 1_400, |at| {
			if at % 20 != 0 || at >= 1_200 {
				return;
			}
			let index = at / 20;
			video.write(picture(at, index == 0)).unwrap();
			// Audio stops after 200 ms; its backlog lands in one late burst at 800 ms.
			match index {
				0..10 => audio.write(packet(index, 0.25)).unwrap(),
				10..40 => {}
				40 => (10..=40).for_each(|late| audio.write(packet(late, 0.5)).unwrap()),
				_ => audio.write(packet(index, 0.5)).unwrap(),
			}
		})
		.await;
		let _finished = (audio.finish().unwrap(), video.finish().unwrap());
		av.video_task.await.unwrap();
		av.audio_task.abort();
		assert!(
			played(&av.recorder, 0.5).0 > Duration::ZERO,
			"{extra:?}: audio never resumed"
		);
		assert!(shown.len() > 50, "{extra:?}: video stalled: {} pictures", shown.len());
		for (timestamp, at) in shown {
			let due = start.saturating_add(delay + Duration::from_millis(timestamp));
			assert!(
				together(at, due),
				"{extra:?}: picture {timestamp} shown at {at:?}, due {due:?}"
			);
		}
		assert_eq!(av.recorder.latencies().len(), sinks, "{extra:?}");
	}
}

/// A quick stop and resume of either half, or both, keeps audio and reordered video together: the
/// old media plays out, and the new lands on one clock, which follows the speaker when the two hold
/// different delays.
#[tokio::test(start_paused = true)]
async fn quick_resumes_keep_audio_and_reordered_video_together() {
	for (audio_end, video_end, latency) in [
		(true, true, 200),
		(true, false, 200),
		(false, true, 200),
		(true, true, 80),
	] {
		let label = format!("audio {audio_end}, video {video_end}, speaker {latency} ms");
		let playback_start = Instant::now();
		let delay = Duration::from_millis(200);
		let mut av = Av::start(delay, delay, Duration::from_millis(latency), Buffered::new(2)).await;
		for index in 0..6 {
			let (audio, video) = (av.audio.as_mut().unwrap(), av.video.as_mut().unwrap());
			let resumed = index == 3;
			if resumed && audio_end {
				audio.discontinuity().unwrap();
			}
			if resumed && video_end {
				video.discontinuity().unwrap();
			}
			let mut pcm = packet(index, if index < 3 { 0.25 } else { 0.5 });
			pcm.keyframe = index % 3 == 0;
			audio.write(pcm).unwrap();
			let keyframe = index == 0 || resumed && video_end;
			video.write(picture(index * 20, keyframe)).unwrap();
			// Timestamps run on through the end, so the replacement arrives live.
			kio::clock::sleep(PACKET_DURATION).await;
		}
		// Whichever half resumed ends there, and the other runs on.
		let (mut audio, mut video) = (av.audio.take(), av.video.take());
		let mut audio_finished = audio.take_if(|_| audio_end).map(|audio| audio.finish().unwrap());
		let mut video_finished = video.take_if(|_| video_end).map(|video| video.finish().unwrap());
		let shown = present(&av.media, 800, |at| {
			if at % 20 == 0 {
				let index = 6 + at / 20;
				if let Some(audio) = &mut audio {
					audio.write(packet(index, 0.5)).unwrap();
				}
				if let Some(video) = &mut video {
					video.write(picture(index * 20, false)).unwrap();
				}
			}
		})
		.await;
		audio_finished = audio_finished.or_else(|| audio.map(|audio| audio.finish().unwrap()));
		video_finished = video_finished.or_else(|| video.map(|video| video.finish().unwrap()));
		av.audio_task.await.unwrap();
		av.video_task.await.unwrap();
		drop((audio_finished, video_finished));
		if video_end {
			assert_eq!(shown.len(), 6, "{label}: both decoder tails must be shown");
		}
		assert_eq!(stamps(&shown[..3]), [0, 20, 40], "{label}");
		let (_, old_end, old) = span(&av.recorder, 0.25);
		let (new_start, _, new) = span(&av.recorder, 0.5);
		assert_eq!(old, PACKET_DURATION * 3, "{label}");
		if audio_end {
			assert_eq!(new, PACKET_DURATION * 3, "{label}");
		}
		assert!(old_end <= new_start, "{label}");
		let (picture, sample) = if audio_end && video_end {
			(shown[3].1, new_start)
		} else if audio_end {
			let timestamp = new_start.duration_since(playback_start.saturating_add(delay));
			let (from, at) = (shown.iter())
				.map(|&(from, at)| (Duration::from_millis(from), at))
				.find(|(from, _)| (*from..*from + PACKET_DURATION).contains(&timestamp))
				.expect("continuous video reaches resumed audio");
			(at.saturating_add(timestamp - from), new_start)
		} else {
			let (timestamp, at) = shown[3];
			let sounding: Vec<_> = (av.recorder.played().into_iter())
				.filter(|part| part.sample == 0.5)
				.collect();
			let offset = Duration::from_millis(timestamp % 20);
			(at, sounding[timestamp as usize / 20 - 3].from.saturating_add(offset))
		};
		assert!(
			together(picture, sample),
			"{label}: new A/V clocks diverged: picture={picture:?} sample={sample:?}"
		);
	}
}

/// A replacement encoder's only group lands later than the age budget allows. No later keyframe
/// follows for the player to skip to, so it catches up through the group and shows its tail.
#[tokio::test(start_paused = true)]
async fn a_replacement_gop_past_the_budget_plays_its_tail() {
	let delay = Duration::from_millis(200);
	let media = Media::test(&moq_tokio::origin::spawn(), delay, Recorder::default());
	let broadcast = moq_net::broadcast::Info::new().produce();
	// The network keeps every group; only the player's age budget evicts.
	let kind = moq_mux::container::Kind::Video;
	let (track, reader) = video_track(&broadcast, kind, behind(Duration::from_secs(10))).await;
	let mut producer = Some(moq_mux::container::Producer::new(track, legacy(kind)));
	let mut _finished = None;
	let task = tokio::spawn(video(&media, delay).run(reader, Passthrough::default()));
	let shown = present(&media, 6_000, |at| match at {
		0 | 20 | 40 | 5_020 | 5_040 => producer.as_mut().unwrap().write(picture(at, at == 0)).unwrap(),
		// A burst longer than the age budget, behind this replacement's only keyframe, then a
		// replacement of its own.
		1_000 | 5_000 => {
			let producer = producer.as_mut().unwrap();
			producer.discontinuity().unwrap();
			for index in 0..if at == 1_000 { 15 } else { 1 } {
				producer.write(picture(at + index * 20, index == 0)).unwrap();
			}
		}
		5_060 => _finished = producer.take().map(|producer| producer.finish().unwrap()),
		_ => {}
	})
	.await;
	task.await.unwrap().unwrap();
	let shown = stamps(&shown);
	assert_eq!(shown[..3], [0, 20, 40], "{shown:?}");
	assert!(shown.contains(&1_280), "the late group's tail was cut: {shown:?}");
	assert!(
		shown.ends_with(&[5_000, 5_020, 5_040]),
		"the next replacement plays: {shown:?}"
	);
}

/// Audio and video of one broadcast playing on one clock, outside the catalog.
struct Av {
	media: Media<Recorder>,
	recorder: Recorder,
	audio: Option<moq_mux::container::Producer<Wire>>,
	video: Option<moq_mux::container::Producer<Wire>>,
	audio_task: tokio::task::JoinHandle<()>,
	video_task: tokio::task::JoinHandle<()>,
	_broadcast: moq_net::broadcast::Producer,
}

impl Av {
	/// Play both `delay` behind live, audio keeping media up to `audio_max` old through a speaker
	/// holding `latency`.
	async fn start(delay: Duration, audio_max: Duration, latency: Duration, decoder: impl Decoder + 'static) -> Self {
		use moq_mux::container::Kind;
		let recorder = Recorder::default();
		let media = Media::test(&moq_tokio::origin::spawn(), delay, recorder.clone());
		let broadcast = moq_net::broadcast::Info::new().produce();
		let audio = broadcast
			.create_track("audio", hang::container::track_info(hang::catalog::PRIORITY.audio))
			.unwrap();
		let (track, reader) = video_track(&broadcast, Kind::Video, behind(delay)).await;
		let mut options = moq_audio::decode::Options::new();
		options.delay = moq_audio::decode::Delay {
			min: Some(delay),
			max: Some(audio_max),
		};
		options.estimate = false;
		options.output.format = moq_audio::Format::F32;
		let config = AudioConfig::new(AudioCodec::Pcm, SAMPLE_RATE, 1);
		let consumer = moq_audio::decode::Consumer::new(&broadcast.consume(), &config, "audio", options)
			.await
			.unwrap();
		let playback = AudioPlayback {
			report: None,
			delay: kio::Producer::new(None).consume(),
			video: media.video.clone(),
			speaker: recorder.clone(),
			presentation: media.presentation.clone(),
			playhead: Default::default(),
			latency,
			output: recorder.clone(),
			stretch: Duration::ZERO,
			start: None,
			resume: None,
		};
		let audio_task = tokio::spawn(async move {
			let played = playback.open(consumer).unwrap().run().await.unwrap();
			played.sink.finish().await;
		});
		let playing = video(&media, delay).run(reader, decoder);
		Self {
			audio: Some(moq_mux::container::Producer::new(audio, legacy(Kind::Audio))),
			video: Some(moq_mux::container::Producer::new(track, legacy(Kind::Video))),
			audio_task,
			video_task: tokio::spawn(async move {
				playing.await.unwrap();
			}),
			media,
			recorder,
			_broadcast: broadcast,
		}
	}
}

/// A 20 ms picture at `millis`.
fn picture(millis: u64, keyframe: bool) -> moq_mux::container::Frame {
	moq_mux::container::Frame::new(
		moq_net::Timestamp::from_millis(millis).unwrap(),
		Bytes::from_static(b"picture"),
	)
	.with_keyframe(keyframe)
	.with_duration(moq_net::Timestamp::from_millis(20).unwrap())
}

/// Whether two instants are one, give or take the millisecond the clock steps by.
fn together(a: Instant, b: Instant) -> bool {
	a.max(b).duration_since(a.min(b)) <= Duration::from_millis(1)
}

/// When `sample` started and stopped sounding, and how long it sounded for between.
fn span(recorder: &Recorder, sample: f32) -> (Instant, Instant, Duration) {
	let played = recorder.played();
	let parts = played.iter().filter(|part| part.sample == sample);
	(
		parts.clone().map(|part| part.from).min().unwrap(),
		parts.clone().map(|part| part.to).max().unwrap(),
		parts.map(|part| part.to - part.from).sum(),
	)
}

/// A route at `room` with an empty catalog.
fn room(origin: &moq_net::origin::Producer) -> (moq_net::origin::Route, catalog::Producer) {
	let route = origin.route("room", moq_net::origin::RouteOptions::default()).unwrap();
	let catalog = catalog::Producer::new(&mut route.broadcast().clone(), Default::default()).unwrap();
	(route, catalog)
}

/// Follow `room` on `origin`, `delay` behind live, recording what plays.
fn play(origin: &moq_net::origin::Producer, delay: u64) -> (Recorder, tokio::task::JoinHandle<()>) {
	let recorder = Recorder::default();
	let media = Media::test(origin, Duration::from_millis(delay), recorder.clone());
	(recorder, tokio::spawn(media.follow()))
}

/// A mono PCM rendition, published and named in the catalog until dropped.
fn rendition(
	broadcast: &moq_net::broadcast::Producer,
	catalog: &catalog::Producer,
	name: &str,
) -> moq_mux::container::Producer<Wire, AudioConfig> {
	let track = broadcast
		.create_track(name, hang::container::track_info(hang::catalog::PRIORITY.audio))
		.unwrap();
	catalog
		.audio(
			track,
			legacy(moq_mux::container::Kind::Audio),
			AudioConfig::new(AudioCodec::Pcm, SAMPLE_RATE, 1),
		)
		.unwrap()
}

/// The `index`th packet of the broadcast, every sample set to `sample` so the
/// recorder can tell which rendition played it.
fn packet(index: u64, sample: f32) -> moq_mux::container::Frame {
	let payload: Vec<u8> = std::iter::repeat_n(sample.to_le_bytes(), PACKET as usize)
		.flatten()
		.collect();
	moq_mux::container::Frame::new(
		moq_net::Timestamp::from_scale(index * PACKET, SAMPLE_RATE as u64).unwrap(),
		Bytes::from(payload),
	)
	.with_keyframe(true)
}

#[tokio::test(start_paused = true)]
async fn disabling_a_live_high_rendition_plays_the_lower_one() {
	let origin = moq_tokio::origin::spawn();
	let (broadcast, mut catalog) = room(&origin);
	let mut high = rendition(broadcast.broadcast(), &catalog, "high");
	let (recorder, player) = play(&origin, 50);
	write(&mut high, 0..10, 0.25).await;
	let mut low = rendition(broadcast.broadcast(), &catalog, "low");
	catalog
		.mutate(
			|catalog| {
				let high = catalog.audio.renditions.get_mut("high").unwrap();
				high.bitrate = Some(u64::from(SAMPLE_RATE) * 32);
				high.enabled = false;
				// An unknown bitrate ranks below a known one without falsifying PCM metadata.
				catalog.audio.renditions.get_mut("low").unwrap().bitrate = None;
			},
			None,
		)
		.unwrap();
	for index in 10..40 {
		high.write(packet(index, 0.25)).unwrap();
		low.write(packet(index, 0.5)).unwrap();
		kio::clock::sleep(PACKET_DURATION).await;
	}
	let _finished = low.finish().unwrap();
	catalog.finish().unwrap();
	// The high rendition remains open: only the disabled catalog can stop it.
	settle(player, &recorder).await;
	assert!(played(&recorder, 0.25).0 > Duration::ZERO);
	assert!(
		played(&recorder, 0.5).0 > Duration::ZERO,
		"the live disabled track prevented fallback"
	);
}

/// A video rendition on a broadcast nothing announces opens beside the rest of playback,
/// rather than holding everything up while it waits.
#[tokio::test(start_paused = true)]
async fn an_unannounced_video_rendition_holds_nothing_up() {
	let origin = moq_tokio::origin::spawn();
	let (broadcast, mut catalog) = room(&origin);
	catalog
		.mutate(
			|catalog| {
				let mut config = hang::catalog::VideoConfig::new(hang::catalog::VideoCodec::VP8);
				config.broadcast = Some(moq_net::path::Relative::new("./portrait").unwrap());
				catalog.video.renditions.insert("tall".to_string(), config);
			},
			None,
		)
		.unwrap();
	let mut audio = rendition(broadcast.broadcast(), &catalog, "audio");
	let (recorder, player) = play(&origin, 50);
	write(&mut audio, 0..40, 0.25).await;
	settle(player, &recorder).await;
	assert!(
		played(&recorder, 0.25).0 > Duration::ZERO,
		"the unannounced video rendition held audio up"
	);
}

/// A better-ranked rendition on a sibling broadcast nothing announces yet holds back no
/// fallback the catalog's own broadcast can play now, and wins once its broadcast lands.
#[tokio::test(start_paused = true)]
async fn a_pending_sibling_rendition_plays_the_fallback_until_it_lands() {
	const LOW: f32 = 0.25;
	const HIGH: f32 = 0.5;
	let origin = moq_tokio::origin::spawn();
	let (broadcast, mut catalog) = room(&origin);
	let mut low = rendition(broadcast.broadcast(), &catalog, "low");
	// Published at the sibling only later, but named in the catalog from the start.
	let sibling = origin.route("other", moq_net::origin::RouteOptions::hidden()).unwrap();
	let sibling_catalog = catalog::Producer::new(&mut sibling.broadcast().clone(), Default::default()).unwrap();
	let mut high = rendition(sibling.broadcast(), &sibling_catalog, "high");
	let mut config = sibling_catalog.snapshot().audio.renditions["high"].clone();
	config.broadcast = Some(moq_net::path::Relative::new("./other").unwrap());
	config.bitrate = Some(u64::from(SAMPLE_RATE) * 32);
	catalog
		.mutate(
			|catalog| {
				catalog.audio.renditions.insert("high".to_string(), config);
			},
			None,
		)
		.unwrap();

	let (recorder, player) = play(&origin, 500);
	write(&mut low, 0..40, LOW).await;
	assert!(
		played(&recorder, LOW).0 > Duration::ZERO,
		"the pending sibling held the fallback back"
	);

	// The preferred rendition sends nothing for longer than the delay the fallback holds, so
	// retiring the fallback as its broadcast lands would go silent.
	sibling.announce().unwrap();
	for index in 40..120 {
		low.write(packet(index, LOW)).unwrap();
		if index >= 80 {
			high.write(packet(index, HIGH)).unwrap();
		}
		kio::clock::sleep(PACKET_DURATION).await;
	}
	settle(player, &recorder).await;
	assert!(
		played(&recorder, HIGH).0 > Duration::ZERO,
		"the preferred rendition never took over once its broadcast landed"
	);
	assert_eq!(
		recorder.played().last().map(|part| part.sample),
		Some(HIGH),
		"the fallback outlived the switch"
	);
	// The preferred rendition opens while the fallback plays on, which retires only once
	// the preferred one answers, so every fallback packet sent before then is heard.
	assert_eq!(
		played(&recorder, LOW).0,
		PACKET_DURATION * 81,
		"the fallback retired before its replacement was ready"
	);
}

/// An audio rendition named `name` on `broadcast`, a sibling of the catalog's when given.
fn candidate(name: &str, broadcast: Option<&str>) -> AudioCandidate {
	let mut config = AudioConfig::new(AudioCodec::Pcm, SAMPLE_RATE, 1);
	config.broadcast = broadcast.map(|broadcast| moq_net::path::Relative::new(broadcast).unwrap());
	(name.to_string(), config, Track::named(name))
}

/// A rendition on a pending broadcast holds back none ranked below it that resolves, and
/// reports itself outranking what opened. If it lands while a lower one is still opening, it
/// opens beside that attempt and wins once it opens first.
#[tokio::test(start_paused = true)]
async fn a_pending_broadcast_holds_back_no_lower_rendition() {
	let origin = moq_tokio::origin::spawn();
	let room = origin.route("room", moq_net::origin::RouteOptions::default()).unwrap();
	let source = moq_mux::Source::new(origin.consume(), room.broadcast().consume());
	let candidates = || vec![candidate("high", Some("./other")), candidate("low", None)];

	let opened = open_first(
		&source,
		"audio",
		candidates(),
		Arc::new(Mutex::new(Vec::new())),
		|_, name, _, _| async move { Ok(name) },
	)
	.await;
	assert_eq!(opened.ready.as_deref(), Some("low"));
	let outranked = opened.outranked.expect("the pending rendition outranks the fallback");

	// The fallback never answers, so only the better rendition landing ends the attempt.
	let other = origin.route("other", moq_net::origin::RouteOptions::hidden()).unwrap();
	let opening = tokio::spawn({
		let source = source.clone();
		async move {
			open_first(
				&source,
				"audio",
				candidates(),
				Arc::new(Mutex::new(Vec::new())),
				|_, name, _, _| async move {
					if name == "low" {
						std::future::pending::<()>().await;
					}
					Ok(name)
				},
			)
			.await
		}
	});
	kio::clock::sleep(Duration::from_secs(1)).await;
	assert!(!opening.is_finished(), "nothing landed yet");
	other.announce().unwrap();
	outranked.landed().await;
	let opened = kio::clock::timeout(Duration::from_secs(1), opening)
		.await
		.unwrap()
		.unwrap();
	assert_eq!(opened.ready.as_deref(), Some("high"));
	assert!(opened.outranked.is_none(), "nothing ranks above the best");
}

/// A better broadcast that lands before its track answers leaves the lower attempt opening,
/// so the lower one plays once it opens, and the better one outranks it at once.
#[tokio::test(start_paused = true)]
async fn a_landed_broadcast_still_opening_holds_back_no_lower_rendition() {
	let origin = moq_tokio::origin::spawn();
	let room = origin.route("room", moq_net::origin::RouteOptions::default()).unwrap();
	let source = moq_mux::Source::new(origin.consume(), room.broadcast().consume());
	let candidates = vec![candidate("high", Some("./other")), candidate("low", None)];

	let release = kio::Producer::new(());
	let opening = tokio::spawn({
		let source = source.clone();
		let release = release.consume();
		async move {
			open_first(
				&source,
				"audio",
				candidates,
				Arc::new(Mutex::new(Vec::new())),
				|_, name, _, _| {
					let release = release.clone();
					async move {
						match name.as_str() {
							"high" => std::future::pending::<()>().await,
							_ => release.closed().await,
						}
						Ok(name)
					}
				},
			)
			.await
		}
	});
	kio::clock::sleep(Duration::from_secs(1)).await;
	let other = origin.route("other", moq_net::origin::RouteOptions::hidden()).unwrap();
	other.announce().unwrap();
	kio::clock::sleep(Duration::from_secs(1)).await;
	assert!(!opening.is_finished(), "neither attempt opened yet");

	drop(release);
	let opened = kio::clock::timeout(Duration::from_secs(1), opening)
		.await
		.unwrap()
		.unwrap();
	assert_eq!(opened.ready.as_deref(), Some("low"), "the lower attempt was cut short");
	let outranked = opened.outranked.expect("the better rendition outranks the fallback");
	kio::clock::timeout(Duration::from_secs(1), outranked.landed())
		.await
		.expect("the better broadcast already landed");
}

/// A publisher retires an audio rendition by naming its replacement and then
/// finishing the old track. The retired sink still holds a delay of audio, and
/// the replacement's sink holds its own before its first sample sounds, so
/// played one after the other the switch costs a delay of silence (#3966).
#[tokio::test(start_paused = true)]
async fn an_audio_rendition_switch_leaves_no_gap() {
	const OLD: f32 = 0.25;
	const NEW: f32 = 0.5;

	let origin = moq_tokio::origin::spawn();
	let (broadcast, mut catalog) = room(&origin);

	let (recorder, player) = play(&origin, 500);

	// A second of the old rendition, published in real time.
	// Paced against absolute deadlines: tokio rounds each sleep up to the next
	// millisecond, which relative sleeps would accumulate into a publisher
	// falling behind the speaker.
	let mut old = rendition(broadcast.broadcast(), &catalog, "old");
	let start = Instant::now();
	let mut index = 0;
	while index < 50 {
		old.write(packet(index, OLD)).unwrap();
		index += 1;
		kio::clock::sleep_until(start.saturating_add(PACKET_DURATION * index as u32)).await;
	}

	// The replacement joins the catalog, then the old track finishes.
	let mut new = rendition(broadcast.broadcast(), &catalog, "new");
	new.write(packet(index, NEW)).unwrap();
	index += 1;
	drop(old.finish().unwrap());

	while index < 100 {
		kio::clock::sleep_until(start.saturating_add(PACKET_DURATION * index as u32)).await;
		new.write(packet(index, NEW)).unwrap();
		index += 1;
	}
	drop(new.finish().unwrap());
	catalog.finish().unwrap();

	settle(player, &recorder).await;

	let (_, old_end, old) = span(&recorder, OLD);
	let (new_start, ..) = span(&recorder, NEW);
	// Tokio rounds the replacement's pacing sleep to the next millisecond.
	// The exact sample count below rules out any truncation within that tick.
	let gap = new_start.saturating_duration_since(old_end);
	assert!(gap <= Duration::from_millis(1), "the switch went silent for {gap:?}");
	assert_eq!(old, Duration::from_secs(1));
}

/// A catalog moves the rendition to another track while the old one still
/// sends, then back. Each move plays out the retired sink's tail while the new
/// track fills, as a finished track's does, and nothing the track it left sent
/// after the move plays. A track left this way did not finish, so moving back
/// plays it again.
#[tokio::test(start_paused = true)]
async fn a_moved_audio_rendition_plays_its_new_track() {
	const OLD: f32 = 0.25;
	const LEFT: f32 = 0.125;
	const NEW: f32 = 0.5;
	const BACK: f32 = 0.75;

	let origin = moq_tokio::origin::spawn();
	let (broadcast, mut catalog) = room(&origin);
	let track = |name: &str| {
		let track = broadcast
			.broadcast()
			.create_track(name, hang::container::track_info(hang::catalog::PRIORITY.audio))
			.unwrap();
		moq_mux::container::Producer::new(track, legacy(moq_mux::container::Kind::Audio))
	};
	let (mut a, mut b) = (track("a"), track("b"));
	let point = |catalog: &mut catalog::Producer, track: &str| {
		let mut config = AudioConfig::new(AudioCodec::Pcm, SAMPLE_RATE, 1);
		config.container = hang::catalog::Container::Legacy;
		config.track = Some(track.to_string());
		catalog
			.mutate(
				|catalog| {
					catalog.audio.renditions.insert("main".to_string(), config);
				},
				None,
			)
			.unwrap();
	};
	point(&mut catalog, "a");

	let (recorder, player) = play(&origin, 500);

	// Paced against absolute deadlines, as in the switch test above. Each move
	// lands with only the new track's packet out, so the player takes it before
	// the track it left sends again.
	let start = Instant::now();
	let mut index = 0;
	while index < 150 {
		match index {
			0..50 => a.write(packet(index, OLD)).unwrap(),
			50 => {
				b.write(packet(index, NEW)).unwrap();
				point(&mut catalog, "b");
			}
			51..100 => {
				a.write(packet(index, LEFT)).unwrap();
				b.write(packet(index, NEW)).unwrap();
			}
			100 => {
				a.write(packet(index, BACK)).unwrap();
				point(&mut catalog, "a");
			}
			_ => a.write(packet(index, BACK)).unwrap(),
		}
		index += 1;
		kio::clock::sleep_until(start.saturating_add(PACKET_DURATION * index as u32)).await;
	}

	settle(player, &recorder).await;

	assert_eq!(
		played(&recorder, LEFT).0,
		Duration::ZERO,
		"the track it left kept playing"
	);
	let (_, old_end, old) = span(&recorder, OLD);
	let (new_start, new_end, new) = span(&recorder, NEW);
	let (back_start, _, back) = span(&recorder, BACK);
	assert_eq!(old, Duration::from_secs(1), "the retired tail was cut");
	assert_eq!(new, Duration::from_secs(1), "the retired tail was cut");
	assert_eq!(
		back,
		Duration::from_secs(1),
		"the track moved back to did not play in full"
	);
	// Tokio rounds the pacing sleep to the next millisecond.
	for (end, start) in [(old_end, new_start), (new_end, back_start)] {
		let gap = start.saturating_duration_since(end);
		assert!(gap <= Duration::from_millis(1), "the move went silent for {gap:?}");
	}
}

/// Declare the presentation window of the audio rendition `name`, in milliseconds.
fn declare(catalog: &mut catalog::Producer, name: &str, start: Option<u64>, end: Option<u64>) {
	catalog
		.mutate(
			|catalog| {
				let config = catalog.audio.renditions.get_mut(name).unwrap();
				config.start = start;
				config.end = end;
			},
			None,
		)
		.unwrap();
}

/// Two turns listed from the outset, silence between them. The first closes at its end though its
/// track stays open, and the second plays from its first sample.
#[tokio::test(start_paused = true)]
async fn the_next_turn_plays_after_the_silence() {
	const FIRST: f32 = 0.25;
	const SECOND: f32 = 0.5;
	let origin = moq_tokio::origin::spawn();
	let (broadcast, mut catalog) = room(&origin);
	let mut first = rendition(broadcast.broadcast(), &catalog, "first");
	declare(&mut catalog, "first", Some(0), Some(500));
	let mut second = rendition(broadcast.broadcast(), &catalog, "second");
	declare(&mut catalog, "second", Some(1_500), None);
	let (recorder, player) = play(&origin, 300);
	let start = Instant::now();
	for index in 0..100 {
		kio::clock::sleep_until(start.saturating_add(PACKET_DURATION * index as u32)).await;
		match index {
			0..25 => first.write(packet(index, FIRST)).unwrap(),
			75.. => second.write(packet(index, SECOND)).unwrap(),
			_ => {}
		}
	}
	settle(player, &recorder).await;
	assert_eq!(played(&recorder, FIRST).0, Duration::from_millis(500));
	assert_eq!(
		played(&recorder, SECOND).0,
		Duration::from_millis(500),
		"the second turn lost its opening"
	);
	let gap = span(&recorder, SECOND).0.duration_since(span(&recorder, FIRST).1);
	assert!(
		together(start.saturating_add(gap), start.saturating_add(Duration::from_secs(1))),
		"the silence between turns moved: {gap:?}"
	);
}

/// A viewer joining once a splice is scheduled hears the turn still playing, then the next.
#[tokio::test(start_paused = true)]
async fn joining_before_a_scheduled_splice_plays_the_current_turn() {
	const CURRENT: f32 = 0.25;
	const NEXT: f32 = 0.5;
	let origin = moq_tokio::origin::spawn();
	let (broadcast, mut catalog) = room(&origin);
	let mut current = rendition(broadcast.broadcast(), &catalog, "current");
	declare(&mut catalog, "current", Some(0), Some(1_000));
	let mut next = rendition(broadcast.broadcast(), &catalog, "next");
	declare(&mut catalog, "next", Some(1_000), None);
	let start = Instant::now();
	let mut playing = None;
	for index in 0..100 {
		kio::clock::sleep_until(start.saturating_add(PACKET_DURATION * index as u32)).await;
		match index {
			0..50 => current.write(packet(index, CURRENT)).unwrap(),
			_ => next.write(packet(index, NEXT)).unwrap(),
		}
		if index == 20 {
			playing = Some(play(&origin, 200));
		}
	}
	let (recorder, player) = playing.unwrap();
	settle(player, &recorder).await;
	assert!(
		played(&recorder, CURRENT).0 >= Duration::from_millis(500),
		"the join waited for the splice"
	);
	assert_eq!(played(&recorder, NEXT).0, Duration::from_secs(1));
}

/// A viewer joining after a splice, while the ended turn is still cached, plays the live one.
#[tokio::test(start_paused = true)]
async fn joining_after_a_splice_skips_the_ended_turn() {
	const ENDED: f32 = 0.25;
	const LIVE: f32 = 0.5;
	let origin = moq_tokio::origin::spawn();
	let (broadcast, mut catalog) = room(&origin);
	let mut ended = rendition(broadcast.broadcast(), &catalog, "ended");
	declare(&mut catalog, "ended", Some(0), Some(400));
	let mut live = rendition(broadcast.broadcast(), &catalog, "live");
	declare(&mut catalog, "live", Some(400), None);
	for index in 0..20 {
		ended.write(packet(index, ENDED)).unwrap();
	}
	live.write(packet(20, LIVE)).unwrap();
	let (recorder, player) = play(&origin, 200);
	let start = Instant::now();
	for index in 21..70 {
		kio::clock::sleep_until(start.saturating_add(PACKET_DURATION * (index - 20) as u32)).await;
		live.write(packet(index, LIVE)).unwrap();
	}
	settle(player, &recorder).await;
	assert_eq!(played(&recorder, ENDED).0, Duration::ZERO, "the ended turn played");
	assert_eq!(played(&recorder, LIVE).0, Duration::from_secs(1));
}

/// A barge-in ends the turn behind what the player already read of it. The snapshot tightening the
/// end is the one naming the next turn, which must still play from its own opening, whether the
/// turn it interrupts is running or already finished and draining.
#[tokio::test(start_paused = true)]
async fn a_barge_in_keeps_the_next_turns_opening() {
	const CUT: f32 = 0.25;
	const NEXT: f32 = 0.5;
	for draining in [false, true] {
		let origin = moq_tokio::origin::spawn();
		let (broadcast, mut catalog) = room(&origin);
		let mut cut = Some(rendition(broadcast.broadcast(), &catalog, "cut"));
		declare(&mut catalog, "cut", Some(0), None);
		let (recorder, player) = play(&origin, 300);
		let start = Instant::now();
		let mut finished = None;
		for index in 0..40 {
			kio::clock::sleep_until(start.saturating_add(PACKET_DURATION * index as u32)).await;
			cut.as_mut().unwrap().write(packet(index, CUT)).unwrap();
		}
		if draining {
			finished = Some(cut.take().unwrap().finish().unwrap());
		}
		kio::clock::sleep_until(start.saturating_add(PACKET_DURATION * 40)).await;
		// The turn ends 100 ms before what was written of it.
		let mut next = rendition(broadcast.broadcast(), &catalog, "next");
		catalog
			.mutate(
				|catalog| {
					// Finishing the track took its entry out of the catalog, where a retained turn keeps it.
					let next = catalog.audio.renditions.get_mut("next").unwrap();
					next.start = Some(700);
					let mut ended = next.clone();
					(ended.start, ended.end) = (Some(0), Some(700));
					catalog.audio.renditions.insert("cut".to_string(), ended);
				},
				None,
			)
			.unwrap();
		for index in 35..100 {
			kio::clock::sleep_until(start.saturating_add(PACKET_DURATION * index as u32)).await;
			next.write(packet(index, NEXT)).unwrap();
		}
		settle(player, &recorder).await;
		assert_eq!(
			played(&recorder, NEXT).0,
			PACKET_DURATION * 65,
			"draining {draining}: the next turn lost its opening"
		);
		drop((cut, finished));
	}
}

/// A rendition finishing long before its window's end leaves the window to its sibling, rather than
/// silence until the scheduled splice.
#[tokio::test(start_paused = true)]
async fn a_sibling_plays_out_a_window_its_rendition_left_early() {
	const LEFT: f32 = 0.25;
	const SIBLING: f32 = 0.5;
	let origin = moq_tokio::origin::spawn();
	let (broadcast, mut catalog) = room(&origin);
	let mut left = Some(rendition(broadcast.broadcast(), &catalog, "a"));
	let mut sibling = rendition(broadcast.broadcast(), &catalog, "b");
	let _next = rendition(broadcast.broadcast(), &catalog, "next");
	declare(&mut catalog, "a", None, Some(60_000));
	declare(&mut catalog, "b", None, Some(60_000));
	declare(&mut catalog, "next", Some(60_000), None);
	let (recorder, player) = play(&origin, 200);
	let start = Instant::now();
	let mut _finished = None;
	for index in 0..100 {
		kio::clock::sleep_until(start.saturating_add(PACKET_DURATION * index as u32)).await;
		sibling.write(packet(index, SIBLING)).unwrap();
		if index < 25 {
			left.as_mut().unwrap().write(packet(index, LEFT)).unwrap();
		} else if let Some(left) = left.take() {
			_finished = Some(left.finish().unwrap());
		}
	}
	settle(player, &recorder).await;
	assert_eq!(played(&recorder, LEFT).0, Duration::from_millis(500));
	assert!(
		played(&recorder, SIBLING).0 >= Duration::from_millis(1_400),
		"the window went silent: {:?}",
		played(&recorder, SIBLING)
	);
}

/// Add a video rendition presented over `[start, end)` milliseconds, the widest ranking first.
fn video_rendition(
	broadcast: &moq_net::broadcast::Producer,
	catalog: &catalog::Producer,
	(name, width): (&str, u32),
	(start, end): (Option<u64>, Option<u64>),
) -> moq_mux::container::Producer<Wire, hang::catalog::VideoConfig> {
	let track = broadcast
		.create_track(name, hang::container::track_info(hang::catalog::PRIORITY.video))
		.unwrap();
	let mut config = hang::catalog::VideoConfig::new(hang::catalog::VideoCodec::VP8);
	(config.coded_width, config.coded_height) = (Some(width), Some(width));
	(config.start, config.end) = (start, end);
	catalog
		.video(track, legacy(moq_mux::container::Kind::Video), config)
		.unwrap()
}

/// Run `write` each millisecond for two seconds, returning the pictures shown to a viewer joining
/// at each of `joins`.
async fn screens(origin: &moq_net::origin::Producer, joins: &[u64], mut write: impl FnMut(u64)) -> Vec<Vec<u64>> {
	let mut viewers = Vec::new();
	for at in 0..2_000 {
		if joins.contains(&at) {
			let media = Media::test(origin, Duration::from_millis(100), Recorder::default());
			let screen = (media.video.clone(), media.presentation.consume());
			viewers.push((screen, tokio::spawn(media.follow()), Vec::new()));
		}
		write(at);
		tokio::task::yield_now().await;
		for ((frames, presentation), _, shown) in &mut viewers {
			let mut frames = frames.lock();
			let due = presentation.present_video(frames.pictures.iter().map(|frame| frame.timestamp()), Instant::now());
			for index in 0..due.map_or(0, |due| due + 1) {
				let picture = frames.pictures.pop_front().unwrap();
				if Some(index) == due {
					shown.push(picture.timestamp().as_millis().unwrap() as u64);
				}
			}
			frames.wake();
		}
		tokio::time::advance(Duration::from_millis(1)).await;
	}
	viewers
		.into_iter()
		.map(|(_, player, shown)| {
			player.abort();
			shown
		})
		.collect()
}

/// Video crosses a splice at the boundary, though both tracks overrun it and the ended one stays
/// open, and a viewer joining later never opens on the ended one. The new rendition's pictures
/// land 1 ms off the old one's grid, which tells them apart.
#[tokio::test(start_paused = true)]
async fn video_crosses_a_splice_and_joins_past_it() {
	let origin = moq_tokio::origin::spawn();
	let (broadcast, catalog) = room(&origin);
	let mut old = video_rendition(broadcast.broadcast(), &catalog, ("a-old", 640), (None, Some(600)));
	let mut new = video_rendition(broadcast.broadcast(), &catalog, ("b-new", 640), (Some(600), None));
	let shown = screens(&origin, &[0, 1_000], |at| {
		if at.is_multiple_of(20) {
			if at < 800 {
				old.write(picture(at, at.is_multiple_of(200))).unwrap();
			}
			if at >= 500 {
				new.write(picture(at + 1, (at - 500).is_multiple_of(200))).unwrap();
			}
		}
	})
	.await;
	let split = shown[0]
		.iter()
		.position(|at| *at >= 600)
		.expect("video froze at the splice");
	assert_eq!(shown[0][..split], (0..30).map(|index| index * 20).collect::<Vec<_>>());
	assert!(shown[0][split] <= 641, "the splice skipped to {}", shown[0][split]);
	assert!(
		shown.iter().all(|shown| *shown.last().unwrap() > 1_800),
		"video froze: {shown:?}"
	);
	assert!(
		shown[0][split..].iter().chain(&shown[1]).all(|at| at % 20 == 1),
		"a picture past the splice came from the ended rendition: {shown:?}"
	);
}

/// A rendition whose track finishes at its window's end hands over to the next window, while one
/// finishing sooner leaves the rest to its sibling. Each rendition's pictures land on their own
/// millisecond of the grid.
#[tokio::test(start_paused = true)]
async fn finished_video_leaves_only_an_unfilled_window_to_its_sibling() {
	for (finish, step) in [(600, 20), (600, 200), (300, 20)] {
		let origin = moq_tokio::origin::spawn();
		let (broadcast, catalog) = room(&origin);
		let mut high = Some(video_rendition(
			broadcast.broadcast(),
			&catalog,
			("high", 1280),
			(None, Some(600)),
		));
		let mut low = Some(video_rendition(
			broadcast.broadcast(),
			&catalog,
			("low", 640),
			(None, Some(600)),
		));
		let mut next = video_rendition(broadcast.broadcast(), &catalog, ("next", 1280), (Some(600), None));
		let mut finished = Vec::new();
		let shown = screens(&origin, &[0], |at| {
			if at == finish {
				finished.push(high.take().unwrap().finish().unwrap());
			}
			if at == 600 {
				finished.push(low.take().unwrap().finish().unwrap());
			}
			if at.is_multiple_of(step) {
				let keyframe = at.is_multiple_of(200);
				if let Some(high) = &mut high {
					high.write(picture(at, keyframe)).unwrap();
				}
				if let Some(low) = &mut low {
					low.write(picture(at + 1, keyframe)).unwrap();
				}
				if at >= 600 {
					next.write(picture(at + 2, keyframe)).unwrap();
				}
			}
		})
		.await
		.remove(0);
		let from = |offset| shown.iter().filter(|at| *at % 20 == offset).count() as u64;
		assert_eq!(from(0), finish / step, "finish {finish} step {step}: {shown:?}");
		assert_eq!(from(1) > 0, finish < 600, "finish {finish} step {step}: {shown:?}");
		assert_eq!(
			shown.iter().find(|at| **at >= 602),
			Some(&602),
			"the next window lost its opening: {shown:?}"
		);
		assert!(from(2) >= 1_200 / step, "finish {finish} step {step}: {shown:?}");
	}
}

/// Publish an audio-only broadcast at `room` under a fresh identity, returning what keeps
/// it up and its one rendition.
fn publish(
	origin: &moq_net::origin::Producer,
) -> (
	moq_net::origin::Route,
	catalog::Producer,
	moq_mux::container::Producer<Wire, AudioConfig>,
) {
	let route = origin.route("room", moq_net::origin::RouteOptions::hidden()).unwrap();
	let catalog = catalog::Producer::new(&mut route.broadcast().clone(), Default::default()).unwrap();
	let audio = rendition(route.broadcast(), &catalog, "audio");
	route.announce().unwrap();
	(route, catalog, audio)
}

/// Answer the next request through `claim` with one `audio` rendition, under a fresh identity.
async fn answer(
	claim: &moq_net::origin::Claim,
) -> (
	moq_net::origin::Route,
	catalog::Producer,
	moq_mux::container::Producer<Wire, AudioConfig>,
) {
	let request = kio::clock::timeout(Duration::from_secs(5), claim.requested())
		.await
		.expect("the claim is asked")
		.unwrap();
	let route = request.route(moq_net::origin::RouteOptions::hidden()).unwrap();
	let mut broadcast = route.broadcast().clone();
	let catalog = catalog::Producer::new(&mut broadcast, Default::default()).unwrap();
	let audio = rendition(&broadcast, &catalog, "audio");
	route.announce().unwrap();
	(route, catalog, audio)
}

/// Write the `packets` of `sample` in real time.
async fn write(
	audio: &mut moq_mux::container::Producer<Wire, AudioConfig>,
	packets: std::ops::Range<u64>,
	sample: f32,
) {
	for index in packets {
		audio.write(packet(index, sample)).unwrap();
		kio::clock::sleep(PACKET_DURATION).await;
	}
}

/// How long `sample` played for, and through how many sinks.
fn played(recorder: &Recorder, sample: f32) -> (Duration, usize) {
	let played: Vec<_> = recorder.played().into_iter().filter(|p| p.sample == sample).collect();
	let mut sinks: Vec<_> = played.iter().map(|p| p.sink).collect();
	sinks.dedup();
	(played.iter().map(|p| p.to - p.from).sum(), sinks.len())
}

/// The player follows the path for as long as the origin lasts, so it never
/// ends on its own: give it long enough to play out what it was handed, then
/// stop it.
async fn settle(player: tokio::task::JoinHandle<()>, recorder: &Recorder) {
	kio::clock::sleep(Duration::from_secs(5)).await;
	for event in recorder.events() {
		match event {
			Event::Failed(err) => panic!("playback failed: {err}"),
			Event::Ended => panic!("the player stopped following the path"),
			Event::Wake
			| Event::VideoReport(_)
			| Event::Utterance(_)
			| Event::Played(_)
			| Event::Online(_)
			| Event::Offline { .. }
			| Event::Failure(_)
			| Event::Catalog(_)
			| Event::Rendition { .. }
			| Event::Grant(_) => {}
		}
	}
	assert!(!player.is_finished(), "the player stopped following the path");
	player.abort();
}

/// A handler refusing the path before its publisher starts, as a dynamic claim does, is
/// waited out: the publisher starting afterwards plays.
#[tokio::test(start_paused = true)]
async fn a_refused_broadcast_plays_once_published() {
	const SAMPLE: f32 = 0.25;
	let origin = moq_tokio::origin::spawn();
	let handler = origin.claim("", moq_net::origin::RouteOptions::default()).unwrap();
	let (recorder, player) = play(&origin, 50);
	let request = handler.requested().await.unwrap();
	request.reject(moq_net::Error::Stream(moq_net::StreamError::NotFound));
	// Idle until the player took the refusal and waits for a route change.
	kio::clock::sleep(Duration::from_secs(1)).await;
	assert!(!player.is_finished(), "a refusal ended the player");

	let (_broadcast, _catalog, mut audio) = publish(&origin);
	write(&mut audio, 0..10, SAMPLE).await;
	settle(player, &recorder).await;
	assert!(
		played(&recorder, SAMPLE).0 > Duration::ZERO,
		"the publisher never played"
	);
}

/// A restart that overlaps the old route still replaces it: it is a new identity, and
/// the newest announcement at the exact path wins it.
#[tokio::test(start_paused = true)]
async fn an_overlapping_republish_plays_the_new_broadcast() {
	const OLD: f32 = 0.25;
	const NEW: f32 = 0.5;
	let origin = moq_tokio::origin::spawn();

	let (_old_broadcast, _old_catalog, mut old) = publish(&origin);
	let (recorder, player) = play(&origin, 50);
	write(&mut old, 0..10, OLD).await;

	let (_new_broadcast, _new_catalog, mut new) = publish(&origin);
	write(&mut new, 0..10, NEW).await;

	settle(player, &recorder).await;
	assert_eq!(recorder.speakers(), 1, "the replacement reopened the speaker");
	assert!(
		played(&recorder, OLD).0 > Duration::ZERO,
		"the old broadcast never played"
	);
	assert_eq!(
		played(&recorder, NEW).0,
		PACKET_DURATION * 10,
		"the new broadcast did not play in full"
	);
}

/// A publisher that stops cleanly ends the path, and its restart starts it
/// afresh. The player waits through the gap and plays the restarted broadcast.
#[tokio::test(start_paused = true)]
async fn a_broadcast_that_returns_plays_again() {
	const OLD: f32 = 0.25;
	const NEW: f32 = 0.5;
	let origin = moq_tokio::origin::spawn();

	let (old_broadcast, mut old_catalog, mut old) = publish(&origin);
	let (recorder, player) = play(&origin, 50);
	write(&mut old, 0..10, OLD).await;
	let old = old.finish().unwrap();
	old_catalog.finish().unwrap();
	drop((old_broadcast, old_catalog, old));

	// Offline for longer than any timeout the player might give up on.
	kio::clock::sleep(Duration::from_secs(60)).await;
	assert!(!player.is_finished(), "the player stopped following the path");

	let (_new_broadcast, _new_catalog, mut new) = publish(&origin);
	write(&mut new, 0..10, NEW).await;

	settle(player, &recorder).await;
	assert_eq!(recorder.speakers(), 1, "the returning broadcast reopened the speaker");
	assert_eq!(
		played(&recorder, OLD).0,
		PACKET_DURATION * 10,
		"the old broadcast lost its tail"
	);
	assert_eq!(
		played(&recorder, NEW).0,
		PACKET_DURATION * 10,
		"the new broadcast did not play in full"
	);
}

/// A finished track plays to its last sample, once. A catalog update that lands while it plays has
/// the player read a newer snapshot after it ends, which still names it, and must not resubscribe
/// and replay its newest group.
#[tokio::test(start_paused = true)]
async fn a_finished_track_plays_out_once() {
	for (packets, updated) in [(1, false), (10, true)] {
		let origin = moq_tokio::origin::spawn();
		let (_broadcast, mut catalog, mut audio) = publish(&origin);
		let (recorder, player) = play(&origin, 50);
		write(&mut audio, 0..packets, 0.25).await;
		if updated {
			catalog
				.mutate(
					|catalog| {
						catalog.audio.renditions.get_mut("audio").unwrap().bitrate = Some(u64::from(SAMPLE_RATE) * 32);
					},
					None,
				)
				.unwrap();
		}
		let _finished = audio.finish().unwrap();
		if !updated {
			catalog.finish().unwrap();
		}
		settle(player, &recorder).await;
		assert_eq!(
			played(&recorder, 0.25).0,
			PACKET_DURATION * packets as u32,
			"updated {updated}"
		);
	}
}

/// A catalog can disable a rendition after its track ended but before the
/// player joins that end. The stop then lands on nothing, and the end still
/// counts as finished, so re-enabling the rendition does not replay it.
#[tokio::test]
async fn a_stop_after_the_track_ended_still_reports_it_finished() {
	let stop = kio::Producer::new(None);
	let stopped = stop.consume();
	let task = tokio::spawn(until_stopped(async { anyhow::Ok(()) }, stopped));
	while !task.is_finished() {
		tokio::task::yield_now().await;
	}
	assert!(!stop.wanted(), "the stop raced a running task");
	drop(stop);
	let left = task.await.unwrap().unwrap();
	assert!(left.is_some(), "a track that ended was reported as stopped");
}

mod reference;

/// A covering route that arrives as the exact route goes, both before the player
/// looks, is the path served again after a gap. A player with
/// nothing playing plays it.
#[tokio::test(start_paused = true)]
async fn a_covering_route_after_a_gap_plays_while_idle() {
	const OLD: f32 = 0.25;
	const NEW: f32 = 0.5;
	let origin = moq_tokio::origin::spawn();
	let (exact, mut exact_catalog, mut old) = publish(&origin);
	let (recorder, player) = play(&origin, 50);
	write(&mut old, 0..10, OLD).await;
	let old = old.finish().unwrap();
	exact_catalog.finish().unwrap();
	drop((exact_catalog, old));
	// The broadcast ends while its route stands, so the player goes idle.
	kio::clock::sleep(Duration::from_secs(60)).await;

	let pool = origin.claim("", moq_net::origin::RouteOptions::default()).unwrap();
	drop(exact);
	let (served, served_catalog, mut new) = answer(&pool).await;
	write(&mut new, 0..10, NEW).await;

	settle(player, &recorder).await;
	assert_eq!(
		played(&recorder, NEW).0,
		PACKET_DURATION * 10,
		"the idle player never played the covering route"
	);
	drop((served, served_catalog, pool));
}

/// The exact route goes while the old run still holds its delay, and a covering
/// route takes over under another identity. Playback reaches the covering route as
/// a restart.
#[tokio::test(start_paused = true)]
async fn a_handoff_to_a_covering_route_plays_on_while_draining() {
	const OLD: f32 = 0.25;
	const NEW: f32 = 0.5;
	let origin = moq_tokio::origin::spawn();
	// One identity, served by the exact route and then answered again behind a covering one.
	let (exact, exact_catalog, mut old) = publish(&origin);
	let (recorder, player) = play(&origin, 500);
	write(&mut old, 0..50, OLD).await;

	exact.withdraw();
	let pool = origin.claim("", moq_net::origin::RouteOptions::default()).unwrap();
	let (mirror, mirror_catalog, mut copy) = answer(&pool).await;
	write(&mut copy, 50..60, NEW).await;

	settle(player, &recorder).await;
	assert!(
		played(&recorder, NEW).0 > Duration::ZERO,
		"the player never reached the covering route"
	);
	drop((mirror, mirror_catalog, copy, pool, exact, exact_catalog, old));
}

/// Re-pricing the same identity is an update, which playback rides through on
/// one sink rather than starting over.
#[tokio::test(start_paused = true)]
async fn a_reprice_keeps_playing() {
	const SAMPLE: f32 = 0.25;
	let origin = moq_tokio::origin::spawn();
	let (broadcast, _catalog, mut audio) = publish(&origin);
	let (recorder, player) = play(&origin, 50);
	for index in 0..20 {
		if index == 10 {
			broadcast.set_cost(5).unwrap();
		}
		audio.write(packet(index, SAMPLE)).unwrap();
		kio::clock::sleep(PACKET_DURATION).await;
	}

	settle(player, &recorder).await;
	assert_eq!(
		played(&recorder, SAMPLE),
		(PACKET_DURATION * 20, 1),
		"the update restarted playback"
	);
}

/// An encoder fed 1024-sample blocks emits each 960-sample packet once the
/// block holding its end arrives: a little later each time, then two at once,
/// so arrivals swing by a packet. That is cadence, and a fixed delay plays
/// every sample through it.
#[tokio::test(start_paused = true)]
async fn arrivals_swinging_by_a_packet_play_every_sample() {
	const BLOCK: u64 = 1024;
	const COUNT: u64 = 100;
	let origin = moq_tokio::origin::spawn();
	let (_broadcast, _catalog, mut audio) = publish(&origin);
	let (recorder, player) = play(&origin, 50);
	let start = Instant::now();
	for index in 0..COUNT {
		let ready = ((index + 1) * PACKET).div_ceil(BLOCK) * BLOCK;
		kio::clock::sleep_until(start.saturating_add(Duration::from_secs_f64(ready as f64 / SAMPLE_RATE as f64))).await;
		audio.write(packet(index, 0.25)).unwrap();
	}
	settle(player, &recorder).await;
	assert_eq!(
		played(&recorder, 0.25).0,
		PACKET_DURATION * COUNT as u32,
		"a packet was skipped"
	);
}
