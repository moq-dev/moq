//! The placement, driven through a recording fake sink on a paused clock.

use std::sync::Arc;
use std::time::Duration;

use bytes::Bytes;
use hang::catalog::{AudioCodec, AudioConfig};
use kio::clock::Instant;
use moq_mux::catalog::hang::Wire;
use moq_mux::sync;
use moq_net::frame::Frame;

use super::fake::{Device, PERIOD, Recorder};
use super::*;

const SAMPLE_RATE: u32 = 48_000;
/// Samples per packet.
const PACKET: u64 = 960;
const PACKET_DURATION: Duration = Duration::from_millis(20);

/// A playout of `consumer` on `clock` into `recorder`, holding the `catalog` delay.
fn playout(
	consumer: decode::Consumer,
	recorder: &Recorder,
	clock: sync::Producer,
	latency: Duration,
	stretch: Duration,
	resume: Option<Duration>,
	catalog: Option<Duration>,
) -> Playout<Recorder> {
	let config = Config {
		latency,
		stretch,
		resume,
		..Default::default()
	};
	let playout = Playout::new(consumer, clock, recorder.clone(), config).unwrap();
	playout.control().set_delay(catalog);
	playout
}

/// Create `frame`'s group on `track` after a group the source lost just past the newest: the
/// starts below it read as lost to a reader, where a created group alone would leave them to
/// the next append to skip.
fn create_after_loss(track: &moq_net::track::Producer, frame: moq_net::frame::Frame) -> moq_net::group::Producer {
	let from = track.largest().map_or(0, |largest| largest.group + 1);
	let writer = track.requests();
	let group = writer.create_group(frame).unwrap();
	if from < group.start {
		let scale = track.info().timescale.expect("a timed track");
		let lost = moq_net::Timestamp::new(from, scale).unwrap();
		let lost = writer
			.create_group(moq_net::frame::Frame::new(lost, bytes::Bytes::new()))
			.unwrap();
		writer.drop_groups(lost.start..lost.start + 1).unwrap();
	}
	group
}

/// A default playout time-stretches, as `moq play` and `@moq/watch` do; zero opts out.
#[test]
fn the_default_config_stretches() {
	assert_eq!(Config::default().stretch, DEFAULT_STRETCH);
}

/// A sink's underruns reach the feedback however it goes: on a fold, dropped as a cancelled
/// track drops it mid-stall, and handed over at the track's end.
#[tokio::test(start_paused = true)]
async fn a_sinks_underruns_reach_the_feedback_however_it_goes() {
	let mut recorder = Recorder::default();
	let report = Arc::new(moq_mux::report::Received::default());
	let observing = Observing::default();
	let underruns = || {
		let observed = observing.observer().observation().underruns;
		assert_eq!(
			observed,
			report.stats().underruns,
			"the observer counts what the feedback does"
		);
		observed
	};
	let stream = Stream::new(SAMPLE_RATE, crate::Layout::Mono);

	let mut sink = Reported::new(recorder.sink(stream.clone()).unwrap(), Some(report.clone()), &observing);
	sink.underruns = 1;
	sink.fold();
	sink.fold();
	assert_eq!(underruns(), 1, "a fold adds only what is new");
	sink.underruns = 3;
	drop(sink);
	assert_eq!(underruns(), 3, "a dropped sink folds what it counted since");

	let mut sink = Reported::new(recorder.sink(stream.clone()).unwrap(), Some(report.clone()), &observing);
	sink.underruns = 2;
	let _sink = sink.into_inner();
	assert_eq!(
		underruns(),
		5,
		"a new sink counts from zero, and is folded when handed over"
	);
}

/// Packets a read counted reach the feedback mid-read and when its track is cancelled, even while
/// the gate still holds them encoded.
#[tokio::test(start_paused = true)]
async fn a_cancelled_reads_packets_reach_the_feedback() {
	let broadcast = moq_net::broadcast::Info::new().produce();
	let track = broadcast
		.create_track("audio", hang::container::track_info(hang::catalog::PRIORITY.audio))
		.unwrap();
	let mut producer = moq_mux::container::Producer::new(
		track,
		moq_mux::catalog::hang::Wire::legacy(moq_mux::container::Kind::Audio),
	);
	let mut options = crate::decode::Options::new();
	options.delay.max = Some(Duration::from_secs(1));
	let consumer = crate::decode::Consumer::new(
		&broadcast.consume(),
		&AudioConfig::new(AudioCodec::Pcm, 48_000, 1),
		"audio",
		options,
	)
	.await
	.unwrap();
	let report = Arc::new(moq_mux::report::Received::default());
	let mut consumer = Reading::new(consumer, Some(report.clone()));
	let backpressure = consumer.backpressure();
	backpressure.set_latency(Duration::from_millis(100), Duration::from_secs(2));
	let mut write = |index: u64| {
		producer
			.write(
				moq_mux::container::Frame::new(moq_net::Timestamp::from_millis(index * 20).unwrap(), vec![0; 960 * 4])
					.with_keyframe(true),
			)
			.unwrap();
	};
	for index in 0..3u64 {
		write(index);
	}
	assert!(
		kio::clock::timeout(Duration::from_millis(100), consumer.read())
			.await
			.is_err(),
		"the gate holds every packet"
	);
	let counted = || {
		let stats = report.stats();
		assert!(stats.arrival.is_some());
		(stats.frames, stats.bytes, stats.decoded)
	};
	// The receive loop folds on the report interval while a read waits, then reads again.
	consumer.fold();
	assert_eq!(
		counted(),
		(3, 3 * 960 * 4, 0),
		"a fold mid-hold reports the held packets"
	);
	assert!(
		kio::clock::timeout(Duration::from_millis(100), consumer.read())
			.await
			.is_err(),
		"a cancelled read keeps the gate's packets held"
	);
	consumer.fold();
	assert_eq!(
		counted(),
		(3, 3 * 960 * 4, 0),
		"a read after a cancelled one counts nothing twice"
	);
	// A packet read since the last fold reaches the feedback when the consumer goes.
	write(3);
	assert!(
		kio::clock::timeout(Duration::from_millis(100), consumer.read())
			.await
			.is_err()
	);
	drop(consumer);
	assert_eq!(counted(), (4, 4 * 960 * 4, 0));
}

/// A replacement resumes where the rendition it replaces ended: a frame wholly before that point
/// is dropped, one straddling it loses its head, and one past it or too far back to be a
/// reach-back plays whole.
#[test]
fn a_replacement_resumes_at_the_switch() {
	// 20 ms mono frames at 48 kHz, so a sample is one f32.
	let stride = size_of::<f32>();
	let frame = |ms: u64| {
		crate::Frame::new(
			moq_net::Timestamp::from_millis(ms).unwrap(),
			Bytes::from(vec![0u8; 960 * stride]),
		)
	};
	let at = Duration::from_millis(30_000);
	let reach = Duration::from_secs(20);
	let resume = |ms| resumed(frame(ms), at, reach, SAMPLE_RATE, stride).unwrap();

	assert!(resume(29_600).is_none(), "a replayed frame played");
	assert!(resume(29_980).is_none(), "a frame ending at the switch played");
	let cut = resume(29_990).expect("its tail is past the switch");
	assert_eq!(Duration::try_from(cut.timestamp).unwrap(), at);
	assert_eq!(cut.data.len(), 480 * stride);
	assert_eq!(resume(30_000).unwrap().data.len(), 960 * stride);
	// Further back than any join reaches: another timeline, not a replay.
	assert_eq!(resume(9_000).unwrap().data.len(), 960 * stride);
}

