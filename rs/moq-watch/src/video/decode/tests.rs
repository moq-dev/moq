use super::*;
use crate::fake::{Buffered, Recorder, behind, legacy, present, stamps, video, video_track};
use crate::media::Media;
use moq_mux::container::{Container as _, Kind, Producer};

fn media(delay: Duration) -> Media<Recorder> {
	Media::test(&moq_tokio::origin::spawn(), delay, Recorder::default())
}

fn broadcast() -> moq_net::broadcast::Producer {
	moq_net::broadcast::Info::new().produce()
}

fn millis(ms: u64) -> moq_net::Timestamp {
	moq_net::Timestamp::from_millis(ms).unwrap()
}

fn frame(ms: u64, keyframe: bool) -> Frame {
	Frame::new(millis(ms), bytes::Bytes::from_static(b"encoded")).with_keyframe(keyframe)
}

/// A track that ended after `frames`, all still cached.
async fn track(frames: impl IntoIterator<Item = Frame>, delay: Duration) -> Track {
	let (track, reader) = video_track(&broadcast(), Kind::Data, behind(delay)).await;
	let mut producer = Producer::new(track, legacy(Kind::Data));
	for frame in frames {
		producer.write(frame).unwrap();
	}
	let _finished = producer.finish().unwrap();
	reader
}

/// Append a group of `stamps` in decode order. After a `hole`, the groups before it were lost.
fn write_group(track: &moq_net::track::Producer, stamps: &[u64], hole: bool) {
	let mut frames = stamps.iter().map(|&ms| hang::container::Frame {
		timestamp: millis(ms),
		payload: bytes::Bytes::from_static(b"encoded"),
	});
	let first = frames.next().unwrap();
	let mut buf = bytes::BytesMut::new();
	first.encode(&mut buf).unwrap();
	let first = moq_net::frame::Frame::new(first.timestamp, buf.freeze());
	let mut group = match hole {
		true => crate::fake::create_after_loss(track, first),
		false => track.append_group(first).unwrap(),
	};
	for frame in frames {
		frame.write_to(&mut group).unwrap();
	}
	group.finish().unwrap();
}

/// Audio joining cold beside video that already plays slows it, but never freezes it.
#[tokio::test(start_paused = true)]
async fn cold_audio_join_keeps_video_moving() {
	let delay = Duration::from_millis(100);
	let media = media(delay);
	let audio = media.presentation.track(Kind::Audio);
	let broadcast = broadcast();
	let (source, reader) = video_track(&broadcast, Kind::Video, behind(delay)).await;
	let mut producer = Producer::new(source, legacy(Kind::Video));
	let task = tokio::spawn(video(&media, delay).run(reader, Buffered::new(0)));
	let shown = present(&media, 4_401, |at| {
		if at % 36 == 0 {
			producer.write(frame(at, true)).unwrap();
		}
		if at == 497 {
			let output = Duration::from_millis(250);
			let delay = moq_mux::sync::Delay {
				network: delay,
				extra: output,
			};
			audio.set_estimated_delay(delay, output, Instant::now());
		}
	})
	.await;
	task.abort();
	assert!(shown[0].1 < shown.last().unwrap().1.checked_sub(Duration::from_secs(4)).unwrap());
	let longest = shown.windows(2).map(|pair| pair[1].1.duration_since(pair[0].1)).max();
	assert_eq!(longest, Some(Duration::from_millis(40)));
}

#[tokio::test(start_paused = true)]
async fn a_short_auto_target_keeps_a_burst_decodable() {
	let mut target = Target::new(Mode::Auto(Duration::ZERO), None);
	for i in 0..500 {
		let media = Duration::from_millis(i * 16);
		target.observe(Instant::ZERO.saturating_add(media), media);
	}
	let delay = target.delay();
	assert_eq!(delay, Duration::from_millis(20));
	let media = media(Duration::ZERO);
	let track = track([frame(0, true), frame(16, false), frame(33, false)], delay).await;
	let decoder = Buffered::default();
	let decoded = decoder.decoded.clone();
	video(&media, Duration::ZERO)
		.resume(None, track, decoder, kio::Lock::new(target))
		.await
		.unwrap();
	assert_eq!(decoded.lock().unwrap().len(), 3);
}

