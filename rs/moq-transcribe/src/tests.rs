//! End-to-end tests over an in-process source, with the fake backend standing in for Deepgram.

use std::sync::atomic::Ordering;
use std::time::Duration;

use bytes::{BufMut, BytesMut};
use moq_net::track::{Range, Start, Subscription};

use super::*;
use crate::backend::fake;

/// Sample rate of the test source.
const RATE: u32 = 16_000;
/// Each source packet, and group, plays this long.
const PACKET: u64 = 100_000;

/// A live source broadcast with one mono PCM audio rendition.
struct Source {
	broadcast: moq_net::broadcast::Producer,
	_catalog: moq_mux::catalog::Producer,
	track: moq_net::track::Producer,
	/// Where the next packet starts, in microseconds.
	at: u64,
}

impl Source {
	fn new() -> Self {
		let mut broadcast = moq_net::broadcast::Info::default().produce();
		let mut catalog = moq_mux::catalog::Producer::new(&mut broadcast, moq_mux::catalog::Config::default()).unwrap();
		let track = broadcast
			.create_track("audio", hang::container::track_info(hang::catalog::PRIORITY.audio))
			.unwrap();
		{
			let mut guard = catalog.modify(None).unwrap();
			let config = hang::catalog::AudioConfig::new(hang::catalog::AudioCodec::Pcm, RATE, 1);
			guard.audio.insert("audio", config).unwrap();
		}
		Self {
			broadcast,
			_catalog: catalog,
			track,
			at: 0,
		}
	}

	/// Publish `packets` packets of speech when `loud`, or of silence, one group each.
	fn publish(&mut self, packets: u64, loud: bool) {
		for _ in 0..packets {
			let group = self.append(loud);
			group.finish_at(self.at + PACKET).unwrap();
			self.at += PACKET;
		}
	}

	/// Publish a group of two packets of speech, aborted once its first is read: the second is
	/// lost, as in a reset mid-read.
	async fn abort(&mut self) {
		let group = self.append(true);
		kio::clock::sleep(Duration::from_millis(10)).await;
		group.abort();
		self.at += 2 * PACKET;
	}

	/// Append a group holding one packet, at `at`.
	fn append(&mut self, loud: bool) -> moq_net::group::Producer {
		let samples = (RATE as u64 * PACKET / 1_000_000) as usize;
		let level = if loud { 0.5f32 } else { 0.0 };
		let mut pcm = BytesMut::with_capacity(samples * 4);
		for _ in 0..samples {
			pcm.put_f32_le(level);
		}
		let timestamp = moq_net::Timestamp::from_micros(self.at).unwrap();
		let mut buf = BytesMut::new();
		hang::container::Frame {
			timestamp,
			payload: pcm.freeze(),
		}
		.encode(&mut buf)
		.unwrap();
		self.track
			.append_group(moq_net::frame::Frame::new(timestamp, buf.freeze()))
			.unwrap()
	}

	/// Drop the next `packets` packets: the source no longer has them.
	fn drop(&mut self, packets: u64) {
		let end = self.at + packets * PACKET;
		self.track.requests().drop_groups(self.at..end).unwrap();
		self.at = end;
	}
}

/// A transcriber over `source` with the fake backend, its output, and the backend's counters.
fn transcriber(
	source: &Source,
	config: impl FnOnce(&mut Config),
) -> (Transcriber, moq_net::broadcast::Producer, fake::Backend) {
	let output = moq_net::broadcast::Info::default().produce();
	let fake = fake::Backend::default();
	let mut settings = Config::new(deepgram::Config::new("unused"));
	config(&mut settings);
	let transcriber = Transcriber::with_backend(
		source.broadcast.consume(),
		output.clone(),
		settings,
		backend::Backend::Fake(fake.clone()),
	)
	.unwrap();
	(transcriber, output, fake)
}

/// One transcript frame: its timestamp in microseconds and its segment.
fn segment(frame: moq_net::frame::Frame) -> (u64, serde_json::Value) {
	let frame = hang::container::Frame::decode(frame.payload).unwrap();
	(
		frame.timestamp.as_micros().unwrap() as u64,
		serde_json::from_slice(&frame.payload).unwrap(),
	)
}

