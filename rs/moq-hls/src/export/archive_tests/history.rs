//! A live window joining after the catalog changed a config in place on the same track: it lists
//! only what the newest init decodes, and everything it can when nothing changed.

use super::vod::{CACHE, avc_catalog, group, group_of, idr, listed};
use super::*;

/// The media one test records: a rendition, its config before and after, and its keyframes.
struct Change {
	kind: Kind,
	name: &'static str,
	before: hang::Catalog,
	after: hang::Catalog,
	heads: [Vec<u8>; 2],
	delta: Vec<u8>,
}

/// An in-band avc3 keyframe of `width` by 240, in macroblock-aligned pixels.
fn avc3(width: u32) -> Vec<u8> {
	let mut bits = String::new();
	let mut ue = |value: u32| {
		let code = format!("{:b}", value + 1);
		bits.push_str(&"0".repeat(code.len() - 1));
		bits.push_str(&code);
	};
	// The parameter set's id, frame number size, picture order type, and reference count.
	for value in [0, 0, 2] {
		ue(value);
	}
	ue(1);
	bits.push('0');
	for size in [width, 240] {
		let code = format!("{:b}", size / 16);
		bits.push_str(&"0".repeat(code.len() - 1));
		bits.push_str(&code);
	}
	// Frames only, 8x8 inference, no cropping, no VUI, then the stop bit.
	bits.push_str("11001");
	while !bits.len().is_multiple_of(8) {
		bits.push('0');
	}
	let mut keyframe = vec![0, 0, 0, 1, 0x67, 0x42, 0xc0, 0x1f];
	keyframe.extend((bits.as_bytes().chunks(8)).map(|byte| {
		let byte = std::str::from_utf8(byte).unwrap();
		u8::from_str_radix(byte, 2).unwrap()
	}));
	keyframe.extend([0, 0, 0, 1, 0x68, 0xce, 0x3c, 0x80, 0, 0, 0, 1, 0x65]);
	keyframe.extend([0x88; 99]);
	keyframe
}

fn resize() -> Change {
	let source = |width| {
		let mut source = catalog();
		let mut config = hang::catalog::VideoConfig::new("avc3.42c01f".parse::<hang::catalog::VideoCodec>().unwrap());
		(config.coded_width, config.coded_height) = (Some(width), Some(240));
		source.video.renditions.insert("360p".to_string(), config);
		source
	};
	Change {
		kind: Kind::Video,
		name: "360p",
		before: source(640),
		after: source(320),
		heads: [avc3(640), avc3(320)],
		delta: [&[0, 0, 0, 1, 0x41][..], &[0x88; 99]].concat(),
	}
}

fn color() -> Change {
	let mut after = avc_catalog();
	let mut color = hang::catalog::Color::default();
	color.transfer = Some(16);
	after.video.renditions.get_mut("360p").unwrap().color = Some(color);
	Change {
		kind: Kind::Video,
		name: "360p",
		before: avc_catalog(),
		after,
		heads: [idr(), idr()],
		delta: [&[0, 0, 0, 100, 0x41][..], &[0x88; 99]].concat(),
	}
}

fn layout() -> Change {
	let mut before = catalog();
	let codec = "mp4a.40.2".parse::<hang::catalog::AudioCodec>().unwrap();
	let mut config = hang::catalog::AudioConfig::new(codec, 48_000, 4);
	config.description = Some(Bytes::from_static(&[0x11, 0xa0]));
	before.audio.renditions.insert("audio".to_string(), config);
	let mut after = before.clone();
	after.audio.renditions.get_mut("audio").unwrap().layout = Some(hang::catalog::AudioLayout::Ambisonic);
	Change {
		kind: Kind::Audio,
		name: "audio",
		before,
		after,
		heads: [vec![0xFC, 0xFF, 0xFE], vec![0xFC, 0xFF, 0xFE]],
		delta: vec![0xFC, 0xFF, 0xFE],
	}
}

fn window(secs: u64) -> Config {
	Config {
		window: Duration::from_secs(secs),
		..Default::default()
	}
}