#[tokio::test(start_paused = true)]
async fn an_unfed_catalog_needs_no_silence_buffer() {
	let broadcast = moq_net::broadcast::Info::new().produce();
	let _track = broadcast
		.create_track("audio", hang::container::track_info(hang::catalog::PRIORITY.audio))
		.unwrap();
	let consumer = crate::decode::Consumer::new(
		&broadcast.consume(),
		&AudioConfig::new(AudioCodec::Pcm, 4_000_000_000, 8),
		"audio",
		crate::decode::Options::new(),
	)
	.await
	.unwrap();
	let recorder = Recorder::default();
	let playback = playout(
		consumer,
		&recorder,
		sync::Producer::new(MIN_LATENCY),
		MIN_LATENCY,
		Duration::ZERO,
		None,
		None,
	);
	playback.control().retire();
	let _sink = playback.run().await.unwrap();
}

/// A replacement retired before it wrote anything hands on the switch point it inherited, so
/// the next one on the broadcast still resumes there.
#[tokio::test(start_paused = true)]
async fn a_silent_replacement_keeps_the_switch_point() {
	let broadcast = moq_net::broadcast::Info::new().produce();
	let _track = broadcast
		.create_track("audio", hang::container::track_info(hang::catalog::PRIORITY.audio))
		.unwrap();
	let consumer = crate::decode::Consumer::new(
		&broadcast.consume(),
		&AudioConfig::new(AudioCodec::Pcm, SAMPLE_RATE, 1),
		"audio",
		crate::decode::Options::new(),
	)
	.await
	.unwrap();
	let recorder = Recorder::default();
	let at = Duration::from_secs(30);
	let playback = playout(
		consumer,
		&recorder,
		sync::Producer::new(MIN_LATENCY),
		MIN_LATENCY,
		Duration::ZERO,
		Some(at),
		None,
	);
	playback.control().retire();
	let tail = playback.run().await.unwrap();
	assert_eq!(tail.end, Some(at));
}

#[tokio::test]
async fn a_quick_audio_resume_preserves_the_old_speaker_tail() {
	tokio::time::pause();
	let delay = Duration::from_millis(200);
	let broadcast = moq_net::broadcast::Info::new().produce();
	let track = broadcast
		.create_track("audio", hang::container::track_info(hang::catalog::PRIORITY.audio))
		.unwrap();
	let mut producer = moq_mux::container::Producer::new(track, Wire::legacy(moq_mux::container::Kind::Audio));
	let mut options = crate::decode::Options::new();
	options.delay = crate::decode::Delay {
		min: Some(delay),
		max: Some(delay),
	};
	options.estimate = false;
	options.output.format = crate::Format::F32;
	let consumer = crate::decode::Consumer::new(
		&broadcast.consume(),
		&AudioConfig::new(AudioCodec::Pcm, SAMPLE_RATE, 1),
		"audio",
		options,
	)
	.await
	.unwrap();
	let recorder = Recorder::default();
	let playback = playout(
		consumer,
		&recorder,
		sync::Producer::new(delay),
		MIN_LATENCY,
		Duration::ZERO,
		None,
		None,
	);
	let task = tokio::spawn(async move {
		playback.run().await.unwrap().sink.finish().await;
	});
	producer.write(packet(0, 0.25)).unwrap();
	tokio::task::yield_now().await;
	producer.discontinuity().unwrap();
	// The resume starts after the marker: group starts only move forward.
	producer.write(packet(1, 0.5)).unwrap();
	let _finished = producer.finish().unwrap();
	task.await.unwrap();
	// The resume keeps the sink, which fills the declared silence with comfort noise.
	assert_eq!(recorder.latencies(), vec![MIN_LATENCY]);
	let played = recorder.played();
	let old: Vec<_> = played.iter().filter(|part| part.sample == 0.25).collect();
	let new: Vec<_> = played.iter().filter(|part| part.sample == 0.5).collect();
	assert_eq!(
		old.iter().map(|part| part.to - part.from).sum::<Duration>(),
		PACKET_DURATION
	);
	assert_eq!(
		new.iter().map(|part| part.to - part.from).sum::<Duration>(),
		PACKET_DURATION
	);
	assert!(old.last().unwrap().to <= new.first().unwrap().from);
}

/// A video encoder delay past audio's own budget still plays audio in sync:
/// the media waits encoded until it is due rather than sounding early.
#[tokio::test]
async fn audio_holds_a_shared_delay_past_its_budget() {
	let budget = Duration::from_millis(200);
	let encoder = Duration::from_secs(1);
	assert_on_time(first_sound(budget, budget, None, Some(encoder)).await, encoder);
}

/// A catalog delay the sink can hold still plays audio when it is due: the
/// sink opens on a cushion sized before the delay was known, so the first
/// write is placed behind the rest of the lead rather than sounding early.
#[tokio::test]
async fn audio_holds_a_catalog_delay_within_its_budget() {
	let jitter = Duration::from_millis(200);
	let catalog = Duration::from_millis(150);
	let sounded = first_sound(jitter, Duration::from_secs(1), Some(catalog), None).await;
	assert_on_time(sounded, jitter + catalog);
}

/// A measured target past the budget the track opened with still sets the
/// clock: the subscription follows the delay, so the budget never caps it.
#[tokio::test]
async fn audio_holds_a_target_past_its_opening_budget() {
	let jitter = Duration::from_millis(300);
	assert_on_time(
		first_sound(jitter, Duration::from_millis(100), None, None).await,
		jitter,
	);
}

/// A target past the deepest delay a sink holds, such as a hostile advertised
/// jitter's, holds the clock at that depth instead.
#[tokio::test]
async fn audio_caps_a_target_past_the_deepest_delay() {
	let latency = moq_mux::container::DELAY_MAX;
	assert_on_time(
		first_sound(Duration::from_secs(20), Duration::from_secs(5), None, None).await,
		latency,
	);
}

/// A capped jitter target plus a capped catalog delay still holds the clock at
/// one ceiling, the same the browser holds.
#[tokio::test]
async fn audio_caps_a_target_plus_catalog_delay_at_the_deepest_delay() {
	let latency = moq_mux::container::DELAY_MAX;
	let hour = Duration::from_secs(3600);
	assert_on_time(first_sound(latency, latency, Some(hour), None).await, latency);
}

/// A target past what the sink's ring was sized for, under a budget longer
/// still, holds the excess encoded rather than failing the sink.
#[tokio::test]
async fn audio_holds_a_target_past_its_ring_encoded() {
	let jitter = Duration::from_secs(4);
	assert_on_time(first_sound(jitter, Duration::from_secs(5), None, None).await, jitter);
}