/// Every frame of `group`, until it ends.
async fn frames(group: &mut moq_net::group::Consumer) -> Vec<(u64, serde_json::Value)> {
	let mut frames = Vec::new();
	while let Some(frame) = group.read_frame().await.unwrap() {
		frames.push(segment(frame));
	}
	frames
}

/// Wait until `catalog` lists the transcript, returning its entry.
async fn transcript_entry(output: &moq_net::broadcast::Producer) -> hang::catalog::TextConfig {
	let track = output.consume().track(hang::Catalog::DEFAULT_NAME).unwrap();
	let mut catalogs = moq_mux::catalog::Consumer::<()>::hang(track);
	loop {
		let snapshot = catalogs.next().await.unwrap().expect("a catalog");
		if let Some(entry) = snapshot.value.text.renditions.get(catalog::TRACK) {
			return entry.clone();
		}
	}
}

#[tokio::test(start_paused = true)]
async fn the_catalog_lists_a_generated_caption_rendition_beside_the_source() {
	let source = Source::new();
	let (transcriber, output, fake) = transcriber(&source, |config| {
		config.source = Some(moq_net::path::Relative::new(".").unwrap());
	});
	tokio::spawn(transcriber.run());

	let entry = transcript_entry(&output).await;
	assert_eq!(entry.format, hang::catalog::TextFormat::Transcript);
	assert_eq!(entry.role, hang::catalog::TextRole::Caption);
	assert_eq!(entry.label.as_deref(), Some("Auto-generated"));

	let track = output.consume().track(hang::Catalog::DEFAULT_NAME).unwrap();
	let snapshot = moq_mux::catalog::Consumer::<()>::hang(track)
		.next()
		.await
		.unwrap()
		.unwrap();
	let audio = &snapshot.value.audio.renditions["audio"];
	assert_eq!(audio.broadcast, Some(moq_net::path::Relative::new(".").unwrap()));

	// A catalog alone transcribes nothing.
	assert_eq!(fake.opened.load(Ordering::SeqCst), 0);
}

#[tokio::test(start_paused = true)]
async fn a_live_subscriber_gets_one_group_per_utterance_until_it_leaves() {
	let mut source = Source::new();
	let (transcriber, output, fake) = transcriber(&source, |_| {});
	tokio::spawn(transcriber.run());
	transcript_entry(&output).await;
	source.publish(5, false);

	let mut subscriber = output
		.consume()
		.track(catalog::TRACK)
		.unwrap()
		.subscribe(None)
		.await
		.unwrap();
	// The session opens once a subscriber reaches the live edge; give it the newest group.
	while fake.opened.load(Ordering::SeqCst) == 0 {
		kio::clock::sleep(Duration::from_millis(10)).await;
		source.publish(1, false);
	}

	let speech = source.at;
	source.publish(12, true);
	source.publish(12, false);

	let mut group = subscriber.recv_group().await.unwrap().expect("an utterance");
	let frames = frames(&mut group).await;
	// The group starts with the speech, and its first frame carries that key.
	assert_eq!(group.start, speech);
	assert_eq!(frames[0].0, speech);
	assert_eq!(frames[0].1["id"], 0);
	assert_eq!(frames[0].1["final"], false);
	assert_eq!(frames[0].1["start"], speech as f64 / 1e6);
	// Twelve words: two final segments of five, then the last two finalized at the pause.
	let finals: Vec<_> = frames.iter().filter(|(_, segment)| segment["final"] == true).collect();
	assert_eq!(finals.len(), 3);
	assert_eq!(finals[2].1["text"], "w10 w11");
	assert_eq!(finals.last().unwrap().1["end"], (speech + 12 * PACKET) as f64 / 1e6);
	// Every revision is self-contained, and no segment ends before it starts.
	for (_, segment) in &frames {
		assert!(segment["end"].as_f64() >= segment["start"].as_f64());
	}

	// The last subscriber leaving ends the session.
	drop(group);
	drop(subscriber);
	while fake.open.load(Ordering::SeqCst) != 0 {
		kio::clock::sleep(Duration::from_millis(10)).await;
		source.publish(1, false);
	}
	assert_eq!(fake.opened.load(Ordering::SeqCst), 1);
}