/// A burst through a codec that needs two inputs for its first picture.
pub(crate) async fn poster_burst(delay: Duration) -> (Media<Recorder>, tokio::task::JoinHandle<anyhow::Result<bool>>) {
	let media = media(delay);
	let start = Instant::now();
	let track = track([frame(0, true), frame(40, false), frame(80, false)], delay).await;
	let decoder = Buffered::default();
	let decoded = decoder.decoded.clone();
	let task = tokio::spawn(video(&media, delay).run(track, decoder));
	tokio::task::yield_now().await;
	let submitted: Vec<_> = decoded
		.lock()
		.unwrap()
		.iter()
		.map(|(at, when)| (at.as_millis().unwrap(), *when))
		.collect();
	assert_eq!(submitted, [(0, start), (40, start)]);
	(media, task)
}

/// A video rendition's catalog `delay` holds audio back with it, and a rise moves both.
#[tokio::test(start_paused = true)]
async fn a_video_encoder_delay_delays_audio_to_match() {
	let jitter = Duration::from_millis(50);
	let media = media(jitter);
	let start = Instant::now();
	let audio = media.presentation.track(Kind::Audio);
	audio.received(moq_net::Timestamp::ZERO, start);
	audio.set_delay(moq_mux::sync::Delay {
		network: jitter,
		extra: Duration::ZERO,
	});
	assert_eq!(
		media.presentation.due(moq_net::Timestamp::ZERO),
		start.checked_add(jitter)
	);

	let encoder = kio::Producer::new(Some(Duration::from_millis(200)));
	let delay = encoder.consume();
	let budget = Duration::from_secs(1);
	let broadcast = broadcast();
	let (source, reader) = video_track(&broadcast, Kind::Data, behind(budget)).await;
	let mut producer = Producer::new(source, legacy(Kind::Data));
	let settle = async || {
		for _ in 0..10 {
			tokio::task::yield_now().await;
		}
	};
	let playing = Video {
		delay,
		..video(&media, budget)
	};
	let task = tokio::spawn(playing.resume(
		None,
		reader,
		Buffered::default(),
		kio::Lock::new(Target::new(Mode::Auto(Duration::ZERO), None)),
	));
	producer.write(frame(0, true)).unwrap();
	settle().await;
	assert_eq!(
		media.presentation.due(moq_net::Timestamp::ZERO),
		start.checked_add(Duration::from_millis(240)),
		"audio plays in sync with the delayed video"
	);

	*encoder.write().ok().unwrap() = Some(Duration::from_millis(300));
	producer.write(frame(33, false)).unwrap();
	settle().await;
	let clock = media.presentation.consume();
	assert_eq!(
		clock.delay(),
		Duration::from_millis(340),
		"a rising catalog delay moves the schedule"
	);

	let _finished = producer.finish().unwrap();
	task.await.unwrap().unwrap();
	assert_eq!(clock.delay(), jitter, "released with its track");
}

/// Audio's 5 s catalog delay sets the shared schedule while video states none,
/// so video keeps every picture that schedule still waits for, well past its own
/// 2 s budget, rather than evicting them and freezing.
#[tokio::test(start_paused = true)]
async fn an_audio_encoder_delay_grows_video_retention() {
	let (min, max) = (Duration::from_millis(100), Duration::from_secs(2));
	let shared = Duration::from_secs(5);
	let media = media(min);
	let audio = media.presentation.track(Kind::Audio);
	audio.set_delay(moq_mux::sync::Delay {
		network: shared,
		extra: Duration::ZERO,
	});

	let subscription = moq_mux::container::Delay {
		min: Some(min),
		max: Some(max),
	}
	.subscription(moq_net::track::Subscription::default().with_ranges([moq_net::track::Range::ALL]));
	let broadcast = broadcast();
	let (source, reader) = video_track(&broadcast, Kind::Video, subscription).await;
	let mut producer = Producer::new(source.clone(), legacy(Kind::Video));
	let playing = Video {
		min_delay: min,
		..video(&media, max)
	};
	let task = tokio::spawn(playing.run(reader, Buffered::new(0)));

	let start = Instant::now();
	let shown = present(&media, 5_501, |at| {
		if at % 100 == 0 {
			producer.write(frame(at, true)).unwrap();
		}
	})
	.await;
	let &(picture, at) = shown
		.first()
		.expect("video froze: its pictures were evicted before they were due");
	let at = at.duration_since(start).as_millis();
	assert_eq!(picture, 0, "the first picture was kept until it was due");
	assert!((5_000..5_100).contains(&at), "played in sync with audio: {at}");
	// The live join is held where it started, then carries the grown budget.
	let ranges = source.subscription().unwrap().ranges;
	assert!(
		match ranges[0].start {
			moq_net::track::Start::Live { max: Some(budget), .. } => budget > max,
			start => start == moq_net::track::Start::Time(0),
		},
		"the subscription's budget grows with the shared delay: {ranges:?}"
	);
	let _finished = producer.finish().unwrap();
	task.await.unwrap().unwrap();
}