/// A hole longer than the sink's ring holds is skipped rather than filled with
/// silence the ring would drop along with the frame after it.
#[tokio::test]
async fn a_hole_past_the_ring_is_skipped() {
	tokio::time::pause();
	let broadcast = moq_net::broadcast::Info::new().produce();
	let track = broadcast
		.create_track("audio", hang::container::track_info(hang::catalog::PRIORITY.audio))
		.unwrap();
	let mut producer = moq_mux::container::Producer::new(track, Wire::legacy(moq_mux::container::Kind::Audio));
	let mut options = crate::decode::Options::new();
	let jitter = Duration::from_millis(100);
	// A budget past the ring the sink was sized for.
	options.delay = crate::decode::Delay {
		min: Some(jitter),
		max: Some(Duration::from_secs(5)),
	};
	options.estimate = false;
	options.output.format = crate::Format::F32;
	let consumer = crate::decode::Consumer::new(
		&broadcast.consume(),
		&AudioConfig::new(AudioCodec::Pcm, SAMPLE_RATE, 1),
		"audio",
		options,
	)
	.await
	.unwrap();
	let recorder = Recorder::default();
	let playback = playout(
		consumer,
		&recorder,
		sync::Producer::new(jitter),
		MIN_LATENCY,
		Duration::from_secs(5),
		None,
		None,
	);
	let task = tokio::spawn(async move {
		playback.run().await.unwrap().sink.finish().await;
	});
	for index in 0..30 {
		producer.write(packet(index, 0.25)).unwrap();
		kio::clock::sleep(PACKET_DURATION).await;
	}
	// Three seconds of packets the publisher never sent, then live again.
	let after = 30 + 3000 / PACKET_DURATION.as_millis() as u64;
	producer.write(packet(after, 0.5)).unwrap();
	for index in after + 1..after + 30 {
		kio::clock::sleep(PACKET_DURATION).await;
		producer.write(packet(index, 0.25)).unwrap();
	}
	let _finished = producer.finish().unwrap();
	task.await.unwrap();
	assert!(
		recorder.played().iter().any(|part| part.sample == 0.5),
		"the frame after the hole played"
	);
}

fn assert_on_time(sounded: Duration, due: Duration) {
	assert!(
		sounded.max(due) - sounded.min(due) <= Duration::from_millis(1),
		"audio sounded at {sounded:?}, due {due:?}"
	);
}

/// How long after it arrives the first packet of a live track sounds, holding
/// `min` as the jitter target within a `max` budget, plus a catalog and a video delay.
async fn first_sound(min: Duration, max: Duration, catalog: Option<Duration>, video: Option<Duration>) -> Duration {
	tokio::time::pause();
	let (mut producer, consumer, _broadcast) = live_pcm(min, max, false).await;
	let presentation = sync::Producer::new(min);
	// Held for the whole test: a dropped track stops asking for its delay.
	let _video = video.map(|video| {
		let track = presentation.track(moq_mux::container::Kind::Video);
		track.set_delay(moq_mux::sync::Delay {
			network: video,
			extra: Duration::ZERO,
		});
		track
	});
	let recorder = Recorder::default();
	let playback = playout(
		consumer,
		&recorder,
		presentation,
		MIN_LATENCY,
		Duration::ZERO,
		None,
		catalog,
	);
	let task = tokio::spawn(async move {
		playback.run().await.unwrap().sink.finish().await;
	});
	let start = Instant::now();
	// Live, then a burst the track's end releases at once.
	for index in 0..60 {
		producer.write(packet(index, 0.25)).unwrap();
		kio::clock::sleep(PACKET_DURATION).await;
	}
	for index in 60..65 {
		producer.write(packet(index, 0.25)).unwrap();
	}
	let _finished = producer.finish().unwrap();
	task.await.unwrap();
	let first = recorder
		.played()
		.into_iter()
		.find(|part| part.sample == 0.25)
		.expect("played audio");
	first.from - start
}

#[tokio::test(start_paused = true)]
async fn fixed_audio_keeps_its_delay_when_video_arrives_first() {
	let delay = Duration::from_millis(200);
	let broadcast = moq_net::broadcast::Info::new().produce();
	let track = broadcast
		.create_track("audio", hang::container::track_info(hang::catalog::PRIORITY.audio))
		.unwrap();
	let mut producer = moq_mux::container::Producer::new(track.clone(), Wire::legacy(moq_mux::container::Kind::Audio));
	let mut options = crate::decode::Options::new();
	options.delay = crate::decode::Delay {
		min: Some(delay),
		max: Some(delay),
	};
	options.estimate = false;
	options.output.format = crate::Format::F32;
	let consumer = crate::decode::Consumer::new(
		&broadcast.consume(),
		&AudioConfig::new(AudioCodec::Pcm, SAMPLE_RATE, 1),
		"audio",
		options,
	)
	.await
	.unwrap();
	let recorder = Recorder::default();
	let clock = sync::Producer::new(delay);
	let video = clock.track(moq_mux::container::Kind::Video);
	video.received(moq_net::Timestamp::ZERO, Instant::now());
	let playback = playout(consumer, &recorder, clock.clone(), delay, Duration::ZERO, None, None);
	let task = tokio::spawn(async move { playback.run().await.unwrap().sink.finish().await });
	kio::clock::sleep(Duration::from_millis(60)).await;
	for index in 0..120 {
		producer.write(packet(index, 0.25)).unwrap();
		kio::clock::sleep(PACKET_DURATION).await;
	}
	assert_eq!(clock.consume().delay(), delay);
	let _finished = producer.finish().unwrap();
	task.await.unwrap();
}

/// A push-to-talk mute declares its silence and sends nothing until the next
/// press. The sink carries on through it, so the native ring fills it with
/// comfort noise, and the next press plays one delay after it arrives.
#[tokio::test]
async fn a_mute_keeps_the_sink_and_the_next_press_plays_one_delay_out() {
	mute(false).await;
}

/// A group lost after the mute's marker still leaves the next press its own
/// utterance, rather than a hole filled with two seconds of silence.
#[tokio::test]
async fn a_press_after_a_lost_group_still_plays_one_delay_out() {
	mute(true).await;
}

async fn mute(lost: bool) {
	tokio::time::pause();
	let delay = Duration::from_millis(300);
	let broadcast = moq_net::broadcast::Info::new().produce();
	let track = broadcast
		.create_track("audio", hang::container::track_info(hang::catalog::PRIORITY.audio))
		.unwrap();
	let mut producer = moq_mux::container::Producer::new(track.clone(), Wire::legacy(moq_mux::container::Kind::Audio));
	let mut options = crate::decode::Options::new();
	options.delay = crate::decode::Delay {
		min: Some(delay),
		max: Some(delay),
	};
	options.estimate = false;
	options.output.format = crate::Format::F32;
	let consumer = crate::decode::Consumer::new(
		&broadcast.consume(),
		&AudioConfig::new(AudioCodec::Pcm, SAMPLE_RATE, 1),
		"audio",
		options,
	)
	.await
	.unwrap();
	let recorder = Recorder::default();
	let playback = playout(
		consumer,
		&recorder,
		sync::Producer::new(delay),
		delay,
		Duration::ZERO,
		None,
		None,
	);
	let observer = playback.observe();
	let task = tokio::spawn(async move {
		playback.run().await.unwrap().sink.finish().await;
	});
	for index in 0..10 {
		producer.write(packet(index, 0.25)).unwrap();
		kio::clock::sleep(PACKET_DURATION).await;
	}
	producer.discontinuity().unwrap();
	// Two seconds muted, with the timeline running on through it.
	kio::clock::sleep(Duration::from_secs(2)).await;
	let pressed = Instant::now();
	for index in 110..120 {
		let packet = packet(index, 0.5);
		if lost && index == 110 {
			// A group there was lost, which no append declares skipped.
			let mut buf = bytes::BytesMut::new();
			hang::container::Frame {
				timestamp: packet.timestamp,
				payload: packet.payload,
			}
			.encode(&mut buf)
			.unwrap();
			create_after_loss(&track, Frame::new(packet.timestamp, buf.freeze()))
				.finish()
				.unwrap();
		} else {
			producer.write(packet).unwrap();
		}
		kio::clock::sleep(PACKET_DURATION).await;
	}
	let _finished = producer.finish().unwrap();
	task.await.unwrap();

	assert_eq!(recorder.latencies(), vec![delay], "the mute replaced the sink");
	let mut utterances = Vec::new();
	while let Some(utterance) = observer.utterance().await {
		utterances.push(utterance.start);
	}
	assert_eq!(observer.observation().utterances, 1);
	assert_eq!(
		utterances,
		vec![110 * PACKET_DURATION],
		"the press starts from its first frame"
	);
	let played = recorder.played();
	let first = played.iter().find(|part| part.sample == 0.5).unwrap();
	assert_eq!(first.utterance, 1);
	// A local track owes nothing, so the ordered read waits for no lost group.
	assert_eq!(first.from - pressed, delay, "{played:?}");
	let new: Vec<_> = played.iter().filter(|part| part.sample == 0.5).collect();
	assert_eq!(
		new.iter().map(|part| part.to - part.from).sum::<Duration>(),
		10 * PACKET_DURATION
	);
}