#[tokio::test(start_paused = true)]
async fn speech_after_a_pause_in_delivery_starts_a_new_group() {
	let mut source = Source::new();
	let (transcriber, output, fake) = transcriber(&source, |_| {});
	tokio::spawn(transcriber.run());
	transcript_entry(&output).await;
	source.publish(5, false);

	let mut subscriber = output
		.consume()
		.track(catalog::TRACK)
		.unwrap()
		.subscribe(Subscription::default().with_ranges([Range::from(Start::Live {
			min: Some(Duration::ZERO),
			max: Some(hang::container::MAX_AGE),
		})]))
		.await
		.unwrap();
	while fake.opened.load(Ordering::SeqCst) == 0 {
		kio::clock::sleep(Duration::from_millis(10)).await;
		source.publish(1, false);
	}

	// Five words end in a final segment, then the source sends nothing for a while: the backend
	// hears no pause in audio it was never sent, so no utterance end comes.
	let first = source.at;
	source.publish(5, true);
	kio::clock::sleep(Duration::from_secs(4)).await;
	let second = source.at;
	source.publish(5, true);
	source.publish(12, false);

	let mut group = subscriber.recv_group().await.unwrap().expect("the first utterance");
	frames(&mut group).await;
	assert_eq!(group.start, first);
	let mut group = kio::clock::timeout(Duration::from_secs(10), subscriber.recv_group())
		.await
		.expect("a second group, not speech joining the first")
		.unwrap()
		.expect("the second utterance");
	let frames = frames(&mut group).await;
	assert_eq!(group.start, second);
	assert_eq!(frames[0].0, second);
}

/// Subscribe from the live edge on, receiving every group published after it in order.
async fn subscribe_live(output: &moq_net::broadcast::Producer) -> moq_net::track::Subscriber {
	let range = Range::from(Start::Live {
		min: Some(Duration::ZERO),
		max: Some(hang::container::MAX_AGE),
	})
	.with_order(moq_net::track::Order::Ascending);
	output
		.consume()
		.track(catalog::TRACK)
		.unwrap()
		.subscribe(Subscription::default().with_ranges([range]))
		.await
		.unwrap()
}

/// The text of every segment in `frames`, joined.
fn texts(frames: &[(u64, serde_json::Value)]) -> String {
	frames
		.iter()
		.map(|(_, segment)| segment["text"].as_str().unwrap())
		.collect::<Vec<_>>()
		.join("|")
}

#[tokio::test(start_paused = true)]
async fn a_late_finalize_answer_closes_the_utterance_before_the_pause() {
	let mut source = Source::new();
	let (transcriber, output, fake) = transcriber(&source, |_| {});
	tokio::spawn(transcriber.run());
	transcript_entry(&output).await;
	source.publish(5, false);

	let mut subscriber = subscribe_live(&output).await;
	while fake.opened.load(Ordering::SeqCst) == 0 {
		kio::clock::sleep(Duration::from_millis(10)).await;
		source.publish(1, false);
	}

	// Three words, their segment still revising, then the source sends nothing: the session asks
	// the backend to finalize, and audio resumes before the backend answers.
	let first = source.at;
	source.publish(3, true);
	kio::clock::sleep(Duration::from_millis(10)).await;
	fake.hold.store(true, Ordering::SeqCst);
	kio::clock::sleep(Duration::from_secs(4)).await;
	fake.hold.store(false, Ordering::SeqCst);
	let second = source.at;
	source.publish(5, true);
	source.publish(12, false);

	let mut group = subscriber.recv_group().await.unwrap().expect("the first utterance");
	let before = frames(&mut group).await;
	assert_eq!(group.start, first);
	assert_eq!(before.last().unwrap().1["text"], "w0 w1 w2");
	let mut group = kio::clock::timeout(Duration::from_secs(10), subscriber.recv_group())
		.await
		.expect("the second utterance")
		.unwrap()
		.expect("the second utterance");
	let after = frames(&mut group).await;
	assert_eq!(group.start, second);
	assert!(
		!texts(&after).contains("w2"),
		"the answer to the Finalize repeats in the next group: {}",
		texts(&after)
	);
}