/// A tune-in burst is decoded into a bounded queue, reaches the live edge and flushes its tail,
/// whether a speaker trails it or the window presents nothing for its first second.
#[tokio::test(start_paused = true)]
async fn a_burst_reaches_live_and_flushes_its_tail() {
	for (speaker, stalled_window) in [(false, false), (false, true), (true, false)] {
		let label = format!("speaker {speaker}, stalled window {stalled_window}");
		let delay = Duration::from_secs(2);
		let media = media(delay);
		let start = Instant::now();
		let last = millis(1_980);
		// A speaker that anchored on the first frame's turn, and so trails the
		// burst's live edge by all of it.
		let audio = media.presentation.track(Kind::Audio);
		if speaker {
			audio.received(moq_net::Timestamp::ZERO, start);
		}
		let decoder = Buffered::default();
		let decoded = decoder.decoded.clone();
		let flushed = decoder.flushed.clone();
		let track = track((0..=60).map(|index| frame(index * 33, index == 0)), delay).await;
		let task = tokio::spawn(video(&media, delay).run(track, decoder));
		tokio::task::yield_now().await;
		// The burst is the live edge, which no speaker holds video back from.
		let last_due = start.saturating_add(delay);
		assert_eq!(media.presentation.due(last), Some(last_due), "{label}");
		// Audio's own tune-in burst lands on the same edge, so the tail keeps its
		// schedule once video's track goes.
		audio.received(last, start);
		assert_eq!(media.presentation.due(last), Some(last_due), "{label}");
		let bounded = |_| {
			assert!(
				media.video.read().pictures.len() <= MAX_FRAMES,
				"{label}: unbounded queue"
			)
		};
		bounded(0);
		if stalled_window {
			for _ in 0..1_000 {
				tokio::time::advance(Duration::from_millis(1)).await;
				tokio::task::yield_now().await;
				bounded(0);
			}
		}
		let shown = present(&media, if stalled_window { 1_011 } else { 2_011 }, bounded).await;
		task.await.unwrap().unwrap();
		assert_eq!(
			*flushed.lock().unwrap(),
			1,
			"{label}: the tail was not flushed exactly once"
		);
		let &(timestamp, at) = shown.last().expect("presented video");
		assert_eq!(timestamp, 1_980, "{label}: the decoder's tail was lost");
		assert!(
			at.max(last_due).duration_since(at.min(last_due)) <= Duration::from_millis(1),
			"{label}: the live edge showed at {at:?}, due {last_due:?}"
		);
		assert!(shown.is_sorted(), "{label}");
		assert_eq!(decoded.lock().unwrap().len(), 61, "{label}");
	}
}

/// The 61-frame tune-in burst from #3946 must reach the clock before the
/// window drains its first picture, regardless of the raw queue's capacity.
#[tokio::test(start_paused = true)]
async fn a_wide_delay_observes_the_whole_tune_in_burst() {
	let delay = Duration::from_secs(2);
	let media = media(delay);
	let landed = Instant::now();
	let track = track((0..=60).map(|index| frame(index * 33, index == 0)), delay).await;
	// Opening a decoder takes time, but the schedule is anchored to the cache arrival.
	tokio::time::advance(Duration::from_millis(10)).await;
	let task = tokio::spawn(video(&media, delay).run(track, Buffered::default()));
	tokio::task::yield_now().await;
	let presentation = media.presentation.consume();
	assert_eq!(
		presentation.due(millis(60 * 33)),
		Some(landed.saturating_add(delay)),
		"the decoder did not observe the live edge"
	);
	let deadline = landed.saturating_add(Duration::from_millis(20));
	assert_eq!(presentation.due(moq_net::Timestamp::ZERO), Some(deadline));
	assert!(
		media
			.output
			.present_at(&media, deadline.checked_sub(Duration::from_millis(1)).unwrap())
			.is_none(),
		"a picture is shown early"
	);
	let shown = media.output.present_at(&media, deadline);
	assert_eq!(
		shown.map(|at| at.as_millis().unwrap()),
		Some(0),
		"the first picture is due at its delay"
	);
	task.abort();
}