/// The segments a finished recording's live playlist lists, which all decode under one init.
async fn numbers(replay: &Replay, kind: Kind, name: &str) -> Vec<u64> {
	let ended = |playlist: &str| playlist.contains("#EXT-X-ENDLIST");
	let body = replay.playlist_until(kind, name, ended).await;
	let segments = listed(&body);
	for segment in &segments {
		assert!(!segment.gap && !segment.discontinuity, "{body}");
		assert_eq!(segment.map, segments[0].map, "{body}");
	}
	segments.iter().map(|segment| segment.number).collect()
}

/// A window reaching past an in-place config change lists from the first whole segment after it,
/// however long the window is, whether the change shows in band or only in the catalog.
#[tokio::test(start_paused = true)]
async fn a_window_starts_at_the_last_config_change() {
	for change in [resize(), color(), layout()] {
		// The change lands halfway through a segment.
		for (long, at, seconds) in [(16, 21, 30), (60, 41, 80)] {
			let mut recording = Recording::with_catalog(change.before.clone()).await;
			for second in 0..seconds {
				if second == at {
					let at = Timestamp::from_secs(at).unwrap();
					recording.catalog.update(&change.after, at).unwrap();
				}
				let head = &change.heads[usize::from(second >= at)];
				let media = &recording.sources[change.name].media;
				group_of(media, second * 1_000, 1_000, head, &change.delta);
			}
			let store = recording.finish().await;
			let replay = Replay::serve(&store, CACHE, window(long)).await;
			replay.broadcaster.ready().await;
			assert_eq!(
				numbers(&replay, change.kind, change.name).await,
				(at.div_ceil(2)..seconds / 2).collect::<Vec<_>>(),
				"{} over {long} s",
				change.name
			);
		}
	}
}

/// The newest change counts, even one back to a config used before.
#[tokio::test(start_paused = true)]
async fn a_window_starts_where_a_config_returned() {
	let change = color();
	let mut recording = Recording::with_catalog(change.before.clone()).await;
	for second in 0..60 {
		let at = Timestamp::from_secs(second).unwrap();
		for (changed, config) in [(20, &change.after), (40, &change.before)] {
			if second == changed {
				recording.catalog.update(config, at).unwrap();
			}
		}
		group(&recording.sources["360p"].media, second * 1_000, 1_000, &idr());
	}
	let store = recording.finish().await;
	let replay = Replay::serve(&store, CACHE, window(60)).await;
	replay.broadcaster.ready().await;
	let listed = numbers(&replay, Kind::Video, "360p").await;
	assert_eq!(listed, (20..30).collect::<Vec<_>>());
}

/// A track the catalog moves a rendition to holds only media under its new config, even groups
/// from before the update, which another track's config says nothing of.
#[tokio::test(start_paused = true)]
async fn a_window_lists_a_new_track_whole() {
	let change = color();
	let mut recording = Recording::with_catalog(change.before.clone()).await;
	let mut moved = change.after.clone();
	moved.video.renditions.get_mut("360p").unwrap().track = Some("1080p".to_string());
	for second in 0..30 {
		if second == 25 {
			let at = Timestamp::from_secs(second).unwrap();
			recording.catalog.update(&moved, at).unwrap();
		}
		group(&recording.sources["1080p"].media, second * 1_000, 1_000, &idr());
	}
	let store = recording.finish().await;
	let replay = Replay::serve(&store, CACHE, window(60)).await;
	replay.broadcaster.ready().await;
	let listed = numbers(&replay, Kind::Video, "360p").await;
	assert_eq!(listed, (0..15).collect::<Vec<_>>());
}

/// Updates that never reach the init, and a change from before the window, leave it whole.
#[tokio::test(start_paused = true)]
async fn a_window_lists_whole_past_measured_updates() {
	let change = color();
	let mut recording = Recording::with_catalog(change.before.clone()).await;
	let mut measured = change.after.clone();
	for second in 0..120 {
		if second >= 4 {
			for tenth in 0..10 {
				let config = measured.video.renditions.get_mut("360p").unwrap();
				config.bitrate = Some(1_000_000 + second * 10 + tenth);
				let at = Timestamp::from_millis(second * 1_000 + tenth * 100).unwrap();
				recording.catalog.update(&measured, at).unwrap();
			}
		}
		group(&recording.sources["360p"].media, second * 1_000, 1_000, &idr());
		// The recorder passes over updates a burst supersedes.
		kio::clock::sleep(Duration::from_secs(1)).await;
	}
	let store = recording.finish().await;
	let replay = Replay::serve(&store, CACHE, window(60)).await;
	replay.broadcaster.ready().await;
	let listed = numbers(&replay, Kind::Video, "360p").await;
	assert_eq!(listed, (30..60).collect::<Vec<_>>());
}