/// Speak `words` words, lose five packets, then speak on: the backend hears it as continuous, but
/// the groups end at the lost audio. Returns the setup and where the lost audio starts.
async fn speak_across_lost_audio(words: u64) -> (Source, moq_net::broadcast::Producer, fake::Backend, u64) {
	let mut source = Source::new();
	let (transcriber, output, fake) = transcriber(&source, |_| {});
	tokio::spawn(transcriber.run());
	transcript_entry(&output).await;
	source.publish(5, false);

	let mut subscriber = subscribe_live(&output).await;
	while fake.opened.load(Ordering::SeqCst) == 0 {
		kio::clock::sleep(Duration::from_millis(10)).await;
		source.publish(1, false);
	}

	let first = source.at;
	source.publish(words, true);
	let skipped = source.at;
	source.drop(5);
	let second = source.at;
	source.publish(3, true);
	source.publish(12, false);

	let mut group = subscriber.recv_group().await.unwrap().expect("the first utterance");
	let before = frames(&mut group).await;
	assert_eq!(group.start, first);
	let spoken = (0..words).map(|word| format!("w{word}")).collect::<Vec<_>>().join(" ");
	assert!(texts(&before).ends_with(&spoken), "{}", texts(&before));
	assert_eq!(before.last().unwrap().1["end"], skipped as f64 / 1e6);
	let mut group = subscriber.recv_group().await.unwrap().expect("the second utterance");
	let after = frames(&mut group).await;
	assert_eq!(group.start, second);
	assert!(
		!texts(&after).contains(&format!("w{} ", words - 1)),
		"{}",
		texts(&after)
	);

	drop(group);
	drop(subscriber);
	while fake.open.load(Ordering::SeqCst) != 0 {
		kio::clock::sleep(Duration::from_millis(10)).await;
		source.publish(1, false);
	}
	(source, output, fake, skipped)
}

#[tokio::test(start_paused = true)]
async fn a_skip_while_a_segment_revises_ends_the_group_at_it() {
	speak_across_lost_audio(3).await;
}

#[tokio::test(start_paused = true)]
async fn a_skip_after_a_final_with_nothing_left_to_finalize_ends_the_group_at_it() {
	// The fake's segment is final at five words: the Finalize at the skip finds nothing to answer.
	speak_across_lost_audio(5).await;
}

#[tokio::test(start_paused = true)]
async fn speech_after_an_utterance_end_held_past_a_break_keeps_its_group() {
	// Codex round 5, finding 2: the utterance open at a break ends normally, but the backend's
	// answers lag the audio, so the next utterance's results arrive after the session crossed it.
	let mut source = Source::new();
	let (transcriber, output, fake) = transcriber(&source, |_| {});
	tokio::spawn(transcriber.run());
	transcript_entry(&output).await;
	source.publish(5, false);

	let mut subscriber = subscribe_live(&output).await;
	while fake.opened.load(Ordering::SeqCst) == 0 {
		kio::clock::sleep(Duration::from_millis(10)).await;
		source.publish(1, false);
	}

	let first = source.at;
	source.publish(5, true);
	kio::clock::sleep(Duration::from_millis(10)).await;
	fake.hold.store(true, Ordering::SeqCst);
	// The utterance ends in the pause, then more speech runs into lost audio.
	source.publish(10, false);
	let second = source.at;
	source.publish(3, true);
	let skipped = source.at;
	source.drop(5);
	let third = source.at;
	source.publish(3, true);
	kio::clock::sleep(Duration::from_millis(10)).await;
	fake.hold.store(false, Ordering::SeqCst);
	source.publish(12, false);

	let mut group = subscriber.recv_group().await.unwrap().expect("the first utterance");
	frames(&mut group).await;
	assert_eq!(group.start, first);
	let mut group = subscriber
		.recv_group()
		.await
		.unwrap()
		.expect("the utterance before the break");
	let before = frames(&mut group).await;
	assert_eq!(group.start, second, "the speech before the break is captioned");
	assert_eq!(before.last().unwrap().1["text"], "w5 w6 w7");
	assert_eq!(before.last().unwrap().1["end"], skipped as f64 / 1e6);
	let mut group = subscriber
		.recv_group()
		.await
		.unwrap()
		.expect("the utterance after the break");
	frames(&mut group).await;
	assert_eq!(group.start, third);
}