/// A real codec on its own thread queues every picture of a burst. Runs on the host clock: a
/// paused one auto-advances while the runtime waits on that thread.
#[tokio::test]
async fn a_burst_plays_through_a_real_decoder() {
	let mut config = moq_video::encode::Config::new(64, 64, moq_video::FrameRate::new(30, 1).unwrap());
	config.backend = moq_video::encode::Backend::Software;
	let mut encoder = moq_video::encode::Encoder::new(&config).unwrap();
	let mut frames = Vec::new();
	// No more pictures than the window's queue holds, so none makes room for another.
	for index in 0..MAX_FRAMES as u64 {
		let at = millis(index * 33);
		let surface = moq_video::Surface::rgba(&[128; 64 * 64 * 4], moq_video::Size::new(64, 64)).unwrap();
		encoder.encode(&moq_video::Frame::new(at, surface)).unwrap();
		while let Some(encoded) = encoder.receive().unwrap() {
			let keyframe = frames.is_empty();
			frames.push(Frame::new(encoded.timestamp, encoded.payload).with_keyframe(keyframe));
		}
	}
	let catalog = hang::catalog::VideoConfig::new(hang::catalog::H264 {
		in_band: true,
		profile: 0x42,
		constraints: 0,
		level: 30,
	});
	let mut options = moq_video::decode::Config::new();
	options.backend = moq_video::decode::Backend::Software;
	let decoder = moq_video::decode::Sink::open(&catalog, &options).await.unwrap();
	// Within the decode lead, so every picture is decoded at once rather than on a timer.
	let delay = DECODE_AHEAD;
	let media = media(delay);
	let track = track(frames, delay).await;
	video(&media, delay).run(track, decoder).await.unwrap();
	let queued = media.video.read();
	let queued: Vec<_> = queued
		.pictures
		.iter()
		.map(|p| p.timestamp().as_millis().unwrap())
		.collect();
	assert_eq!(queued, [0, 33, 66]);
}

/// Pictures the codec held back are dropped at a hole, which starts the delay over.
#[tokio::test(start_paused = true)]
async fn a_gap_discards_old_pictures_and_restarts_the_delay() {
	let delay = Duration::from_secs(2);
	let media = media(delay);
	let broadcast = broadcast();
	let (source, reader) = video_track(&broadcast, Kind::Video, behind(delay)).await;
	let mut producer = Producer::new(source.clone(), legacy(Kind::Video));
	producer.write(frame(0, true)).unwrap();
	producer.write(frame(40, false)).unwrap();
	let decoder = Buffered::default();
	let decoded = decoder.decoded.clone();
	let task = tokio::spawn(video(&media, delay).run(reader, decoder));
	tokio::task::yield_now().await;
	tokio::time::advance(delay).await;
	tokio::task::yield_now().await;
	assert_eq!(media.output.present(&media).unwrap().as_millis().unwrap(), 0);
	assert_eq!(decoded.lock().unwrap().len(), 2, "second picture held inside decoder");
	write_group(&source, &[500], true);
	let _finished = producer.finish().unwrap();
	let restarted = Instant::now();
	tokio::task::yield_now().await;
	assert_eq!(
		media.presentation.due(millis(500)),
		Some(restarted.saturating_add(delay))
	);
	assert!(media.output.present(&media).is_none());
	assert_eq!(decoded.lock().unwrap().len(), 2, "a gap must not start another poster");
	tokio::time::advance(delay + Duration::from_millis(1)).await;
	task.await.unwrap().unwrap();
	assert_eq!(
		media.video.read().pictures.len(),
		1,
		"old decoder output crossed the discontinuity"
	);
	assert_eq!(media.output.present(&media).unwrap().as_millis().unwrap(), 500);
}

/// Pictures presented before the keyframe they follow need media from before a join or a hole, so
/// those are dropped, and only those.
#[tokio::test(start_paused = true)]
async fn leading_pictures_are_trimmed_before_native_decode() {
	let delay = Duration::from_secs(1);
	let media = media(delay);
	let broadcast = broadcast();
	let (source, reader) = video_track(&broadcast, Kind::Video, behind(delay)).await;
	write_group(&source, &[100, 80, 90, 110], false);
	write_group(&source, &[200, 180, 190, 210], false);
	let decoder = Buffered::new(0);
	let decoded = decoder.decoded.clone();
	let task = tokio::spawn(video(&media, delay).run(reader, decoder));
	present(&media, 1_300, |_| ()).await;
	assert_eq!(
		decoded.lock().unwrap().len(),
		6,
		"continuous media reached the codec before the later delivery hole"
	);
	write_group(&source, &[400, 380, 390, 410], true);
	let _finished = source.finish().unwrap();
	present(&media, 1_300, |_| ()).await;
	task.await.unwrap().unwrap();
	let got: Vec<_> = (decoded.lock().unwrap().iter())
		.map(|(at, _)| at.as_millis().unwrap())
		.collect();
	assert_eq!(got, [100, 110, 200, 180, 190, 210, 400, 410]);
}

