use std::time::Duration;

use hang::catalog::{Container as CatalogContainer, TextFormat};

use super::*;
use crate::catalog::hang::Wire;
use crate::container::{Container as _, Delay, Frame, Kind, test_util::Lazy};

/// A broadcast whose text tracks the tests write group by group.
struct Fixture {
	broadcast: moq_net::broadcast::Producer,
	catalog: crate::catalog::Producer,
}

impl Fixture {
	fn new() -> Self {
		Self::on(moq_net::broadcast::Info::new().produce())
	}

	fn on(mut broadcast: moq_net::broadcast::Producer) -> Self {
		let catalog = crate::catalog::Producer::new(&mut broadcast, crate::catalog::Config::default()).unwrap();
		Self { broadcast, catalog }
	}

	fn track(&self, name: &str) -> moq_net::track::Producer {
		let info = hang::container::track_info(hang::catalog::PRIORITY.audio);
		self.broadcast.create_track(name, info).unwrap()
	}

	/// List only the rendition `name`, reading `track`, from `at` on.
	fn list(&mut self, at: u64, name: &str, track: &str, format: TextFormat) {
		let mut config = TextConfig::new(format);
		config.container = CatalogContainer::Legacy;
		config.track = Some(track.into());
		self.edit(at, |renditions| {
			renditions.clear();
			renditions.insert(name.into(), config);
		});
	}

	fn edit(&mut self, at: u64, edit: impl FnOnce(&mut std::collections::BTreeMap<String, TextConfig>)) {
		let edit = |catalog: &mut hang::Catalog| edit(&mut catalog.text.renditions);
		self.catalog.mutate(edit, Timestamp::from_millis(at).unwrap()).unwrap();
	}

	async fn reader(&self, delay: Delay) -> Reader<crate::catalog::Consumer> {
		let source = crate::source::announced(&self.broadcast.consume()).await;
		let format = crate::catalog::CatalogFormat::Hang;
		let catalog = match delay.max {
			Some(_) => source.catalog::<()>(format).await.unwrap(),
			None => source.catalog_history(format).await.unwrap(),
		};
		Reader::new(source, catalog).with_delay(delay)
	}
}

/// Start a group of `track` holding `frames`, each at its milliseconds.
fn group(track: &moq_net::track::Producer, frames: &[(u64, &str)]) -> Lazy {
	let mut group = Lazy::creating(track, &track.requests());
	for (index, (at, text)) in frames.iter().enumerate() {
		let payload = bytes::Bytes::copy_from_slice(text.as_bytes());
		let frame = Frame::new(Timestamp::from_micros(at * 1000).unwrap(), payload).with_keyframe(index == 0);
		Wire::legacy(Kind::Data).write(&mut group.writer(), &[frame]).unwrap();
	}
	group
}

type Read = (u128, u128, String);

fn read(cue: Cue) -> Read {
	(cue.start.as_millis().unwrap(), cue.end.as_millis().unwrap(), cue.text)
}

/// The cues read until nothing more is ready, and whether the reader ended.
async fn drain<S: Stream>(reader: &mut Reader<S>) -> crate::Result<(Vec<Read>, bool)> {
	let mut cues = Vec::new();
	loop {
		let next = kio::wait(|waiter| reader.poll_next(waiter));
		match kio::clock::timeout(Duration::from_millis(1), next).await {
			Ok(Ok(Some(cue))) => cues.push(read(cue)),
			Ok(Ok(None)) => return Ok((cues, true)),
			Ok(Err(err)) => return Err(err),
			Err(_) => return Ok((cues, false)),
		}
	}
}

fn cues(expected: &[(u128, u128, &str)]) -> Vec<Read> {
	expected
		.iter()
		.map(|&(start, end, text)| (start, end, text.into()))
		.collect()
}

fn live() -> Delay {
	Delay::default().with_max(Duration::from_secs(60))
}