#[tokio::test(start_paused = true)]
async fn a_restarted_session_replays_no_speech_it_rereads() {
	// Codex round 5, finding 3: a session restarted before the source advances rereads its newest
	// group, which the session before already heard.
	let mut source = Source::new();
	let (transcriber, output, fake) = transcriber(&source, |_| {});
	tokio::spawn(transcriber.run());
	transcript_entry(&output).await;
	source.publish(5, false);

	let subscriber = subscribe_live(&output).await;
	while fake.opened.load(Ordering::SeqCst) == 0 {
		kio::clock::sleep(Duration::from_millis(10)).await;
		source.publish(1, false);
	}
	// Speech runs to the source's edge as the subscriber leaves.
	source.publish(5, true);
	let edge = source.at;
	kio::clock::sleep(Duration::from_millis(10)).await;
	drop(subscriber);
	while fake.open.load(Ordering::SeqCst) != 0 {
		kio::clock::sleep(Duration::from_millis(10)).await;
	}

	let mut subscriber = subscribe_live(&output).await;
	while fake.opened.load(Ordering::SeqCst) == 1 {
		kio::clock::sleep(Duration::from_millis(10)).await;
	}
	source.publish(12, false);
	let next = source.at;
	source.publish(5, true);
	source.publish(12, false);

	loop {
		let group = subscriber.recv_group().await.unwrap().expect("the next utterance");
		// The group the first session published may be delivered again; skip it.
		if group.start < edge {
			continue;
		}
		assert_eq!(group.start, next, "the reread speech opened a group");
		break;
	}
}

#[tokio::test(start_paused = true)]
async fn a_fill_across_two_breaks_before_any_answer_ends_a_group_at_each() {
	// Codex round 5, finding 1: a fill sends audio across two breaks before the backend answers.
	let mut source = Source::new();
	let (transcriber, output, fake) = transcriber(&source, |_| {});
	tokio::spawn(transcriber.run());
	transcript_entry(&output).await;

	source.publish(20, false);
	let first = source.at;
	source.publish(3, true);
	source.drop(5);
	// Five words end in a final segment: the Finalize at the next break finds nothing to answer.
	let second = source.at;
	source.publish(5, true);
	let gap = source.at;
	source.drop(5);
	let third = source.at;
	source.publish(3, true);
	source.publish(30, false);
	utter_live(&mut source, &output, &fake).await;

	// The backend answers nothing until the run closes.
	fake.hold.store(true, Ordering::SeqCst);
	let (start, after) = read_time(&output, third + PACKET).await;
	assert_eq!(start, third, "speech past the second break joined the group before it");
	assert!(!texts(&after).contains("w7"), "{}", texts(&after));
	fake.hold.store(false, Ordering::SeqCst);

	let opened = fake.opened.load(Ordering::SeqCst);
	let (start, between) = read_time(&output, second + PACKET).await;
	assert_eq!(start, second);
	assert_eq!(between.last().unwrap().1["end"], gap as f64 / 1e6);
	let (start, _) = read_time(&output, first + PACKET).await;
	assert_eq!(start, first);
	assert_eq!(
		fake.opened.load(Ordering::SeqCst),
		opened,
		"the run kept every group it heard"
	);
}