/// A declared end plays out the pictures before it, whether the publisher then goes quiet or a
/// replacement follows, which the codec is flushed for. The next segment waits for every old one.
#[tokio::test(start_paused = true)]
async fn a_declared_end_plays_every_picture_before_it() {
	for (depth, replaced) in [(0, false), (2, true)] {
		let delay = Duration::from_millis(200);
		let media = media(delay);
		let broadcast = broadcast();
		let (source, reader) = video_track(&broadcast, Kind::Video, behind(delay)).await;
		let mut producer = Producer::new(source, legacy(Kind::Video));
		// No durations: the declared end is the last picture's own timestamp.
		for ms in [0, 33, 66] {
			producer.write(frame(ms, ms == 0)).unwrap();
		}
		producer.discontinuity().unwrap();
		let mut producer = Some(producer);
		let mut _finished = None;
		if replaced {
			let mut producer = producer.take().unwrap();
			for ms in [100, 133, 166] {
				producer.write(frame(ms, ms == 100)).unwrap();
			}
			_finished = Some(producer.finish().unwrap());
		}
		let decoder = Buffered::new(depth);
		let flushed = decoder.flushed.clone();
		let task = tokio::spawn(video(&media, delay).run(reader, decoder));
		let shown = stamps(&present(&media, 1_000, |_| ()).await);
		if replaced {
			assert_eq!(shown[..3], [0, 33, 66], "{shown:?}");
			assert_eq!(shown.len(), 6, "{shown:?}");
			assert!(shown[3] > 66, "the next segment follows every old picture");
			assert_eq!([shown[4] - shown[3], shown[5] - shown[4]], [33, 33]);
			assert_eq!(
				*flushed.lock().unwrap(),
				2,
				"each encoder drains before its replacement"
			);
		} else {
			assert_eq!(shown, [0, 33, 66], "the end discarded the pictures before it");
			_finished = producer.take().map(|producer| producer.finish().unwrap());
		}
		task.await.unwrap().unwrap();
	}
}

#[tokio::test(start_paused = true)]
async fn a_presentation_window_filters_reordered_pictures() {
	let delay = Duration::from_millis(200);
	let media = media(delay);
	let track = track([0, 33, 66, 99, 132].map(|ms| frame(ms, ms == 0)), delay).await;
	let mut playing = video(&media, delay);
	playing.start = Some(Duration::from_millis(33));
	playing.control = Control::new(Some(Duration::from_millis(100)));
	let task = tokio::spawn(playing.run(track, Buffered::new(2)));
	let shown = stamps(&present(&media, 1_000, |_| ()).await);
	task.await.unwrap().unwrap();
	assert_eq!(shown, [33, 66, 99], "only pictures inside the half-open window play");
}

#[tokio::test(start_paused = true)]
async fn a_closed_track_queues_its_tail_without_waiting_for_it() {
	let delay = Duration::from_millis(200);
	let media = media(delay);
	let track = track([0, 33, 66].map(|ms| frame(ms, ms == 0)), delay).await;
	// The window never presents, so the decoded pictures stay queued.
	let task = tokio::spawn(video(&media, delay).run(track, Buffered::new(0)));
	while !task.is_finished() {
		tokio::time::advance(Duration::from_millis(1)).await;
		tokio::task::yield_now().await;
	}
	task.await.unwrap().unwrap();
	assert_eq!(media.video.read().pictures.len(), 3, "the pictures were presented");
	let last = media.presentation.due(millis(66)).unwrap();
	assert!(Instant::now() < last, "the track closed after its tail was due");
}

/// Replacements each longer than the age budget, with no later keyframe of their own to skip to,
/// give way to the one after them rather than leave the decoder waiting on media that never comes.
#[tokio::test(start_paused = true)]
async fn superseded_segments_past_the_budget_give_way() {
	const SEGMENTS: u64 = 10;
	let delay = Duration::from_millis(200);
	let media = media(delay);
	let broadcast = broadcast();
	// The network keeps every group; only the player's age budget evicts.
	let (source, reader) = video_track(&broadcast, Kind::Video, behind(Duration::from_secs(10))).await;
	let mut producer = Producer::new(source, legacy(Kind::Video));
	let task = tokio::spawn(video(&media, delay).run(reader, Buffered::new(0)));
	producer.write(frame(0, true)).unwrap();
	for segment in 0..SEGMENTS {
		producer.discontinuity().unwrap();
		for index in 0..15 {
			producer
				.write(frame(20 + segment * 300 + index * 20, index == 0))
				.unwrap();
		}
	}
	producer.discontinuity().unwrap();
	producer.write(frame(3_040, true)).unwrap();
	let _finished = producer.finish().unwrap();
	let shown = present(&media, 1_000, |_| ()).await;
	task.await.unwrap().unwrap();
	assert_eq!(stamps(&shown).last(), Some(&3_040));
}