#[tokio::test]
async fn an_end_before_its_first_pcm_still_resumes_that_timeline() {
	tokio::time::pause();
	let delay = Duration::from_millis(200);
	let broadcast = moq_net::broadcast::Info::new().produce();
	let track = broadcast
		.create_track("audio", hang::container::track_info(hang::catalog::PRIORITY.audio))
		.unwrap();
	let mut producer = moq_mux::container::Producer::new(track, Wire::legacy(moq_mux::container::Kind::Audio));
	let mut options = crate::decode::Options::new();
	options.delay = crate::decode::Delay {
		min: Some(delay),
		max: Some(delay),
	};
	options.estimate = false;
	options.output.format = crate::Format::F32;
	options.output.sample_rate = Some(SAMPLE_RATE);
	let consumer = crate::decode::Consumer::new(
		&broadcast.consume(),
		&AudioConfig::new(AudioCodec::Pcm, 44_100, 1),
		"audio",
		options,
	)
	.await
	.unwrap();
	let recorder = Recorder::default();
	let playback = playout(
		consumer,
		&recorder,
		sync::Producer::new(delay),
		delay,
		Duration::ZERO,
		None,
		None,
	);
	let task = tokio::spawn(async move {
		playback.run().await.unwrap().sink.finish().await;
	});
	let pcm = |micros: u64, samples: usize, sample: f32| {
		moq_mux::container::Frame::new(
			moq_net::Timestamp::from_micros(micros).unwrap(),
			std::iter::repeat_n(sample.to_le_bytes(), samples)
				.flatten()
				.collect::<Vec<_>>(),
		)
		.with_keyframe(true)
		.with_duration(Some(moq_net::Timestamp::from_scale(samples as u64, 44_100).unwrap()))
	};
	for index in 0..4 {
		producer.write(pcm(index * 23_220, 1024, 0.25)).unwrap();
	}
	producer.discontinuity().unwrap();
	// Too short for the resampler to emit anything before this encoder ends too.
	producer.write(pcm(100_000, 64, 0.5)).unwrap();
	producer.discontinuity().unwrap();
	for index in 0..4 {
		producer.write(pcm(200_000 + index * 23_220, 1024, 0.75)).unwrap();
	}
	let _finished = producer.finish().unwrap();
	task.await.unwrap();
	let played = recorder.played();
	let sinks = |range: std::ops::Range<f32>| {
		played
			.iter()
			.filter(|part| range.contains(&part.sample))
			.map(|part| (part.sink, part.utterance))
			.collect::<std::collections::BTreeSet<_>>()
	};
	let (old, short, new) = (sinks(0.2..0.3), sinks(0.4..0.6), sinks(0.7..0.8));
	assert!(!short.is_empty(), "the short timeline played: {played:?}");
	assert!(old.is_disjoint(&short), "the short timeline did not resume: {played:?}");
	assert!(short.is_disjoint(&new), "the next timeline did not resume: {played:?}");
}