#[tokio::test(start_paused = true)]
async fn aborted_source_groups_are_a_gap_the_session_reads_past() {
	let mut source = Source::new();
	let (transcriber, output, fake) = transcriber(&source, |_| {});
	tokio::spawn(transcriber.run());
	transcript_entry(&output).await;
	source.publish(5, false);

	let mut subscriber = subscribe_live(&output).await;
	while fake.opened.load(Ordering::SeqCst) == 0 {
		kio::clock::sleep(Duration::from_millis(10)).await;
		source.publish(1, false);
	}

	let first = source.at;
	source.publish(3, true);
	let lost = source.at + PACKET;
	source.abort().await;
	let second = source.at;
	source.publish(3, true);
	source.publish(12, false);

	let mut group = subscriber.recv_group().await.unwrap().expect("the first utterance");
	let before = frames(&mut group).await;
	assert_eq!(group.start, first);
	assert_eq!(before.last().unwrap().1["end"], lost as f64 / 1e6);
	let mut group = subscriber.recv_group().await.unwrap().expect("the session went on");
	frames(&mut group).await;
	assert_eq!(group.start, second);
	assert_eq!(fake.opened.load(Ordering::SeqCst), 1);
}

#[tokio::test(start_paused = true)]
async fn a_time_start_into_a_pause_between_live_groups_is_answered() {
	let mut source = Source::new();
	let (transcriber, output, fake) = transcriber(&source, |_| {});
	tokio::spawn(transcriber.run());
	transcript_entry(&output).await;
	source.publish(5, false);

	let mut subscriber = subscribe_live(&output).await;
	while fake.opened.load(Ordering::SeqCst) == 0 {
		kio::clock::sleep(Duration::from_millis(10)).await;
		source.publish(1, false);
	}
	source.publish(5, true);
	let pause = source.at;
	source.publish(30, false);
	source.publish(5, true);
	source.publish(12, false);
	for _ in 0..2 {
		let mut group = subscriber.recv_group().await.unwrap().expect("an utterance");
		frames(&mut group).await;
	}

	// The live session still runs: what it heard answers the pause after the first group as
	// silence, not refused for a later reader.
	let time = pause + 10 * PACKET;
	let range = Range::from(Start::Time(time)).with_end(time);
	let mut reader = output
		.consume()
		.track(catalog::TRACK)
		.unwrap()
		.subscribe(Subscription::default().with_ranges([range]))
		.await
		.unwrap();
	let read = kio::clock::timeout(Duration::from_secs(30), reader.recv_group())
		.await
		.expect("an answer");
	assert!(matches!(read, Ok(None)), "answered as silence");
	assert_eq!(
		fake.opened.load(Ordering::SeqCst),
		1,
		"answered from what the live session heard"
	);
}

#[tokio::test(start_paused = true)]
async fn a_time_start_into_skipped_audio_is_refused() {
	let (_source, output, _fake, skipped) = speak_across_lost_audio(3).await;

	// Nothing heard the lost audio: a time start into it is refused for a later reader, not
	// answered as silence.
	let time = skipped + 2 * PACKET;
	let range = Range::from(Start::Time(time)).with_end(time);
	let mut reader = output
		.consume()
		.track(catalog::TRACK)
		.unwrap()
		.subscribe(Subscription::default().with_ranges([range]))
		.await
		.unwrap();
	let read = kio::clock::timeout(Duration::from_secs(30), reader.recv_group())
		.await
		.expect("an answer");
	assert!(read.is_err(), "refused, not answered as silence");
}

/// Subscribe live until one utterance is published, so the track holds a group: a time start
/// on a track holding none waits for one, as moq-net places a time among the groups held.
async fn utter_live(source: &mut Source, output: &moq_net::broadcast::Producer, fake: &fake::Backend) {
	let opened = fake.opened.load(Ordering::SeqCst);
	let mut subscriber = output
		.consume()
		.track(catalog::TRACK)
		.unwrap()
		.subscribe(None)
		.await
		.unwrap();
	while fake.opened.load(Ordering::SeqCst) == opened {
		kio::clock::sleep(Duration::from_millis(10)).await;
		source.publish(1, false);
	}
	source.publish(5, true);
	source.publish(12, false);
	let mut group = subscriber.recv_group().await.unwrap().expect("a live utterance");
	frames(&mut group).await;
	drop(subscriber);
	while fake.open.load(Ordering::SeqCst) != 0 {
		kio::clock::sleep(Duration::from_millis(10)).await;
		source.publish(1, false);
	}
}