#[tokio::test(start_paused = true)]
async fn an_idle_decoder_wakes_for_the_next_picture() {
	let delay = Duration::from_millis(200);
	let media = media(delay);
	let broadcast = broadcast();
	let (source, reader) = video_track(&broadcast, Kind::Video, behind(delay)).await;
	let mut producer = Producer::new(source, legacy(Kind::Video));
	let decoder = Buffered::new(0);
	let decoded = decoder.decoded.clone();
	let task = tokio::spawn(video(&media, delay).run(reader, decoder));
	for ms in [0, 20, 40] {
		producer.write(frame(ms, ms == 0)).unwrap();
	}
	present(&media, 500, |_| ()).await;
	assert_eq!(decoded.lock().unwrap().len(), 3);
	// The publisher sends one more picture after the decoder idled.
	producer.write(frame(60, false)).unwrap();
	present(&media, 50, |_| ()).await;
	assert_eq!(decoded.lock().unwrap().len(), 4, "the decoder missed the new picture");
	let _finished = producer.finish().unwrap();
	present(&media, 500, |_| ()).await;
	task.await.unwrap().unwrap();
}

/// A decoder slower than real time leaves short segments queued behind the
/// front. Each ages out only its own media, so receive stops reading once one
/// has waited past the age budget, and the subscription evicts the excess.
#[tokio::test(start_paused = true)]
async fn segments_behind_a_slow_decoder_leave_the_excess_to_the_subscription() {
	// Two-picture segments, one per restart, published live for two seconds.
	const SEGMENTS: u64 = 50;
	let delay = Duration::from_millis(200);
	let media = media(delay);
	let broadcast = broadcast();
	let (source, reader) = video_track(&broadcast, Kind::Video, behind(delay)).await;
	let mut producer = Producer::new(source, legacy(Kind::Video));
	let decoder = Buffered {
		cost: Duration::from_millis(100),
		..Buffered::new(0)
	};
	let decoded = decoder.decoded.clone();
	let task = tokio::spawn(video(&media, delay).run(reader, decoder));
	present(&media, SEGMENTS * 40, |at| {
		if at % 40 == 0 && at > 0 {
			producer.discontinuity().unwrap();
		}
		if at % 20 == 0 {
			producer.write(frame(at, at % 40 == 0)).unwrap();
		}
	})
	.await;
	let _finished = producer.finish().unwrap();
	for _ in 0..600 {
		if task.is_finished() {
			break;
		}
		present(&media, 100, |_| ()).await;
	}
	assert!(task.is_finished(), "the end never played out");
	task.await.unwrap().unwrap();
	let decoded = decoded.lock().unwrap().len() as u64;
	assert!(decoded > 0, "nothing played");
	assert!(
		decoded < SEGMENTS,
		"media queued behind the front past the age budget was kept, not evicted: {decoded}"
	);
}

/// One endless group landing faster than it decodes, with no later keyframe to skip to, holds
/// no more than the longest delay, leaving the rest in the subscription, and plays to its end.
#[tokio::test(start_paused = true)]
async fn a_group_longer_than_the_longest_delay_is_held_in_part() {
	const STEP: u64 = 40;
	const FRAMES: u64 = 60_000 / STEP;
	let delay = Duration::from_millis(200);
	let media = media(delay);
	let track = track((0..FRAMES).map(|index| frame(index * STEP, index == 0)), delay).await;
	let decoder = Buffered {
		cost: Duration::from_millis(5),
		..Buffered::new(0)
	};
	let decoded = decoder.decoded.clone();
	let report = Arc::new(moq_mux::report::Received::default());
	let playing = Video {
		report: Some(report.clone()),
		..video(&media, delay)
	};
	let task = tokio::spawn(playing.run(track, decoder));
	let mut most = 0;
	while !task.is_finished() {
		tokio::task::yield_now().await;
		media.output.present(&media);
		let stats = report.stats();
		most = most.max(stats.frames - stats.decoded);
		tokio::time::advance(Duration::from_millis(1)).await;
	}
	task.await.unwrap().unwrap();
	// Both ends of the longest span, the frame that crosses it, and the one being decoded.
	let limit = DELAY_MAX.as_millis() as u64 / STEP + 3;
	assert!((2..=limit).contains(&most), "held {most} frames");
	assert_eq!(decoded.lock().unwrap().len() as u64, FRAMES, "the tail was cut");
}