/// A `utf8` cue showing as a group is lost ends where its own group declared, and is dropped when
/// that group was the one lost or declared no end: never at the first cue past the loss.
#[tokio::test(start_paused = true)]
async fn a_held_cue_never_bridges_lost_media() {
	enum End {
		Declared,
		Plain,
		Aborted,
	}
	for (end, first) in [
		(End::Declared, Some((1000, 2000, "one"))),
		(End::Plain, None),
		(End::Aborted, None),
	] {
		let mut fixture = Fixture::new();
		let track = fixture.track("t");
		fixture.list(0, "en", "t", TextFormat::Utf8);
		fixture.catalog.finish().unwrap();
		let mut reader = fixture.reader(live()).await;

		let open = group(&track, &[(1000, "one")]);
		assert_eq!(drain(&mut reader).await.unwrap(), (vec![], false));
		match end {
			End::Declared => _ = open.finish_at(2_000_000).unwrap(),
			End::Plain => _ = open.finish().unwrap(),
			End::Aborted => open.abort(),
		}
		track.requests().drop_groups(2_000_000..4_000_000).unwrap();
		group(&track, &[(4000, "two")]).finish_at(5_000_000).unwrap();
		// Nothing is lost between these, so the second cue lasts until the third.
		group(&track, &[(5000, "three")]).finish_at(6_000_000).unwrap();
		let _track = track.finish().unwrap();

		let mut expected = Vec::from_iter(first);
		expected.extend([(4000, 5000, "two"), (5000, 6000, "three")]);
		assert_eq!(drain(&mut reader).await.unwrap(), (cues(&expected), true));
	}
}

/// Cues starting past their frame wait for the frames before them, and come out in start order.
#[tokio::test(start_paused = true)]
async fn cues_wait_for_earlier_ones() {
	let mut fixture = Fixture::new();
	let track = fixture.track("t");
	fixture.list(0, "en", "t", TextFormat::Vtt);
	fixture.catalog.finish().unwrap();
	let mut reader = fixture.reader(live()).await;

	let far = "WEBVTT\n\n00:01.000 --> 00:02.000\na\n\n00:10.000 --> 00:11.000\nd\n\n00:05.000 --> 00:06.000\nb\n";
	group(&track, &[(1000, far)]).finish().unwrap();
	assert_eq!(drain(&mut reader).await.unwrap(), (cues(&[(1000, 2000, "a")]), false));
	let near = "WEBVTT\n\n00:07.000 --> 00:08.000\nc\n";
	group(&track, &[(7000, near)]).finish().unwrap();
	let _track = track.finish().unwrap();
	let rest = [(5000, 6000, "b"), (7000, 8000, "c"), (10_000, 11_000, "d")];
	assert_eq!(drain(&mut reader).await.unwrap(), (cues(&rest), true));
}

/// A cue time that doesn't fit fails the export.
#[tokio::test(start_paused = true)]
async fn a_time_that_does_not_fit_fails_the_reader() {
	let mut fixture = Fixture::new();
	let track = fixture.track("t");
	fixture.list(0, "en", "t", TextFormat::Vtt);
	let mut reader = fixture.reader(live()).await;
	let far = "WEBVTT\n\n999999999999:00:00.000 --> 999999999999:00:01.000\nfar\n";
	group(&track, &[(1000, far)]).finish().unwrap();
	let err = drain(&mut reader).await.unwrap_err();
	assert!(matches!(err, crate::Error::Text(Error::InvalidVtt(_))), "{err}");
}

/// A reader without a max delay reads each rendition up to where the catalog replaced or removed
/// it, though both tracks hold cues past that; a live one follows the catalog as it arrives.
#[tokio::test(start_paused = true)]
async fn an_unbounded_reader_follows_the_catalog_history() {
	let mut fixture = Fixture::new();
	let tracks = ["a", "b"].map(|name| {
		let track = fixture.track(name);
		for second in 0..8 {
			let text = format!("WEBVTT\n\n00:0{second}.000 --> 00:0{second}.500\n{name}{second}\n");
			group(&track, &[(second * 1000, &text)]).finish().unwrap();
		}
		track.finish().unwrap()
	});
	fixture.list(0, "en", "a", TextFormat::Vtt);
	fixture.list(3000, "en", "b", TextFormat::Vtt);
	fixture.edit(6000, |renditions| renditions.clear());
	fixture.catalog.finish().unwrap();

	let mut reader = fixture.reader(Delay::default().with_max(None)).await;
	let (read, ended) = drain(&mut reader).await.unwrap();
	let read: Vec<&str> = read.iter().map(|(.., text)| text.as_str()).collect();
	assert_eq!(read, ["a0", "a1", "a2", "b3", "b4", "b5"]);
	assert!(ended);
	drop(tracks);
}