/// Read the group containing `time` with a time start, returning its start and frames.
async fn read_time(output: &moq_net::broadcast::Producer, time: u64) -> (u64, Vec<(u64, serde_json::Value)>) {
	let range = Range::from(Start::Time(time)).with_end(time);
	let mut subscriber = output
		.consume()
		.track(catalog::TRACK)
		.unwrap()
		.subscribe(Subscription::default().with_ranges([range]))
		.await
		.unwrap();
	let mut group = subscriber.recv_group().await.unwrap().expect("the utterance");
	let frames = frames(&mut group).await;
	(group.start, frames)
}

#[tokio::test(start_paused = true)]
async fn a_time_start_transcribes_the_past_utterance_containing_it_once() {
	let mut source = Source::new();
	let (transcriber, output, fake) = transcriber(&source, |_| {});
	tokio::spawn(transcriber.run());
	transcript_entry(&output).await;

	// Two utterances in ten seconds of past audio, nobody listening.
	source.publish(20, false);
	source.publish(10, true);
	source.publish(30, false);
	source.publish(10, true);
	source.publish(30, false);
	assert_eq!(fake.opened.load(Ordering::SeqCst), 0);
	utter_live(&mut source, &output, &fake).await;
	assert_eq!(fake.opened.load(Ordering::SeqCst), 1);

	let (start, frames) = read_time(&output, 6_500_000).await;
	assert_eq!(start, 6_000_000);
	assert_eq!(frames[0].0, 6_000_000);
	let last = &frames.last().unwrap().1;
	assert_eq!((last["final"].as_bool(), last["end"].as_f64()), (Some(true), Some(7.0)));
	assert_eq!(fake.opened.load(Ordering::SeqCst), 2);

	// Asking again answers from what was published, transcribing nothing.
	let (again, repeat) = read_time(&output, 6_500_000).await;
	assert_eq!((again, repeat.len()), (start, frames.len()));
	// The run heard from its lead-in on, so the earlier utterance takes a run of its own, once.
	let (earlier, _) = read_time(&output, 2_500_000).await;
	assert_eq!(earlier, 2_000_000);
	assert_eq!(fake.opened.load(Ordering::SeqCst), 3, "a new run for the unheard span");
	let (_, _) = read_time(&output, 2_500_000).await;
	assert_eq!(fake.opened.load(Ordering::SeqCst), 3);
}

#[tokio::test(start_paused = true)]
async fn a_run_starting_mid_speech_keys_the_speech_at_its_lead_in() {
	let mut source = Source::new();
	let (transcriber, output, fake) = transcriber(&source, |_| {});
	tokio::spawn(transcriber.run());
	transcript_entry(&output).await;

	// Eight seconds of speech nobody heard live.
	source.publish(20, false);
	source.publish(80, true);
	source.publish(30, false);
	utter_live(&mut source, &output, &fake).await;

	// The lead-in starts inside a source group already under way with speech.
	let (start, frames) = read_time(&output, 8_050_000).await;
	assert_eq!(start, 8_050_000 - 3_000_000);
	assert_eq!(frames[0].0, start);
}