/// Media whose timestamps repeat spans nothing, so no delay bounds it: reading stops at the
/// memory cap instead, empty frames included, and every picture still plays.
#[tokio::test(start_paused = true)]
async fn media_crowded_into_one_instant_is_held_in_part() {
	const FRAMES: u64 = 400;
	for payload in [1000, 0] {
		let delay = Duration::from_millis(200);
		let media = media(delay);
		let crowd = |index| Frame::new(millis(0), vec![0; payload]).with_keyframe(index == 0);
		let track = track((0..FRAMES).map(crowd), delay).await;
		let decoder = Buffered {
			cost: Duration::from_millis(5),
			..Buffered::new(0)
		};
		let decoded = decoder.decoded.clone();
		let report = Arc::new(moq_mux::report::Received::default());
		let each = payload + size_of::<Frame>();
		let playing = Video {
			report: Some(report.clone()),
			max_held: 10 * each,
			..video(&media, delay)
		};
		let task = tokio::spawn(playing.run(track, decoder));
		let mut most = 0;
		while !task.is_finished() {
			tokio::task::yield_now().await;
			media.output.present(&media);
			let stats = report.stats();
			most = most.max(stats.frames - stats.decoded);
			tokio::time::advance(Duration::from_millis(1)).await;
		}
		task.await.unwrap().unwrap();
		// The cap, the frame that crosses it, and the one being decoded.
		assert!((10..=12).contains(&most), "held {most} frames of {payload} bytes");
		assert_eq!(decoded.lock().unwrap().len() as u64, FRAMES, "a picture was shed");
	}
}

/// Pictures of a 33 ms burst, given by slot in decode order, each show in order and on time through
/// a codec holding `depth` of them.
#[tokio::test(start_paused = true)]
async fn decode_order_never_delays_a_picture() {
	let run: Vec<u64> = (0..10).collect();
	let cases: [(&str, &[u64], usize); 3] = [
		("one reference coded ahead", &[0, 3, 1, 2], 1),
		// A hierarchical GOP: the reference coded second is presented 264 ms after the first
		// picture, so the B-pictures coded after it need it decoded far more than 100 ms before
		// its own deadline.
		(
			"reordering deeper than the decode lead",
			&[0, 8, 4, 2, 1, 3, 6, 5, 7],
			3,
		),
		// A codec holding more pictures than the window's queue flushes a tail larger than it.
		("a flush larger than the queue", &run, 5),
	];
	for (label, order, depth) in cases {
		let delay = Duration::from_secs(2);
		let media = media(delay);
		let track = track(order.iter().map(|&slot| frame(slot * 33, slot == 0)), delay).await;
		let task = tokio::spawn(video(&media, delay).run(track, Buffered::new(depth)));
		let shown = present(&media, 2_011, |_| ()).await;
		task.await.unwrap().unwrap();
		let expected: Vec<_> = (0..order.len() as u64).map(|slot| slot * 33).collect();
		assert_eq!(stamps(&shown), expected, "{label}: a picture was dropped");
		for (timestamp, at) in shown {
			let due = media.presentation.due(millis(timestamp)).unwrap();
			assert!(
				at.saturating_duration_since(due) <= Duration::from_millis(1),
				"{label}: {timestamp} ms was shown {:?} late",
				at - due
			);
		}
	}
}