/// The segments a 60 s window lists of media a minute old when it joins and four seconds older when
/// it ends. The export is handed its catalog directly, told of a catalog track when `format`, which
/// `updates` publishes changing the color at 20 s. When `closed`, the broadcast instead ends before
/// it joins.
async fn driven(format: bool, updates: Option<track::Info>, closed: bool) -> Vec<u64> {
	let change = color();
	let broadcast = moq_net::broadcast::Info::new().produce();
	let info = track::Info::default()
		.with_timescale(Timescale::new(1_000_000).unwrap())
		.with_max_age(None);
	let media = broadcast.create_track("360p", info).unwrap();
	for second in 0..60 {
		group(&media, second * 1_000, 1_000, &idr());
	}
	// The watcher supplies the latest snapshot and its timestamp together. A missing
	// track simulates a refusal between reading that snapshot and joining the media.
	let timed = updates.as_ref().is_none_or(|info| info.timescale.is_some());
	let _updates = updates.map(|info| {
		let at = |secs| match info.timescale {
			Some(_) => Timestamp::from_secs(secs).unwrap(),
			None => Timestamp::unscaled(secs),
		};
		let times = [at(0), at(20)];
		let track = broadcast.create_track(hang::Catalog::DEFAULT_NAME, info).unwrap();
		let mut json = moq_json::snapshot::Config::default();
		json.deltas = false;
		let mut updates = moq_json::snapshot::Producer::new(track, json);
		for (config, at) in [&change.before, &change.after].into_iter().zip(times) {
			updates.update(config, at).unwrap();
		}
		updates
	});
	let (origin, _driver) = moq_net::origin::Producer::new(moq_net::origin::Config::default());
	let source = moq_mux::Source::new(origin.consume(), broadcast.consume());
	let producer = renditions::Producer::spawned(Duration::from_secs(60));
	if format {
		producer.fanout().format.set(catalog::CatalogFormat::Hang).unwrap();
	}
	let mut newest = moq_mux::catalog::hang::Catalog::default();
	newest.sync = change.after.sync;
	newest.video = change.after.video.clone();
	producer.sync_at(&source, &newest, timed.then_some(Duration::from_secs(20).as_nanos()));
	let rendition = producer.get(Kind::Video, "360p").unwrap();
	if closed {
		drop(media.finish().unwrap());
		broadcast.close();
	} else {
		// It joins before the rest is published.
		kio::clock::sleep(Duration::from_secs(1)).await;
		for second in 60..64 {
			group(&media, second * 1_000, 1_000, &idr());
		}
		drop(media.finish().unwrap());
	}
	kio::clock::sleep(Duration::from_secs(1)).await;
	let body = kio::clock::timeout(Duration::from_secs(5), rendition.playlist(None)).await;
	let body = body.expect("playlist renders").unwrap().unwrap();
	listed(&body).iter().map(|segment| segment.number).collect()
}

/// Without a timeline to place a change on, the whole window lists: an embedder that supplies the
/// catalog itself, and a catalog track without a timescale.
#[tokio::test(start_paused = true)]
async fn a_window_without_timed_updates_lists_whole() {
	let whole: Vec<_> = (2..32).collect();
	assert_eq!(driven(false, None, false).await, whole);
	assert_eq!(driven(true, Some(track::Info::default()), false).await, whole);
	// The same broadcast with a timed catalog starts at the change.
	let timed = hang::Catalog::default_track_info();
	assert_eq!(driven(true, Some(timed), false).await, (10..32).collect::<Vec<_>>());
}

/// When the catalog can't be read, nothing older than the live edge lists, as it may decode under
/// another init.
#[tokio::test(start_paused = true)]
async fn an_unreadable_catalog_lists_from_the_live_edge() {
	assert_eq!(driven(true, None, false).await, [30, 31]);
}

/// A broadcast that ends before the export joins refuses its catalog, yet the media held still lists.
#[tokio::test(start_paused = true)]
async fn an_ended_broadcast_lists_whole() {
	let timed = hang::Catalog::default_track_info();
	assert_eq!(driven(true, Some(timed), true).await, (0..30).collect::<Vec<_>>());
}