#[tokio::test(start_paused = true)]
async fn a_session_budget_holds_a_second_session_until_the_first_ends() {
	let mut source = Source::new();
	let sessions = Sessions::new(std::num::NonZeroUsize::MIN);
	let (first, first_output, fake) = transcriber(&source, |config| config.sessions = sessions.clone());
	let (second, second_output, second_fake) = transcriber(&source, |config| config.sessions = sessions.clone());
	tokio::spawn(first.run());
	tokio::spawn(second.run());
	transcript_entry(&first_output).await;
	transcript_entry(&second_output).await;
	source.publish(5, false);

	let a = first_output
		.consume()
		.track(catalog::TRACK)
		.unwrap()
		.subscribe(None)
		.await
		.unwrap();
	while fake.open.load(Ordering::SeqCst) == 0 {
		kio::clock::sleep(Duration::from_millis(10)).await;
		source.publish(1, false);
	}
	let b = second_output
		.consume()
		.track(catalog::TRACK)
		.unwrap()
		.subscribe(None)
		.await
		.unwrap();
	for _ in 0..20 {
		kio::clock::sleep(Duration::from_millis(10)).await;
		source.publish(1, false);
	}
	assert_eq!(second_fake.opened.load(Ordering::SeqCst), 0, "past the budget");

	drop(a);
	while second_fake.open.load(Ordering::SeqCst) == 0 {
		kio::clock::sleep(Duration::from_millis(10)).await;
		source.publish(1, false);
	}
	drop(b);
}

#[tokio::test(start_paused = true)]
async fn an_ending_source_finishes_the_transcript_with_its_last_utterance_whole() {
	let mut source = Source::new();
	let (transcriber, output, fake) = transcriber(&source, |_| {});
	let run = tokio::spawn(transcriber.run());
	transcript_entry(&output).await;
	source.publish(5, false);

	let mut subscriber = output
		.consume()
		.track(catalog::TRACK)
		.unwrap()
		.subscribe(None)
		.await
		.unwrap();
	while fake.opened.load(Ordering::SeqCst) == 0 {
		kio::clock::sleep(Duration::from_millis(10)).await;
		source.publish(1, false);
	}
	// The source ends mid-sentence, finishing its catalog right after its media, as an import
	// does, before the session read the last of the audio.
	let speech = source.at;
	source.publish(5, true);
	let _finished = source.track.finish().unwrap();
	source._catalog.finish().unwrap();

	let mut group = subscriber.recv_group().await.unwrap().expect("the utterance");
	let frames = frames(&mut group).await;
	assert_eq!(group.start, speech);
	let last = &frames.last().unwrap().1;
	assert_eq!(last["final"], true);
	assert_eq!(last["end"], (speech + 5 * PACKET) as f64 / 1e6);
	assert!(
		subscriber.recv_group().await.unwrap().is_none(),
		"the transcript finished"
	);
	run.await.unwrap().unwrap();
	assert_eq!(fake.open.load(Ordering::SeqCst), 0);
}

#[tokio::test(start_paused = true)]
async fn a_finished_rendition_alone_leaves_the_transcript_open() {
	let mut source = Source::new();
	let (transcriber, output, fake) = transcriber(&source, |_| {});
	tokio::spawn(transcriber.run());
	transcript_entry(&output).await;
	source.publish(5, false);

	let mut subscriber = output
		.consume()
		.track(catalog::TRACK)
		.unwrap()
		.subscribe(None)
		.await
		.unwrap();
	while fake.opened.load(Ordering::SeqCst) == 0 {
		kio::clock::sleep(Duration::from_millis(10)).await;
		source.publish(1, false);
	}
	source.publish(5, true);
	source.publish(12, false);
	// A rendition can be replaced while the broadcast goes on: its end ends the session only.
	let _finished = source.track.finish().unwrap();

	let mut group = subscriber.recv_group().await.unwrap().expect("the utterance");
	frames(&mut group).await;
	while fake.open.load(Ordering::SeqCst) != 0 {
		kio::clock::sleep(Duration::from_millis(10)).await;
	}
	kio::clock::sleep(Duration::from_secs(1)).await;
	assert_eq!(
		fake.opened.load(Ordering::SeqCst),
		1,
		"no session reopens on the finished rendition"
	);
	let next = kio::clock::timeout(Duration::from_secs(5), subscriber.recv_group()).await;
	assert!(next.is_err(), "the transcript stays open");
}

#[test]
fn a_config_without_a_key_is_refused() {
	let source = moq_net::broadcast::Info::default().produce();
	let output = moq_net::broadcast::Info::default().produce();
	let config = Config::new(deepgram::Config::new(""));
	assert!(matches!(
		Transcriber::new(source.consume(), output, config),
		Err(Error::MissingKey)
	));
}