/// A lost group behind media that arrives late: once the clock, which audio holds, reaches the
/// group past the hole, video shows it rather than waiting a whole playout delay from its
/// arrival, which would leave the picture frozen that much longer.
#[tokio::test(start_paused = true)]
async fn a_hole_ends_once_the_clock_reaches_the_group_past_it() {
	let delay = Duration::from_millis(100);
	let media = media(delay);
	let start = Instant::now();
	// Audio arrives on time throughout, so its arrivals hold the clock.
	let audio = media.presentation.track(Kind::Audio);
	audio.received(moq_net::Timestamp::ZERO, start);
	let broadcast = broadcast();
	// The budgets `moq play` gives video: the playout delay, as the min and the max.
	let subscription = moq_mux::container::Delay::default()
		.with_min(delay)
		.with_max(delay)
		.subscription(moq_net::track::Subscription::default().with_ranges([moq_net::track::Range::ALL]));
	let (published, reader) = video_track(&broadcast, Kind::Video, subscription).await;
	let task = tokio::spawn(video(&media, delay).run(reader, Buffered::new(0)));
	// One keyframe group per 100 ms of media: 0 to 4 arrive live, 5 is lost, and from 6 on the path
	// holds video 300 ms.
	let shown = present(&media, 1_200, |at| {
		let sequence = match at {
			_ if at % 100 != 0 => return,
			0..500 => at / 100,
			900.. => (at - 300) / 100,
			_ => return,
		};
		let mut group = None;
		let mut writer = moq_mux::container::Writer::new(&published, &mut group);
		legacy(Kind::Video)
			.write(&mut writer, &[frame(sequence * 100, true)])
			.unwrap();
		group.unwrap().finish().unwrap();
	})
	.await;
	task.abort();
	// Group 6 lands at 0.9 s, past its 0.7 s due time, so it shows then. Waiting the playout
	// delay from its arrival instead would skip at 1 s, when group 7 is due too and replaces it.
	let after: Vec<_> = (shown.iter().filter(|(timestamp, _)| *timestamp >= 500))
		.map(|&(timestamp, at)| (timestamp, at.duration_since(start).as_millis()))
		.collect();
	assert_eq!(after, [(600, 900), (700, 1_000), (800, 1_100)], "shown: {shown:?}");
}

/// Play a window ending at `end` on a track that stays open, returning what it showed. The task
/// must end by itself, `tighten` arriving once playback runs.
async fn closing(groups: &[&[u64]], depth: usize, end: Option<u64>, tighten: Option<u64>) -> Vec<u64> {
	let delay = Duration::from_millis(200);
	let media = media(delay);
	let broadcast = broadcast();
	let (source, reader) = video_track(&broadcast, Kind::Video, behind(Duration::from_secs(10))).await;
	for group in groups {
		write_group(&source, group, false);
	}
	let mut playing = video(&media, delay);
	let control = Control::new(end.map(Duration::from_millis));
	playing.control = control.clone();
	let task = tokio::spawn(playing.run(reader, Buffered::new(depth)));
	let shown = present(&media, 600, |at| {
		if at == 50 {
			control.set_end(tighten.map(Duration::from_millis));
		}
	})
	.await;
	assert!(task.is_finished(), "the window closed but its task still runs");
	task.await.unwrap().unwrap();
	drop(source);
	stamps(&shown)
}

/// Pictures already decoded and queued for the window leave it once the end tightens over them.
#[tokio::test(start_paused = true)]
async fn a_tightened_end_takes_queued_pictures_off_the_screen() {
	assert_eq!(closing(&[&[0, 33, 66, 99, 132, 165]], 0, None, Some(66)).await, [0, 33]);
	let delay = Duration::from_millis(200);
	let media = media(delay);
	let broadcast = broadcast();
	let (source, reader) = video_track(&broadcast, Kind::Video, behind(delay)).await;
	write_group(&source, &[0, 33, 66], false);
	let playing = video(&media, delay);
	let control = playing.control.clone();
	let task = tokio::spawn(playing.run(reader, Buffered::new(0)));
	// The window never presents, so the decoded pictures stay queued.
	for _ in 0..190 {
		tokio::task::yield_now().await;
		tokio::time::advance(Duration::from_millis(1)).await;
	}
	assert_eq!(media.video.read().pictures.len(), 3);
	control.set_end(Some(Duration::from_millis(40)));
	media.video.lock().wake();
	tokio::task::yield_now().await;
	let queued: Vec<_> = media
		.video
		.read()
		.pictures
		.iter()
		.map(|picture| picture.timestamp().as_millis().unwrap())
		.collect();
	assert_eq!(queued, [0, 33]);
	task.abort();
}

#[tokio::test(start_paused = true)]
async fn a_window_closes_while_its_track_stays_open() {
	// The track went quiet before its end.
	assert_eq!(closing(&[&[0, 33, 66]], 0, Some(100), None).await, [0, 33, 66]);
	// The picture past the end arrives before the B-frames that reference it.
	assert_eq!(
		closing(&[&[0, 132, 33, 66, 99]], 2, Some(120), None).await,
		[0, 33, 66, 99]
	);
	// An open GOP's leading pictures present before the keyframe the window ends at.
	assert_eq!(
		closing(&[&[0, 33], &[132, 66, 99], &[165, 198]], 2, Some(132), None).await,
		[0, 33, 66, 99]
	);
	// The end lands once playback is under way.
	assert_eq!(closing(&[&[0, 132, 33, 66, 99]], 2, None, Some(99)).await, [0, 33, 66]);
}