#[tokio::test]
async fn joining_a_paused_track_resumes_on_its_first_frame() {
	tokio::time::pause();
	let delay = Duration::from_millis(200);
	let broadcast = moq_net::broadcast::Info::new().produce();
	let track = broadcast
		.create_track("audio", hang::container::track_info(hang::catalog::PRIORITY.audio))
		.unwrap();
	let mut producer = moq_mux::container::Producer::new(track, Wire::legacy(moq_mux::container::Kind::Audio));
	for index in 0..3 {
		producer.write(packet(index, 0.25)).unwrap();
	}
	producer.discontinuity().unwrap();
	// Joins at the end marker: the stopped encoder's media is already behind it.
	let mut options = crate::decode::Options::new();
	options.delay = crate::decode::Delay {
		min: Some(delay),
		max: Some(delay),
	};
	options.estimate = false;
	options.start = crate::decode::Start::Latest;
	options.output.format = crate::Format::F32;
	let consumer = crate::decode::Consumer::new(
		&broadcast.consume(),
		&AudioConfig::new(AudioCodec::Pcm, SAMPLE_RATE, 1),
		"audio",
		options,
	)
	.await
	.unwrap();
	let recorder = Recorder::default();
	let playback = playout(
		consumer,
		&recorder,
		sync::Producer::new(delay),
		delay,
		Duration::ZERO,
		None,
		None,
	);
	let task = tokio::spawn(async move {
		playback.run().await.unwrap().sink.finish().await;
	});
	tokio::task::yield_now().await;
	for index in 3..6 {
		producer.write(packet(index, 0.5)).unwrap();
	}
	let _finished = producer.finish().unwrap();
	task.await.unwrap();
	let played = recorder.played();
	let resumed: Vec<_> = played.iter().filter(|part| part.sample == 0.5).collect();
	assert!(!resumed.is_empty(), "{played:?}");
	assert!(
		resumed.iter().all(|part| part.utterance > 0),
		"the next utterance did not start after the declared end: {played:?}"
	);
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

/// The latency the clock holds is the device's peak over the window: a lower
/// reading holds until the higher one ages out, and a higher one takes over at once.
#[test]
fn the_output_latency_holds_its_peak_for_the_window() {
	let start = Instant::now();
	let at = |secs: u64| start.saturating_add(Duration::from_secs(secs));
	let ms = Duration::from_millis;
	let mut peak = Peak::default();
	assert_eq!(peak.observe(None, at(0)), None);
	assert_eq!(peak.observe(Some(ms(20)), at(0)), Some(ms(20)));
	assert_eq!(peak.observe(Some(ms(14)), at(1)), Some(ms(20)));
	assert_eq!(peak.observe(None, at(5)), Some(ms(20)));
	assert_eq!(peak.observe(Some(ms(15)), at(6)), Some(ms(15)));
	assert_eq!(peak.observe(Some(ms(40)), at(7)), Some(ms(40)));
	// Unreported since, the last peak stands.
	assert_eq!(peak.observe(None, at(60)), Some(ms(40)));
}

/// Where on a bus each packet of a live track starts sounding, played through a [`Mix`]
/// whose channel trails its positions by at most `stretch`: the bus position of each
/// change in what one mix heard, while the bus advances a block every 10 ms of the clock.
async fn mixed(delay: Duration, stretch: Duration) -> Vec<u64> {
	const PACKETS: u64 = 50;
	const BLOCK: usize = 480;
	let broadcast = moq_net::broadcast::Info::new().produce();
	let track = broadcast
		.create_track("audio", hang::container::track_info(hang::catalog::PRIORITY.audio))
		.unwrap();
	let mut producer = Some(moq_mux::container::Producer::new(
		track,
		Wire::legacy(moq_mux::container::Kind::Audio),
	));
	let mut options = crate::decode::Options::new();
	options.delay = crate::decode::Delay {
		min: Some(delay),
		max: Some(delay),
	};
	options.estimate = false;
	options.output.format = crate::Format::F32;
	let consumer = crate::decode::Consumer::new(
		&broadcast.consume(),
		&AudioConfig::new(AudioCodec::Pcm, SAMPLE_RATE, 1),
		"audio",
		options,
	)
	.await
	.unwrap();

	let (bus, mut driver) = crate::bus::Bus::new(crate::bus::Config::default()).unwrap();
	let strip = crate::bus::Strip::default();
	let program = bus.mix();
	program.route(&strip);
	let mut reader = program.reader();
	let start = Instant::now();
	let config = Config {
		latency: delay,
		stretch,
		..Default::default()
	};
	let playout = Playout::new(
		consumer,
		sync::Producer::new(delay),
		Mix::new(bus, strip, start),
		config,
	)
	.unwrap();
	let task = tokio::spawn(async move { playout.run().await.unwrap().sink.finish().await });

	// Every packet's samples differ from the last's, so each one's start shows.
	let mut heard = Vec::new();
	let mut last = 0.0;
	let mut _finished = None;
	for tick in 0..150u64 {
		if tick % 2 == 0 && tick / 2 < PACKETS {
			let producer = producer.as_mut().expect("still live");
			producer
				.write(packet(tick / 2, 0.1 + (tick / 2) as f32 / 100.0))
				.unwrap();
		}
		if tick / 2 == PACKETS
			&& let Some(producer) = producer.take()
		{
			_finished = Some(producer.finish().unwrap());
		}
		kio::clock::sleep_until(start.saturating_add(Duration::from_millis(10 * (tick + 1)))).await;
		driver.advance(BLOCK);
		let std::task::Poll::Ready(Some(block)) = reader.poll_read(&kio::Waiter::noop()) else {
			panic!("an advance publishes a block");
		};
		for (index, sample) in block.data.chunks(2).enumerate() {
			if sample[0] != last {
				last = sample[0];
				if last != 0.0 {
					heard.push(block.position + index as u64);
				}
			}
		}
	}
	task.await.unwrap();
	heard
}

/// Played into a bus, each packet sounds on the bus where the shared clock says it is due:
/// one delay after the first arrived, then a packet's length apart.
#[tokio::test(start_paused = true)]
async fn a_mix_sounds_each_packet_when_it_is_due() {
	// Under `MIN_LATENCY` too: only a device floors a fixed delay.
	for delay in [20, 200] {
		let heard = mixed(Duration::from_millis(delay), Duration::ZERO).await;
		let due: Vec<u64> = (0..50).map(|index| 48 * (delay + 20 * index)).collect();
		assert_eq!(heard, due, "{delay} ms");
	}
}

/// A channel that glides onto its positions sounds them as an exact one does while the clock
/// holds still. Past the last packet it slows down to bridge a gap that never closes, so its
/// tail plays stretched.
#[tokio::test(start_paused = true)]
async fn a_stretched_mix_sounds_each_packet_when_it_is_due() {
	let heard = mixed(Duration::from_millis(200), Duration::from_millis(200)).await;
	let due: Vec<u64> = (0..50).map(|index| 48 * (200 + 20 * index)).collect();
	assert_eq!(heard[..due.len()], due);
	let bridged = heard[due.len()..].last().map_or(0, |last| last - due[due.len() - 1]);
	assert!(bridged <= 48 * 40, "the last packet played {bridged} frames");
}

#[tokio::test(start_paused = true)]
async fn missing_group_does_not_hold_playout_for_the_observation_window() {
	let publisher = decode::origin();
	let route = publisher
		.route("bcast", moq_net::origin::RouteOptions::hidden())
		.unwrap();
	let track = route
		.broadcast()
		.create_track("audio", hang::container::track_info(hang::catalog::PRIORITY.audio))
		.unwrap();
	let writer = track.requests();
	route.announce().unwrap();
	let relay = decode::origin();
	let _link = decode::link(&publisher, &relay).await;
	let remote = relay
		.consume()
		.follow("bcast", None)
		.unwrap()
		.available()
		.await
		.unwrap()
		.unwrap();
	let mut options = decode::Options::new();
	options.delay.max = Some(REACH);
	let consumer = decode::Consumer::new(
		&remote,
		&AudioConfig::new(AudioCodec::Pcm, SAMPLE_RATE, 1),
		"audio",
		options,
	)
	.await
	.unwrap();
	let recorder = Recorder::default();
	let clock = sync::Producer::new(MIN_LATENCY);
	let playback = playout(
		consumer,
		&recorder,
		clock.clone(),
		MIN_LATENCY,
		DEFAULT_STRETCH,
		None,
		None,
	);
	let observer = playback.observe();
	let control = playback.control();
	let task = tokio::spawn(playback.run());
	let write = |index| decode::create_spaced(&writer, index * 20_000, index > 0, packet(index, 0.25).payload);
	write(0);
	let first = observer.changed(observer.observation()).await.unwrap();
	let budget = clock.consume().delay() + DEFAULT_STRETCH;
	// A stall without a later group keeps the full observation window.
	kio::clock::sleep(budget * 2).await;
	// Held as history where it started until the window passes, then live by the whole of it.
	let observing = || {
		track
			.subscription()
			.unwrap()
			.ranges
			.iter()
			.any(|range| match range.start {
				moq_net::track::Start::Live { max: Some(max), .. } => max >= REACH,
				start => matches!(start, moq_net::track::Start::Time(_)),
			})
	};
	assert!(observing());
	let since = Instant::now();
	write(2);
	write(4);
	let next = kio::clock::timeout(REACH, async {
		let mut next = observer.changed(first).await?;
		while next.playhead.is_none_or(|head| head.end < 5 * PACKET_DURATION) {
			next = observer.changed(next).await?;
		}
		Some(next)
	})
	.await
	.expect("still waiting at the observation window")
	.unwrap();
	assert!(next.playhead.unwrap().end >= 5 * PACKET_DURATION);
	assert!(observing());
	assert!(since.elapsed() <= budget, "waited {:?} for {budget:?}", since.elapsed());
	control.retire();
	task.await.unwrap().unwrap();
}

#[tokio::test(start_paused = true)]
async fn a_live_join_ignores_media_behind_the_video_clock() {
	join_behind_the_clock(decode::Start::Latest, Duration::ZERO).await;
}

/// A join reaching back by the lookahead plays none of it that a running clock already passed.
#[tokio::test(start_paused = true)]
async fn a_lookahead_join_ignores_media_behind_the_video_clock() {
	join_behind_the_clock(decode::Start::Oldest, Duration::from_secs(30)).await;
}

async fn join_behind_the_clock(start: decode::Start, lookahead: Duration) {
	let broadcast = moq_net::broadcast::Info::new().produce();
	let track = broadcast
		.create_track("audio", hang::container::track_info(hang::catalog::PRIORITY.audio))
		.unwrap();
	let mut producer = moq_mux::container::Producer::new(track, Wire::legacy(moq_mux::container::Kind::Audio));
	producer.write(packet(0, 0.25)).unwrap();
	let mut options = decode::Options::new();
	options.start = start;
	options.delay.max = Some(REACH.max(lookahead));
	let consumer = decode::Consumer::new(
		&broadcast.consume(),
		&AudioConfig::new(AudioCodec::Pcm, SAMPLE_RATE, 1),
		"audio",
		options,
	)
	.await
	.unwrap();
	let recorder = Recorder::default();
	let clock = sync::Producer::new(MIN_LATENCY).with_lookahead(lookahead);
	let video = clock.track(moq_mux::container::Kind::Video);
	video.received(packet(50, 0.).timestamp, Instant::now());
	let playback = playout(consumer, &recorder, clock, MIN_LATENCY, DEFAULT_STRETCH, None, None);
	producer.write(packet(50, 0.5)).unwrap();
	let _finished = producer.finish().unwrap();
	playback.run().await.unwrap().sink.finish().await;
	let played = recorder.played();
	assert!(played.iter().all(|part| part.sample != 0.25));
	assert!(played.iter().any(|part| part.sample == 0.5));
}

#[tokio::test(start_paused = true)]
async fn a_live_join_can_drain_after_its_broadcast_closes() {
	let broadcast = moq_net::broadcast::Info::new().produce();
	let mut track = broadcast
		.create_track("audio", hang::container::track_info(hang::catalog::PRIORITY.audio))
		.unwrap();
	let source = broadcast.consume();
	let catalog = AudioConfig::new(AudioCodec::Pcm, SAMPLE_RATE, 1);
	let mut options = decode::Options::new();
	options.start = decode::Start::Latest;
	options.delay.max = Some(REACH);
	let mut opening = std::pin::pin!(decode::Consumer::new(&source, &catalog, "audio", options));
	tokio::select! {
		biased;
		_ = &mut opening => panic!("joined before the live edge"),
		_ = track.subscription_changed() => {}
	}
	broadcast.close();
	let mut producer = moq_mux::container::Producer::new(track, Wire::legacy(moq_mux::container::Kind::Audio));
	producer.write(packet(0, 0.25)).unwrap();
	let _finished = producer.finish().unwrap();
	let mut consumer = opening.await.unwrap();
	consumer.skip_after(DEFAULT_STRETCH);
	assert!(matches!(consumer.read().await.unwrap(), Some(decode::Read::Frame(_))));
}

#[tokio::test(start_paused = true)]
async fn zero_stretch_keeps_the_live_join_before_the_clock_is_set() {
	let broadcast = moq_net::broadcast::Info::new().produce();
	let track = broadcast
		.create_track("audio", hang::container::track_info(hang::catalog::PRIORITY.audio))
		.unwrap();
	let mut producer = moq_mux::container::Producer::new(track, Wire::legacy(moq_mux::container::Kind::Audio));
	for index in 0..4 {
		producer
			.write(packet(index, if index == 0 { 0.25 } else { 0.5 }))
			.unwrap();
	}
	let mut options = decode::Options::new();
	options.start = decode::Start::Latest;
	options.delay.max = Some(REACH);
	let consumer = decode::Consumer::new(
		&broadcast.consume(),
		&AudioConfig::new(AudioCodec::Pcm, SAMPLE_RATE, 1),
		"audio",
		options,
	)
	.await
	.unwrap();
	let _finished = producer.finish().unwrap();
	let recorder = Recorder::default();
	let playback = playout(
		consumer,
		&recorder,
		sync::Producer::new(Duration::ZERO),
		MIN_LATENCY,
		Duration::ZERO,
		None,
		None,
	);
	playback.run().await.unwrap().sink.finish().await;
	assert!(recorder.played().iter().any(|part| part.sample == 0.25));
}

#[tokio::test(start_paused = true)]
async fn a_hole_past_the_pcm_budget_keeps_the_sink() {
	let broadcast = moq_net::broadcast::Info::new().produce();
	let track = broadcast
		.create_track("audio", hang::container::track_info(hang::catalog::PRIORITY.audio))
		.unwrap();
	let mut producer = moq_mux::container::Producer::new(track, Wire::legacy(moq_mux::container::Kind::Audio));
	let mut options = decode::Options::new();
	options.delay.max = Some(REACH);
	let consumer = decode::Consumer::new(
		&broadcast.consume(),
		&AudioConfig::new(AudioCodec::Pcm, SAMPLE_RATE, 1),
		"audio",
		options,
	)
	.await
	.unwrap();
	let recorder = Recorder::default();
	let playback = playout(
		consumer,
		&recorder,
		sync::Producer::new(MIN_LATENCY),
		MIN_LATENCY,
		Duration::ZERO,
		None,
		None,
	);
	let observer = playback.observe();
	let task = tokio::spawn(playback.run());
	producer.write(packet(0, 0.25)).unwrap();
	observer.changed(observer.observation()).await.unwrap();
	// A 100 ms gap exceeds the 50 ms decoded budget but fits the ring.
	producer.write(packet(6, 0.5)).unwrap();
	let _finished = producer.finish().unwrap();
	task.await.unwrap().unwrap().sink.finish().await;
	assert_eq!(recorder.latencies().len(), 1);
	assert!(recorder.played().iter().any(|part| part.sample == 0.5));
}

async fn live_pcm(
	min: Duration,
	max: Duration,
	estimate: bool,
) -> (
	moq_mux::container::Producer<Wire>,
	decode::Consumer,
	moq_net::broadcast::Producer,
) {
	let broadcast = moq_net::broadcast::Info::new().produce();
	let track = broadcast
		.create_track("audio", hang::container::track_info(hang::catalog::PRIORITY.audio))
		.unwrap();
	let producer = moq_mux::container::Producer::new(track, Wire::legacy(moq_mux::container::Kind::Audio));
	let mut options = crate::decode::Options::new();
	options.delay = crate::decode::Delay {
		min: Some(min),
		max: Some(max),
	};
	options.estimate = estimate;
	options.output.format = crate::Format::F32;
	let consumer = crate::decode::Consumer::new(
		&broadcast.consume(),
		&AudioConfig::new(AudioCodec::Pcm, SAMPLE_RATE, 1),
		"audio",
		options,
	)
	.await
	.unwrap();
	(producer, consumer, broadcast)
}

#[tokio::test(start_paused = true)]
async fn lookahead_plays_every_packet_at_media_pace() {
	let latency = Duration::from_millis(200);
	let (mut producer, consumer, _broadcast) = live_pcm(latency, latency, false).await;
	let recorder = Recorder::default();
	let config = Config {
		latency,
		lookahead: Duration::from_secs(30),
		..Default::default()
	};
	let playback = Playout::new(consumer, sync::Producer::new(latency), recorder.clone(), config).unwrap();
	let task = tokio::spawn(async move {
		playback.run().await.unwrap().sink.finish().await;
	});
	let start = Instant::now();
	for index in 0..400 {
		kio::clock::sleep_until(start.saturating_add(Duration::from_micros(3750 * index))).await;
		producer.write(packet(index, (index + 1) as f32)).unwrap();
	}
	let _finished = producer.finish().unwrap();
	task.await.unwrap();
	let played = recorder.played();
	let mut packets = played.iter().filter(|part| part.sample != 0.0);
	for index in 0..400 {
		let part = packets.next().unwrap();
		assert_eq!(part.sample, (index + 1) as f32);
		assert_eq!(part.to - part.from, PACKET_DURATION);
		assert!(part.to - part.written <= latency.max(DEFAULT_STRETCH) + PACKET_DURATION);
		assert_eq!(part.from - start, latency + PACKET_DURATION * index);
	}
	assert!(packets.next().is_none());
}

#[tokio::test(start_paused = true)]
async fn a_draining_bluetooth_tail_keeps_its_delay_until_the_replacement_takes_over() {
	let delay = Duration::from_millis(100);
	let output = Duration::from_millis(250);
	let clock = sync::Producer::new(delay);
	let video = clock.track(moq_mux::container::Kind::Video);
	video.received(moq_net::Timestamp::ZERO, Instant::now());
	let reader = clock.consume();
	let (mut producer, consumer, _broadcast) = live_pcm(delay, REACH, true).await;
	let mut recorder = Recorder::default();
	recorder.output = Some(output);
	let playback = Playout::new(consumer, clock.clone(), recorder, Config::default()).unwrap();
	let task = tokio::spawn(playback.run());
	for i in 0..20 {
		producer.write(packet(i, 0.25)).unwrap();
		kio::clock::sleep(PACKET_DURATION).await;
	}
	let held = reader.delay();
	assert!(held >= output);
	let _finished = producer.finish().unwrap();
	let (next, seen) = {
		let tail = task.await.unwrap().unwrap();
		assert!(!tail.sink.buffered().is_zero());
		assert_eq!(reader.delay(), held);
		let next = clock.track(moq_mux::container::Kind::Audio);
		let seen = reader.video();
		next.set_estimated_delay(
			sync::Delay {
				network: held - output,
				extra: output,
			},
			output,
			Instant::now(),
		);
		tail.sink.finish().await;
		(next, seen)
	};
	assert_eq!(reader.video(), seen);
	drop(next);
	assert_eq!(reader.delay(), delay);
}

/// Whether video eases onto a delay past the stretch bound, `stalled` after audio's last packet.
async fn eases_after<O>(output: O, mut bus: Option<crate::bus::Driver>, stalled: Duration) -> bool
where
	O: Output<Sink: Send> + Send + 'static,
{
	let delay = Duration::from_millis(100);
	let clock = sync::Producer::new(delay);
	let reader = clock.consume();
	let (mut producer, consumer, _broadcast) = live_pcm(delay, delay, true).await;
	let config = Config {
		latency: delay,
		..Default::default()
	};
	let playback = Playout::new(consumer, clock.clone(), output, config).unwrap();
	let task = tokio::spawn(async move { playback.run().await.map(|_| ()) });
	let video = clock.track(moq_mux::container::Kind::Video);
	video.received(moq_net::Timestamp::ZERO, Instant::now());

	let steps = 100 + stalled.as_millis() as u64 / 10;
	for step in 0..steps {
		if step % 2 == 0 && step < 100 {
			producer.write(packet(step / 2, 0.25)).unwrap();
		}
		kio::clock::sleep(Duration::from_millis(10)).await;
		if let Some(bus) = &mut bus {
			bus.advance(480);
		}
	}
	let network = reader.delay() + DEFAULT_STRETCH + Duration::from_millis(100);
	let extra = Duration::ZERO;
	video.set_estimated_delay(sync::Delay { network, extra }, extra, Instant::now());
	assert!(!task.is_finished());
	task.abort();
	let next = moq_net::Timestamp::from_millis(steps * 10).unwrap();
	reader.video().due(next) < reader.due(next)
}

#[tokio::test(start_paused = true)]
async fn a_stalled_speaker_or_mix_lets_the_picture_ease() {
	let (sounding, dry) = (Duration::ZERO, Duration::from_millis(400));
	assert!(!eases_after(Recorder::default(), None, sounding).await);
	assert!(eases_after(Recorder::default(), None, dry).await);
	for (stalled, eases) in [(sounding, false), (dry, true)] {
		let (bus, driver) = crate::bus::Bus::new(crate::bus::Config::default()).unwrap();
		let mix = Mix::new(bus, crate::bus::Strip::default(), Instant::now());
		assert_eq!(eases_after(mix, Some(driver), stalled).await, eases);
	}
}

#[tokio::test(start_paused = true)]
async fn a_draining_tail_releases_the_old_broadcast_timeline() {
	let clock = sync::Producer::new(MIN_LATENCY);
	let (mut producer, consumer, _broadcast) = live_pcm(MIN_LATENCY, REACH, true).await;
	let mut recorder = Recorder::default();
	recorder.output = Some(Duration::from_millis(250));
	let playback = Playout::new(consumer, clock.clone(), recorder, Config::default()).unwrap();
	let task = tokio::spawn(playback.run());
	for i in 500..510 {
		producer.write(packet(i, 0.25)).unwrap();
		kio::clock::sleep(PACKET_DURATION).await;
	}
	let reader = clock.consume();
	let queued = moq_net::Timestamp::from_millis(10_200).unwrap();
	let due = (reader.due(queued), reader.video().due(queued));
	assert!(due.1.expect("audio anchored") < due.0.expect("audio anchored"));
	let _finished = producer.finish().unwrap();
	let tail = task.await.unwrap().unwrap();
	assert!(!tail.sink.buffered().is_zero());
	assert_eq!((reader.due(queued), reader.video().due(queued)), due);
	assert!(reader.delay() >= Duration::from_millis(250));
	let next = clock.track(moq_mux::container::Kind::Audio);
	let now = Instant::now();
	next.received(moq_net::Timestamp::ZERO, now);
	assert_eq!(reader.due(moq_net::Timestamp::ZERO), now.checked_add(reader.delay()));
	tail.sink.finish().await;
}

/// What one broadcast's audio and video did on a device whose latency changed under them.
struct Lipsync {
	/// How far the media sounding trails the clock's target, which video eases onto, in ms, by
	/// when it sounded after the start.
	skew: Vec<(Duration, i64)>,
	/// How long after the start each new picture went up.
	pictures: Vec<Duration>,
	/// How far the clock's delay rose at most past what video alone asked for.
	rise: Duration,
}

impl Lipsync {
	/// The furthest the speaker strayed from the pictures while `range` played.
	fn worst(&self, range: std::ops::Range<Duration>) -> Duration {
		let skews = self.skew.iter().filter(|(at, _)| range.contains(at));
		let worst = skews.map(|(_, skew)| skew.unsigned_abs()).max();
		Duration::from_millis(worst.expect("audio sounded"))
	}

	/// The longest a picture stood while `range` played.
	fn longest(&self, range: std::ops::Range<Duration>) -> Duration {
		let gaps = self.pictures.windows(2).filter(|pair| range.contains(&pair[1]));
		gaps.map(|pair| pair[1] - pair[0]).max().expect("pictures went up")
	}
}

const LIPSYNC_SECS: u64 = 16;
const PICTURE_DURATION: Duration = Duration::from_millis(40);
const SPEAKER: Duration = Duration::from_millis(10);
/// The longest a picture stands at the 90% speed that absorbs a rise, seen once per device period.
const EASED: Duration = Duration::from_micros(40_000 * 10 / 9 + 10_000);

/// Play a live broadcast's audio, joined at `join`, beside its video. The device's latency moves
/// as `delays` says, and each packet arrives as late as `late` says.
async fn lipsync(join: Duration, delays: &[(Duration, Duration)], late: impl Fn(Duration) -> Duration) -> Lipsync {
	let broadcast = moq_net::broadcast::Info::new().produce();
	let track = broadcast
		.create_track("audio", hang::container::track_info(hang::catalog::PRIORITY.audio))
		.unwrap();
	let mut producer = moq_mux::container::Producer::new(track, Wire::legacy(moq_mux::container::Kind::Audio));
	let clock = sync::Producer::new(MIN_LATENCY);
	let presentation = clock.consume();
	let video = clock.track(moq_mux::container::Kind::Video);
	video.set_delay(sync::Delay {
		network: MIN_LATENCY,
		extra: Duration::ZERO,
	});
	let device = Device::new(SPEAKER);
	let start = Instant::now();
	// Each packet carries its own level, which says what part of the timeline sounds.
	let level = |index: u64| 0.1 + index as f32 / 2000.0;
	let source = broadcast.consume();
	let mut task = None;
	let (mut sent, mut pictures) = (0, std::collections::VecDeque::new());
	let (mut shown, mut clocked) = (Vec::new(), Vec::new());
	let mut rise = Duration::ZERO;
	let ticks = LIPSYNC_SECS * 1000 / PERIOD.as_millis() as u64;
	for tick in 0..ticks {
		let now = PERIOD * tick as u32;
		kio::clock::sleep_until(start.saturating_add(now)).await;
		if let Some((_, delay)) = delays.iter().rev().find(|(at, _)| *at <= now) {
			device.set_delay(*delay);
		}
		loop {
			let at = PACKET_DURATION * sent as u32;
			if at + late(at) > now {
				break;
			}
			producer.write(packet(sent, level(sent))).unwrap();
			if at.as_millis().is_multiple_of(PICTURE_DURATION.as_millis()) {
				let timestamp = packet(sent, 0.0).timestamp;
				video.received(timestamp, Instant::now());
				pictures.push_back(timestamp);
			}
			sent += 1;
		}
		if task.is_none() && now >= join {
			let mut options = decode::Options::new();
			options.start = decode::Start::Latest;
			options.delay.max = Some(REACH);
			let config = AudioConfig::new(AudioCodec::Pcm, SAMPLE_RATE, 1);
			let consumer = decode::Consumer::new(&source, &config, "audio", options).await.unwrap();
			let playout = Playout::new(consumer, clock.clone(), device.clone(), Config::default()).unwrap();
			task = Some(tokio::spawn(playout.run()));
		}
		// The playout runs on what just landed before the device takes its period.
		for _ in 0..8 {
			tokio::task::yield_now().await;
		}
		device.read();
		clocked.push(presentation.position(Instant::now()));
		rise = rise.max(presentation.delay().saturating_sub(MIN_LATENCY));
		if let Some(index) = presentation.present_video(pictures.iter().copied(), Instant::now()) {
			pictures.drain(..=index);
			shown.push(now);
		}
	}
	task.expect("joined").abort();
	let skew = device.heard().into_iter().filter(|(_, sample)| *sample > 0.09);
	let skew = skew.filter_map(|(at, sample)| {
		let at = at - start;
		let clock = (*clocked.get((at.as_millis() / PERIOD.as_millis()) as usize)?)?;
		let media = (f64::from(sample) - 0.1) * 2000.0 * PACKET_DURATION.as_millis() as f64;
		Some((at, clock.as_millis() as i64 - media.round() as i64))
	});
	Lipsync {
		skew: skew.collect(),
		pictures: shown,
		rise,
	}
}

/// How closely the speaker is known to follow the clock: a packet's level says where in 20 ms the
/// media is, a device period says when in 10 ms it sounded, and the ring leaves alone what is
/// less than one 30 ms stretch window off.
const IN_SYNC: Duration = Duration::from_millis(60);
/// What A2DP headsets take to sound what they are sent.
const BLUETOOTH: [Duration; 3] = [
	Duration::from_millis(200),
	Duration::from_millis(250),
	Duration::from_millis(300),
];
const END: Duration = Duration::from_secs(LIPSYNC_SECS);
/// When the change under test happens, once playback has settled.
const CHANGE: Duration = Duration::from_secs(4);

/// Host time passes between making a device and opening its ring while a paused clock stands
/// still, and the ring's clock starts at zero only when it opens.
#[tokio::test(start_paused = true)]
async fn a_device_anchors_its_clock_when_its_ring_opens() {
	let before = Instant::now();
	kio::clock::sleep(PERIOD).await;
	let mut device = Device::new(SPEAKER);
	let opening = crate::ring::host();
	let sink = device.sink(Stream::new(SAMPLE_RATE, crate::Layout::Mono)).unwrap();
	let opened = sink.anchor.host(Instant::now());
	assert!(opened >= opening, "the device's clock predates its ring");
	// What was due before the ring opened stays as far in the past.
	assert_eq!(opened - sink.anchor.host(before), PERIOD);
}

/// Audio joining live video on a headset, as unmuting does, sounds on the clock from its first
/// packet. The picture never holds: it slows to 90% speed until it has absorbed the rise.
#[tokio::test(start_paused = true)]
async fn a_cold_join_on_a_bluetooth_output_sounds_in_sync() {
	for latency in BLUETOOTH {
		let row = lipsync(CHANGE, &[(Duration::ZERO, latency)], |_| Duration::ZERO).await;
		let (first, _) = row.skew[0];
		assert!(first >= CHANGE + latency, "{latency:?}: sounded at {first:?}");
		assert!(
			row.worst(CHANGE..END) <= IN_SYNC,
			"{latency:?}: {:?}",
			row.worst(CHANGE..END)
		);
		let held = row.longest(CHANGE..END);
		assert!(held <= EASED, "{latency:?}: held {held:?}");
		assert_eq!(row.longest(CHANGE + row.rise * 10..END), PICTURE_DURATION);
	}
}

/// Playing audio moved to a headset takes the picture with it: it holds once, for the time the
/// sound itself is late, and the two carry on together.
#[tokio::test(start_paused = true)]
async fn audio_moved_to_a_bluetooth_output_takes_the_picture_with_it() {
	for latency in BLUETOOTH {
		let row = lipsync(Duration::ZERO, &[(CHANGE, latency)], |_| Duration::ZERO).await;
		assert!(row.worst(Duration::ZERO..CHANGE) <= IN_SYNC);
		let held = row.longest(CHANGE..END);
		assert!(
			held <= latency + PICTURE_DURATION + PERIOD,
			"{latency:?}: held {held:?}"
		);
		let after = CHANGE + latency;
		assert!(
			row.worst(after..END) <= IN_SYNC,
			"{latency:?}: {:?}",
			row.worst(after..END)
		);
		assert!(row.longest(after + PICTURE_DURATION..END) <= PICTURE_DURATION + PERIOD);
	}
}

/// Audio moved off a headset holds the clock for the peak's window, then both return to the live
/// edge. Each move is off by the latency at most, which the 10% stretch makes up at a tenth of it.
#[tokio::test(start_paused = true)]
async fn audio_moved_off_a_bluetooth_output_returns_to_sync() {
	for latency in BLUETOOTH {
		let row = lipsync(Duration::ZERO, &[(Duration::ZERO, latency), (CHANGE, SPEAKER)], |_| {
			Duration::ZERO
		})
		.await;
		let glide = latency * 10;
		let expired = CHANGE + OUTPUT_WINDOW;
		for range in [
			Duration::from_secs(1)..CHANGE - latency,
			CHANGE + glide..expired,
			expired + glide..END,
		] {
			let worst = row.worst(range.clone());
			assert!(worst <= IN_SYNC, "{latency:?}: {worst:?} in {range:?}");
		}
		assert!(row.longest(CHANGE..END) <= PICTURE_DURATION + PERIOD);
	}
}

/// A path that starts delivering in bursts raises the target under a headset. Nothing about the
/// device changed, so the speaker stretches onto it and the picture eases.
#[tokio::test(start_paused = true)]
async fn a_network_rise_under_bluetooth_keeps_the_picture_with_the_speaker() {
	const BURST: u64 = 120;
	let burst = |at: Duration| {
		let into = if at < CHANGE { 0 } else { at.as_millis() as u64 % BURST };
		Duration::from_millis((BURST - into) % BURST)
	};
	let row = lipsync(Duration::ZERO, &[(Duration::ZERO, BLUETOOTH[1])], burst).await;
	assert!(
		row.worst(Duration::from_secs(1)..END) <= IN_SYNC,
		"{:?}",
		row.worst(Duration::from_secs(1)..END)
	);
	let held = row.longest(CHANGE..END);
	assert!(held > PICTURE_DURATION, "the bursts never raised the target");
	assert!(held <= EASED, "held {held:?}");
}