/// The rendition being read is kept while it is listed, so neither one sorting before it nor a new
/// label interrupts it, and the held cue goes on.
#[tokio::test(start_paused = true)]
async fn catalog_updates_keep_the_rendition_being_read() {
	for delay in [live(), Delay::default().with_max(None)] {
		let mut fixture = Fixture::new();
		let track = fixture.track("t");
		let _other = fixture.track("other");
		fixture.list(0, "en", "t", TextFormat::Utf8);
		let mut reader = fixture.reader(delay).await;
		group(&track, &[(1000, "one")]).finish().unwrap();
		assert_eq!(drain(&mut reader).await.unwrap(), (vec![], false));

		fixture.edit(1500, |renditions| {
			let kept = renditions.get_mut("en").unwrap();
			kept.label = Some("English".into());
			let mut first = kept.clone();
			first.track = Some("other".into());
			renditions.insert("de".into(), first);
		});
		assert_eq!(drain(&mut reader).await.unwrap(), (vec![], false));
		group(&track, &[(2000, "two")]).finish_at(3_000_000).unwrap();
		let _track = track.finish().unwrap();
		fixture.catalog.finish().unwrap();
		let expected = cues(&[(1000, 2000, "one"), (2000, 3000, "two")]);
		assert_eq!(drain(&mut reader).await.unwrap(), (expected, true));
	}
}

/// A track that fails with nothing to replace it fails the reader, whichever way it reads.
#[tokio::test(start_paused = true)]
async fn a_lost_track_fails_the_reader() {
	for delay in [live(), Delay::default().with_max(None)] {
		let mut fixture = Fixture::new();
		let track = fixture.track("t");
		fixture.list(0, "en", "t", TextFormat::Utf8);
		let mut reader = fixture.reader(delay).await;
		group(&track, &[(1000, "one")]).finish().unwrap();
		assert_eq!(drain(&mut reader).await.unwrap(), (vec![], false));
		drop(track);
		assert!(drain(&mut reader).await.is_err());
	}
}

/// A group lost where the captions' own cadence hides it still ends the held cue.
#[tokio::test(start_paused = true)]
async fn a_lost_group_within_the_cadence_drops_the_cue() {
	let mut fixture = Fixture::new();
	let track = fixture.track("t");
	fixture.list(0, "en", "t", TextFormat::Utf8);
	fixture.catalog.finish().unwrap();
	let mut reader = fixture.reader(live()).await;
	group(&track, &[(1000, "one"), (3000, "two")]).finish().unwrap();
	track.requests().drop_groups(4_000_000..5_000_000).unwrap();
	group(&track, &[(5000, "three")]).finish_at(6_000_000).unwrap();
	let _track = track.finish().unwrap();
	let expected = cues(&[(1000, 3000, "one"), (5000, 6000, "three")]);
	assert_eq!(drain(&mut reader).await.unwrap(), (expected, true));
}

/// A discontinuity marker has no time of its own, so it keeps the end the group before it declared.
#[tokio::test(start_paused = true)]
async fn a_discontinuity_keeps_the_declared_end() {
	let mut fixture = Fixture::new();
	let track = fixture.track("t");
	fixture.list(0, "en", "t", TextFormat::Utf8);
	fixture.catalog.finish().unwrap();
	let mut reader = fixture.reader(live()).await;
	let mut media = crate::container::Producer::new(track, Wire::legacy(Kind::Data));
	let at = |ms: u64| Timestamp::from_millis(ms).unwrap();
	media
		.write(Frame::new(at(1000), "one".as_bytes().to_vec()).with_keyframe(true))
		.unwrap();
	media.cut(Some(at(4000))).unwrap();
	media.discontinuity().unwrap();
	assert_eq!(drain(&mut reader).await.unwrap(), (cues(&[(1000, 4000, "one")]), false));
	drop(media);
}

/// Frames of one track may step back, as a final revision restating its segment's start does.
#[tokio::test(start_paused = true)]
async fn a_final_revision_may_step_back() {
	let mut fixture = Fixture::new();
	let track = fixture.track("t");
	fixture.list(0, "en", "t", TextFormat::Transcript);
	fixture.catalog.finish().unwrap();
	let mut reader = fixture.reader(live()).await;
	let revision = |id: u64, done: bool| format!(r#"{{"id":{id},"final":{done},"start":0,"end":1,"text":"{id}"}}"#);
	let (open, next, done, last) = (
		revision(0, false),
		revision(1, false),
		revision(0, true),
		revision(1, true),
	);
	let mut media = crate::container::Producer::new(track, Wire::legacy(Kind::Data));
	for (at, text) in [(1000, &open), (2000, &next), (950, &done), (2000, &last)] {
		let timestamp = Timestamp::from_millis(at).unwrap();
		let frame = Frame::new(timestamp, text.clone().into_bytes()).with_keyframe(at == 1000);
		media.write(frame).unwrap();
	}
	let _track = media.finish().unwrap();
	let expected = cues(&[(950, 1950, "0"), (2000, 3000, "1")]);
	assert_eq!(drain(&mut reader).await.unwrap(), (expected, true));
}

/// Cues a replaced rendition queued ahead go out in order with its successor's, and an unbounded
/// reader leaves out the ones past where the catalog replaced it.
#[tokio::test(start_paused = true)]
async fn a_replaced_rendition_keeps_start_order() {
	let ahead = "WEBVTT\n\n00:01.000 --> 00:02.000\na\n\n00:10.000 --> 00:11.000\nahead\n";
	let next = "WEBVTT\n\n00:04.000 --> 00:05.000\nb\n";
	for (delay, expected) in [
		(
			live(),
			vec![(1000, 2000, "a"), (4000, 5000, "b"), (10_000, 11_000, "ahead")],
		),
		(
			Delay::default().with_max(None),
			vec![(1000, 2000, "a"), (4000, 5000, "b")],
		),
	] {
		let mut fixture = Fixture::new();
		let (a, b) = (fixture.track("a"), fixture.track("b"));
		fixture.list(0, "en", "a", TextFormat::Vtt);
		let mut reader = fixture.reader(delay).await;
		group(&a, &[(1000, ahead)]).finish().unwrap();
		let (mut read, _) = drain(&mut reader).await.unwrap();
		fixture.list(3000, "en", "b", TextFormat::Vtt);
		fixture.catalog.finish().unwrap();
		read.extend(drain(&mut reader).await.unwrap().0);
		group(&b, &[(4000, next)]).finish().unwrap();
		let _b = b.finish().unwrap();
		let (rest, ended) = drain(&mut reader).await.unwrap();
		read.extend(rest);
		assert_eq!((read, ended), (cues(&expected), true));
	}
}

/// A rendition the catalog removes is no longer subscribed to.
#[tokio::test(start_paused = true)]
async fn a_removed_rendition_is_released() {
	let mut fixture = Fixture::new();
	let track = fixture.track("t");
	fixture.list(0, "en", "t", TextFormat::Utf8);
	let mut reader = fixture.reader(live()).await;
	group(&track, &[(1000, "one")]).finish().unwrap();
	assert_eq!(drain(&mut reader).await.unwrap(), (vec![], false));
	let mut demand = track.demand();
	assert!(demand.wanted_changed().await.unwrap());
	fixture.edit(1500, |renditions| renditions.clear());
	assert_eq!(drain(&mut reader).await.unwrap(), (vec![], false));
	assert!(!demand.wanted_changed().await.unwrap());
}

/// Captions read across a session lose none to a loss that did not happen.
#[tokio::test(start_paused = true)]
async fn captions_cross_a_session_whole() {
	use crate::test_support::{
		media::{Link, origin},
		produce_origin, resolved,
	};
	let publisher = produce_origin();
	let route = publisher.route("live", Default::default()).unwrap();
	let mut fixture = Fixture::on(route.broadcast().clone());
	let track = fixture.track("t");
	fixture.list(0, "en", "t", TextFormat::Utf8);
	route.announce().unwrap();
	let viewer = origin();
	let _link = Link::new(&publisher, &viewer).await;
	let source = resolved(&viewer, "live").await;
	let catalog = (source.catalog::<()>(crate::catalog::CatalogFormat::Hang).await).unwrap();
	let mut reader = Reader::new(source, catalog).with_delay(live());
	let mut media = crate::container::Producer::new(track, Wire::legacy(Kind::Data));
	let mut read = Vec::new();
	for second in 1..6 {
		let frame = Frame::new(Timestamp::from_secs(second).unwrap(), second.to_string().into_bytes());
		media.write(frame.with_keyframe(true)).unwrap();
		kio::clock::sleep(Duration::from_secs(1)).await;
		read.extend(drain(&mut reader).await.unwrap().0);
	}
	let expected = [
		(1000, 2000, "1"),
		(2000, 3000, "2"),
		(3000, 4000, "3"),
		(4000, 5000, "4"),
	];
	assert_eq!(read, cues(&expected));
}
