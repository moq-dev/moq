//! Whole recordings and ranges of them, rendered from the store alone.

use super::*;

pub(super) const CACHE: u64 = 64 * 1024 * 1024;

/// One listed segment of a rendered playlist.
#[derive(Clone, Debug, PartialEq)]
pub(super) struct Listed {
	pub(super) number: u64,
	pub(super) uri: String,
	pub(super) map: Option<String>,
	pub(super) duration: f64,
	pub(super) gap: bool,
	pub(super) discontinuity: bool,
}

/// The segments `body` lists, each numbered by its URI.
pub(super) fn listed(body: &str) -> Vec<Listed> {
	let mut listed = Vec::new();
	let (mut map, mut duration, mut gap, mut discontinuity) = (None, 0.0, false, false);
	for line in body.lines() {
		if let Some(uri) = line.strip_prefix("#EXT-X-MAP:URI=\"") {
			map = Some(uri.trim_end_matches('"').to_string());
		} else if let Some(extinf) = line.strip_prefix("#EXTINF:") {
			duration = extinf.trim_end_matches(',').parse().unwrap();
		} else if line == "#EXT-X-GAP" {
			gap = true;
		} else if line == "#EXT-X-DISCONTINUITY" {
			discontinuity = true;
		} else if !line.starts_with('#') {
			listed.push(Listed {
				number: line
					.trim_end_matches(".m4s")
					.rsplit('.')
					.next()
					.unwrap()
					.parse()
					.unwrap(),
				uri: line.to_string(),
				map: map.clone(),
				duration,
				gap: std::mem::take(&mut gap),
				discontinuity: std::mem::take(&mut discontinuity),
			});
		}
	}
	let first: Option<u64> = tag(body, "MEDIA-SEQUENCE").and_then(|first| first.parse().ok());
	assert_eq!(first, listed.first().map(|segment: &Listed| segment.number), "{body}");
	listed
}

/// The value of an `#EXT-X-` tag.
fn tag<'a>(body: &'a str, name: &str) -> Option<&'a str> {
	let prefix = format!("#EXT-X-{name}:");
	body.lines().find_map(|line| line.strip_prefix(prefix.as_str()))
}

fn numbers(listed: &[Listed]) -> Vec<(u64, bool)> {
	listed.iter().map(|segment| (segment.number, segment.gap)).collect()
}

fn complete(body: &str) -> bool {
	assert_eq!(
		tag(body, "PLAYLIST-TYPE") == Some("VOD"),
		body.ends_with("#EXT-X-ENDLIST\n"),
		"{body}"
	);
	body.ends_with("#EXT-X-ENDLIST\n")
}

fn secs(secs: f64) -> Duration {
	Duration::from_secs_f64(secs)
}

impl Replay {
	/// Open an export and render `range` of a rendition, without its live window indexing anything.
	async fn vod(&self, name: &str, range: impl std::ops::RangeBounds<Duration>) -> Option<String> {
		let kind = if name == "audio" { Kind::Audio } else { Kind::Video };
		let vod = self.rendition(kind, name).vod(range);
		kio::clock::timeout(Duration::from_secs(20), vod.render(None))
			.await
			.expect("a range renders without waiting on the publisher")
			.unwrap()
	}

	/// The bytes a listed segment and its init serve; see [`play`].
	async fn play(&self, name: &str, segment: &Listed) -> (Bytes, Bytes) {
		let kind = if name == "audio" { Kind::Audio } else { Kind::Video };
		play(&self.rendition(kind, name), segment).await
	}
}

/// The bytes a listed segment of `rendition` and its init serve, as a player would concatenate them.
async fn play(rendition: &Arc<Rendition>, segment: &Listed) -> (Bytes, Bytes) {
	let route = |file: &str| {
		let path = format!("/rec/@id/{}/{}/{file}", rendition.kind.as_str(), rendition.name);
		Route::parse(&path).unwrap()
	};
	let Resource::Init { hash, .. } = route(segment.map.as_ref().unwrap()).resource else {
		panic!("{segment:?} maps no init");
	};
	let Resource::Segment { segment: id, .. } = route(&segment.uri).resource else {
		panic!("{segment:?} names no segment");
	};
	let wait = Duration::from_secs(20);
	let init = kio::clock::timeout(wait, rendition.init(&hash)).await.unwrap();
	let media = kio::clock::timeout(wait, rendition.segment(&id)).await.unwrap();
	(
		init.unwrap().unwrap_or_else(|| panic!("{segment:?} has no init")),
		media.unwrap().unwrap_or_else(|| panic!("{segment:?} has no media")),
	)
}

/// A source of avc1 video, whose picture size only the catalog changes.
pub(super) fn avc_catalog() -> hang::Catalog {
	let mut source = catalog();
	for config in source.video.renditions.values_mut() {
		*config = tests::avc::avc1();
	}
	source
}

/// The whole recording lists, well past the live window, as a VOD playlist that plays.
#[tokio::test(start_paused = true)]
async fn a_finished_recording_lists_whole() {
	let store = segments(20).await.finish().await;
	let replay = Replay::open(&store, CACHE).await;
	for name in ["1080p", "audio"] {
		let body = replay.vod(name, ..).await.unwrap();
		assert!(complete(&body), "{body}");
		let listed = listed(&body);
		assert_eq!(numbers(&listed), (0..20).map(|n| (n, false)).collect::<Vec<_>>());
		assert!(
			listed
				.iter()
				.all(|segment| segment.duration == 2.0 && !segment.discontinuity)
		);
		assert_eq!(tag(&body, "TARGETDURATION"), Some("2"), "the longest segment listed");
		for segment in [&listed[0], &listed[7], &listed[19]] {
			let (init, media) = replay.play(name, segment).await;
			assert_eq!(&init[4..8], b"ftyp");
			assert_eq!(&media[4..8], b"moof");
		}
	}
}

/// A range lists the segments it overlaps exactly as the whole recording does.
#[tokio::test(start_paused = true)]
async fn a_range_lists_what_the_whole_recording_does() {
	let store = segments(20).await.finish().await;
	let replay = Replay::open(&store, CACHE).await;
	for name in ["1080p", "audio"] {
		let whole = listed(&replay.vod(name, ..).await.unwrap());
		for (start, end, expected) in [
			(0.0, 4.0, 0..2),
			(8.0, 12.0, 4..6),
			(9.0, 11.0, 4..6),
			(9.0, 9.5, 4..5),
			(30.0, 100.0, 15..20),
		] {
			let body = replay.vod(name, secs(start)..secs(end)).await.unwrap();
			assert!(complete(&body), "{body}");
			let mut expected = whole[expected].to_vec();
			let mut ranged = listed(&body);
			for (ranged, whole) in ranged.iter_mut().zip(&mut expected) {
				// The init is named by the first segment decoding under it.
				assert_eq!(ranged.map.take().is_some(), whole.map.take().is_some());
			}
			assert_eq!(ranged, expected, "{name} {start}..{end}");
		}
		assert!(replay.vod(name, secs(40.0)..).await.is_none());
		assert!(replay.vod(name, secs(5.0)..secs(5.0)).await.is_none());
	}
}

/// Record `count` two-second groups of avc1 video per rendition, four to an object, returning the
/// bytes of each group.
async fn avc_recording(count: u64) -> (Recording, u64) {
	let config = moq_archive::producer::Config::default().with_duration(Duration::from_secs(8));
	let mut recording = Recording::with_config(avc_catalog(), config).await;
	let mut size = 0;
	for segment in 0..count {
		let pts = segment * 2_000_000;
		for video in ["360p", "1080p"] {
			size = avc_group(&recording.sources[video].media, pts, 200_000);
		}
		recording.add_ended("audio", &[(&[pts, pts + 1_000_000], Some(pts + 2_000_000))]);
	}
	(recording, size)
}

fn bytes(downloads: &[Download]) -> u64 {
	downloads.iter().map(|(_, range)| range.end - range.start).sum()
}

/// A playlist downloads the frame tables its range covers, of its own rendition alone, and a
/// segment the payload of its own groups.
#[tokio::test(start_paused = true)]
async fn a_range_downloads_its_own_tables() {
	let (recording, size) = avc_recording(40).await;
	let counting = recording.counting.clone();
	let store = recording.finish().await;

	let served = Served::open(&store, CACHE).await;
	// Renditions no live window follows, so only the ranges asked for read anything.
	let (spawner, _driver) = driver::Spawner::new();
	let renditions = renditions::Producer::lazy(Duration::from_secs(16), spawner, false);
	renditions.sync(&served.source().await, &avc_catalog());
	let rendition = renditions.get(Kind::Video, "360p").unwrap();
	let render = async |range| rendition.vod(range).render(None).await.unwrap().unwrap();
	counting.downloads();

	// Segments 10 and 11, from the four before them until the last one's end closes it: groups 6
	// through 11, in two of the rendition's ten objects. The newest says where the track ends.
	let body = render(secs(20.0)..secs(24.0)).await;
	let ranged = listed(&body);
	assert_eq!(numbers(&ranged), [(10, false), (11, false)]);
	let media = counting.media();
	assert!(media.iter().all(|(path, _)| path.starts_with("rec/360p/")), "{media:?}");
	assert!(
		media.iter().all(|(_, range)| *range == (0..TABLE_READ)),
		"tables alone: {media:?}"
	);
	assert_eq!(media.len(), 3, "{media:?}");

	// The first segment read of a rendition also downloads its newest group, once.
	for (segment, groups) in [(0, 2), (1, 1)] {
		let (_, body) = play(&rendition, &ranged[segment]).await;
		assert_eq!(&body[4..8], b"moof");
		let media = counting.media();
		assert_eq!(bytes(&media), groups * size, "exactly the groups read: {media:?}");
	}
	let (_, segment) = play(&rendition, &ranged[1]).await;

	// Listing the rest reads the tables not read yet, each once.
	let body = render(Duration::ZERO..Duration::MAX).await;
	assert_eq!(numbers(&listed(&body)), (0..40).map(|n| (n, false)).collect::<Vec<_>>());
	let media = counting.media();
	assert!(media.iter().all(|(path, _)| path.starts_with("rec/360p/")), "{media:?}");
	assert!(
		media.iter().all(|(_, range)| *range == (0..TABLE_READ)),
		"tables alone: {media:?}"
	);
	assert_eq!(media.len(), 7, "the range read three of the ten objects: {media:?}");
	render(Duration::ZERO..Duration::MAX).await;
	assert_eq!(counting.media(), [], "every table is cached");

	// A server that rendered no playlist serves its segments and inits all the same.
	let cold = Replay::serve(&store, CACHE, Config::default()).await;
	kio::clock::timeout(Duration::from_secs(5), cold.broadcaster.ready())
		.await
		.unwrap();
	assert_eq!(cold.play("360p", &ranged[1]).await.1, segment);
	assert_eq!(rendition.probes.load(std::sync::atomic::Ordering::Relaxed), 0);
}

/// Every range of `name` lists the segments of the whole recording it overlaps, each the same.
async fn ranges_agree(replay: &Replay, name: &str) {
	let whole = listed(&replay.vod(name, ..).await.unwrap());
	let mut at = 2_000 * whole[0].number;
	let spans: Vec<_> = (whole.iter())
		.map(|segment| {
			let start = at;
			at += (segment.duration * 1_000.0).round() as u64;
			(start, at)
		})
		.collect();
	for start in (0..=at).step_by(1_000) {
		for length in [500, 2_000, 5_000, 11_000] {
			let end = start + length;
			let expected: Vec<_> = (whole.iter().zip(&spans))
				.filter(|(_, (from, to))| *from < end && *to > start)
				.map(|(segment, _)| segment.clone())
				.collect();
			let body = replay
				.vod(name, Duration::from_millis(start)..Duration::from_millis(end))
				.await;
			let mut ranged = body.as_deref().map(listed).unwrap_or_default();
			for (ranged, whole) in ranged.iter_mut().zip(&expected) {
				// The init is named by the first group a playlist reads under it, and its first
				// segment follows nothing.
				ranged.map = whole.map.clone();
			}
			if let (Some(ranged), Some(whole)) = (ranged.first_mut(), expected.first()) {
				ranged.discontinuity = whole.discontinuity;
			}
			assert_eq!(ranged, expected, "{name} {start}..{end}");
			if let Some(body) = body {
				assert!(complete(&body), "{body}");
			}
		}
	}
}

/// An object a finished recording can't read lists as gaps wherever it lies, the playlist still
/// ends, and the rest plays. A range starting inside it says the same.
#[tokio::test(start_paused = true)]
async fn an_unreadable_object_lists_as_gaps() {
	let (recording, _) = avc_recording(20).await;
	let counting = recording.counting.clone();
	let store = recording.finish().await;
	// Four segments to an object.
	for (lost, first) in [(0..4, 4), (8..12, 0), (16..20, 0), (0..0, 0)] {
		let broken: Vec<_> = (lost.start / 4..lost.end / 4)
			.flat_map(|object| ["360p", "audio"].map(|name| format!("rec/{name}/{:019}-", object * 8_000_000)))
			.collect();
		counting.fail(&broken);
		let replay = Replay::serve(&store, CACHE, Config::default()).await;
		kio::clock::timeout(Duration::from_secs(5), replay.broadcaster.ready())
			.await
			.unwrap();
		for name in ["360p", "audio"] {
			let body = replay.vod(name, ..).await.unwrap();
			assert!(complete(&body), "{body}");
			let whole = listed(&body);
			let expected: Vec<_> = (first..20).map(|n| (n, lost.contains(&n))).collect();
			assert_eq!(numbers(&whole), expected, "{name} without {lost:?}");
			assert!(whole.iter().all(|segment| segment.duration == 2.0), "{body}");
			assert!(whole.iter().all(|segment| segment.map == whole[0].map), "{body}");
			for segment in whole.iter().filter(|segment| !segment.gap) {
				replay.play(name, segment).await;
			}
			ranges_agree(&replay, name).await;
		}
	}
}

/// A group nothing can place, right before the object a finished recording lost, goes with it.
#[tokio::test(start_paused = true)]
async fn an_unplaceable_group_before_a_lost_end_lists_as_a_gap() {
	let config = moq_archive::producer::Config::default().with_duration(Duration::from_secs(8));
	let recording = Recording::with_config(avc_catalog(), config).await;
	let counting = recording.counting.clone();
	let video = recording.sources["360p"].media.clone();
	for segment in 0..20 {
		let start = segment * 2_000;
		if segment == 15 {
			// A frame with no payload decodes to no sample.
			let empty = Frame::new(Timestamp::from_micros(start * 1_000).unwrap(), Bytes::new());
			let group = video.append_group(empty).unwrap();
			drop(group.finish_at((start + 2_000) * 1_000).unwrap());
		} else {
			group(&video, start, 2_000, &idr());
		}
	}
	drop(video);
	let store = recording.finish().await;
	counting.fail(&[format!("rec/360p/{:019}-", 32_000_000)]);
	let replay = Replay::open(&store, CACHE).await;
	let body = replay.vod("360p", ..).await.unwrap();
	assert!(complete(&body), "{body}");
	let expected: Vec<_> = (0..20).map(|n| (n, n >= 15)).collect();
	assert_eq!(numbers(&listed(&body)), expected, "{body}");
}

/// Without a recorded end, only the newest object says where the track ends. While the store can't
/// read it a range fails, rather than end short for good.
#[tokio::test(start_paused = true)]
async fn an_unended_recording_lists_whole_once_its_newest_object_reads() {
	let (mut recording, _) = avc_recording(8).await;
	let counting = recording.counting.clone();
	recording.stored().await;
	// The publisher disconnects.
	recording.sources.clear();
	let store = recording.finish().await;
	counting.fail(&[format!("rec/360p/{:019}-", 8_000_000)]);
	let replay = Replay::open(&store, CACHE).await;
	let vod = replay.rendition(Kind::Video, "360p").vod(..);
	let failed = kio::clock::timeout(Duration::from_secs(20), vod.render(None)).await;
	assert!(failed.expect("it fails without waiting").is_err());

	counting.fail(&[]);
	let body = replay.vod("360p", ..).await.unwrap();
	assert!(complete(&body), "{body}");
	let expected: Vec<_> = (0..8).map(|n| (n, false)).collect();
	assert_eq!(numbers(&listed(&body)), expected, "{body}");
}

/// Group `start` of `track`, in milliseconds: two frames, the first `head`, and its GROUP_END
/// `length` later.
pub(super) fn group(track: &track::Producer, start: u64, length: u64, head: &[u8]) {
	let delta = [&[0, 0, 0, 100, 0x41][..], &[0x88; 99]].concat();
	group_of(track, start, length, head, &delta);
}

/// As [`group`], whose second frame is `delta`.
pub(super) fn group_of(track: &track::Producer, start: u64, length: u64, head: &[u8], delta: &[u8]) {
	let frame = |millis: u64, payload: &[u8]| {
		let timestamp = Timestamp::from_micros(millis * 1_000).unwrap();
		let mut encoded = BytesMut::new();
		let payload = Bytes::copy_from_slice(payload);
		hang::container::Frame { timestamp, payload }
			.encode(&mut encoded)
			.unwrap();
		Frame::new(timestamp, encoded.freeze())
	};
	let mut group = track.append_group(frame(start, head)).unwrap();
	group.write_frame(frame(start + length / 2, delta)).unwrap();
	drop(group.finish_at((start + length) * 1_000).unwrap());
}

/// An avc1 keyframe, whose picture size its config fixes.
pub(super) fn idr() -> Vec<u8> {
	[&[0, 0, 0, 100, 0x65][..], &[0x88; 99]].concat()
}

/// A VP8 keyframe of `width` by 240.
fn vp8(width: u16) -> Vec<u8> {
	let [low, high] = width.to_le_bytes();
	[&[0x10, 0, 0, 0x9d, 0x01, 0x2a, low, high, 240, 0][..], &[0; 100]].concat()
}

/// A config the catalog changed partway through a recording maps its own init from there on, on
/// the same track or another, even within a segment.
#[tokio::test(start_paused = true)]
async fn a_codec_change_maps_its_own_init() {
	for moved in [false, true] {
		let mut recording = Recording::with_catalog(avc_catalog()).await;
		// The change lands at 11 s, halfway through segment 5.
		for start in (0..11).map(|second| second * 1_000) {
			group(&recording.sources["360p"].media, start, 1_000, &idr());
		}
		let mut changed = avc_catalog();
		let config = changed.video.renditions.get_mut("360p").unwrap();
		if moved {
			*config = catalog().video.renditions["360p"].clone();
			config.track = Some("1080p".to_string());
		} else {
			// Another level, in the SPS as well as the record.
			let mut description = config.description.as_ref().unwrap().to_vec();
			(description[3], description[11]) = (0x0b, 0x0b);
			config.description = Some(description.into());
		}
		recording
			.catalog
			.update(&changed, Timestamp::from_micros(11_000_000).unwrap())
			.unwrap();
		let (track, head) = match moved {
			true => ("1080p", vp8(640)),
			false => ("360p", idr()),
		};
		for start in (11..20).map(|second| second * 1_000) {
			group(&recording.sources[track].media, start, 1_000, &head);
		}
		let store = recording.finish().await;
		let replay = Replay::open(&store, CACHE).await;

		let body = replay.vod("360p", ..).await.unwrap();
		assert!(complete(&body), "{body}");
		let whole = listed(&body);
		let split: Vec<_> = whole.iter().map(|segment| (segment.number, segment.duration)).collect();
		let expected = [0, 1, 2, 3, 4].map(|n| (n, 2.0)).into_iter();
		let expected = expected
			.chain([(5, 1.0), (5, 1.0)])
			.chain([6, 7, 8, 9].map(|n| (n, 2.0)));
		assert_eq!(split, expected.collect::<Vec<_>>(), "{body}");
		for (at, segment) in whole.iter().enumerate() {
			assert!(!segment.gap, "{body}");
			assert_eq!(segment.discontinuity, at == 6, "{body}");
			assert_eq!(segment.map, whole[if at < 6 { 0 } else { 6 }].map, "{body}");
		}
		assert_ne!(whole[0].map, whole[6].map);

		// Every init and segment, from a server that rendered nothing.
		let cold = Replay::open(&store, CACHE).await;
		let codec = |init: &Bytes, name: &[u8]| init.windows(4).any(|window| window == name);
		for (at, segment) in whole.iter().enumerate() {
			let (init, media) = cold.play("360p", segment).await;
			assert_eq!(codec(&init, b"vp08"), moved && at >= 6, "{segment:?}");
			assert_eq!(&media[4..8], b"moof");
		}
		ranges_agree(&replay, "360p").await;
	}
}

/// The catalog update moving a rendition to another track may trail the keyframe that track starts
/// at. No media is lost to that, nor listed twice when both tracks hold it.
#[tokio::test(start_paused = true)]
async fn a_late_track_move_loses_nothing() {
	for overlap in [false, true] {
		let mut recording = Recording::with_catalog(avc_catalog()).await;
		let last = if overlap { 12 } else { 10 };
		for second in 0..last {
			group(&recording.sources["360p"].media, second * 1_000, 1_000, &idr());
		}
		let mut moved = avc_catalog();
		moved.video.renditions.get_mut("360p").unwrap().track = Some("1080p".to_string());
		let at = Timestamp::from_micros(10_020_000).unwrap();
		recording.catalog.update(&moved, at).unwrap();
		for second in 10..20 {
			group(&recording.sources["1080p"].media, second * 1_000, 1_000, &idr());
		}
		let store = recording.finish().await;
		let replay = Replay::open(&store, CACHE).await;
		let body = replay.vod("360p", ..).await.unwrap();
		assert!(complete(&body), "{body}");
		let whole = listed(&body);
		assert!(whole.iter().all(|segment| !segment.gap), "{body}");
		let span: f64 = whole.iter().map(|segment| segment.duration).sum();
		assert_eq!(span, 20.0, "{body}");
		let mut keyframes = 0;
		for segment in &whole {
			let (_, media) = replay.play("360p", segment).await;
			keyframes += media.windows(idr().len()).filter(|bytes| **bytes == idr()).count();
		}
		assert_eq!(keyframes, 20, "{body}");
		ranges_agree(&replay, "360p").await;
	}
}

/// A catalog that moved a rendition to a track nobody published leaves the media before it playing.
#[tokio::test(start_paused = true)]
async fn a_move_to_a_track_never_published_keeps_the_rest() {
	let mut recording = Recording::with_catalog(avc_catalog()).await;
	for second in 0..10 {
		group(&recording.sources["360p"].media, second * 1_000, 1_000, &idr());
	}
	let mut moved = avc_catalog();
	moved.video.renditions.get_mut("360p").unwrap().track = Some("360p/1".to_string());
	(recording.catalog)
		.update(&moved, Timestamp::from_secs(10).unwrap())
		.unwrap();
	let store = recording.finish().await;
	let replay = Replay::open(&store, CACHE).await;
	let body = replay.vod("360p", ..).await.unwrap();
	assert!(complete(&body), "{body}");
	assert_eq!(numbers(&listed(&body)), (0..5).map(|n| (n, false)).collect::<Vec<_>>());
}

/// Media recorded under a config HLS can't serve lists as gaps, with every segment reaching into
/// it, and the rest plays. Every range lists the same media, wherever it starts.
#[tokio::test(start_paused = true)]
async fn an_unservable_config_lists_as_gaps() {
	for first in [0, 9] {
		let mut unservable = avc_catalog();
		let config = unservable.video.renditions.get_mut("360p").unwrap();
		config.container = hang::catalog::Container::Cts;
		let initial = if first == 0 { unservable.clone() } else { avc_catalog() };
		let mut recording = Recording::with_catalog(initial).await;
		if first > 0 {
			let at = Timestamp::from_micros(first * 1_000_000).unwrap();
			recording.catalog.update(&unservable, at).unwrap();
		}
		// Both changes land halfway through a segment.
		let at = Timestamp::from_micros(31_000_000).unwrap();
		recording.catalog.update(&avc_catalog(), at).unwrap();
		for second in 0..40 {
			group(&recording.sources["360p"].media, second * 1_000, 1_000, &idr());
		}
		let store = recording.finish().await;
		let replay = Replay::open(&store, CACHE).await;

		let body = replay.vod("360p", ..).await.unwrap();
		assert!(complete(&body), "{body}");
		let whole = listed(&body);
		assert!(whole.iter().all(|segment| segment.duration == 2.0), "{body}");
		let media: Vec<_> = whole.iter().filter(|segment| !segment.gap).collect();
		let played: Vec<_> = media.iter().map(|segment| segment.number).collect();
		assert_eq!(played, (0..first / 2).chain(16..20).collect::<Vec<_>>(), "{body}");

		let cold = Replay::open(&store, CACHE).await;
		for segment in &media {
			cold.play("360p", segment).await;
		}
		for start in 0..40 {
			for end in [start + 1, start + 5, start + 11] {
				let body = replay
					.vod("360p", Duration::from_secs(start)..Duration::from_secs(end))
					.await;
				let ranged = body.as_deref().map(listed).unwrap_or_default();
				let ranged: Vec<_> = (ranged.iter().filter(|segment| !segment.gap))
					.map(|segment| &segment.uri)
					.collect();
				let expected: Vec<_> = (media.iter())
					.filter(|segment| segment.number * 2 < end && segment.number * 2 + 2 > start)
					.map(|segment| &segment.uri)
					.collect();
				assert_eq!(ranged, expected, "{start}..{end}");
			}
		}
	}
}

/// A keyframe that changes the picture size without a catalog update starts a segment of its own
/// too, which only its payload shows: one read per keyframe listed, counted as a probe.
#[tokio::test(start_paused = true)]
async fn an_in_band_resize_maps_its_own_init() {
	let mut recording = Recording::new().await;
	recording.add("audio", &[&[0]]);
	for second in 0..12 {
		let width = if second < 7 { 640 } else { 320 };
		group(&recording.sources["360p"].media, second * 1_000, 1_000, &vp8(width));
	}
	let store = recording.finish().await;
	let replay = Replay::serve(&store, CACHE, Config::default()).await;
	let ended = |playlist: &str| playlist.contains("#EXT-X-ENDLIST");
	replay.broadcaster.ready().await;
	let live = replay.playlist_until(Kind::Video, "360p", ended).await;

	let rendition = replay.rendition(Kind::Video, "360p");
	let probes = || rendition.probes.load(std::sync::atomic::Ordering::Relaxed);
	let before = probes();
	let body = replay.vod("360p", secs(4.0)..secs(8.0)).await.unwrap();
	// Segments 2 and 3, two keyframes each.
	assert_eq!(probes() - before, 4, "{body}");
	let whole = listed(&replay.vod("360p", ..).await.unwrap());
	let split: Vec<_> = whole
		.iter()
		.map(|segment| (segment.number, segment.discontinuity))
		.collect();
	assert_eq!(
		split,
		[
			(0, false),
			(1, false),
			(2, false),
			(3, false),
			(3, true),
			(4, false),
			(5, false)
		],
		"{live}"
	);
	for segment in &whole {
		replay.play("360p", segment).await;
	}
	ranges_agree(&replay, "360p").await;
}

/// Groups off the grid, a pause, and a long group list alike in every range, each range reading
/// as far past its end as placing its last segment takes.
#[tokio::test(start_paused = true)]
async fn off_grid_groups_agree_in_every_range() {
	let mut recording = Recording::with_catalog(avc_catalog()).await;
	let video = recording.sources["360p"].media.clone();
	// Which segment a group past a line belongs to depends on where it ends or its successor
	// starts, here well past the next line.
	for (start, length) in [
		(0, 1_700),
		(1_700, 1_900),
		(3_600, 5_100),
		(8_700, 2_000),
		(10_700, 500),
		(11_200, 1_900),
		(13_100, 1_900),
		// A pause the publisher declared.
		(23_300, 2_100),
		(25_400, 7_000),
		(32_400, 900),
	] {
		if start == 23_300 {
			video.requests().skip_groups(15_000_000..23_300_000);
		}
		group(&video, start, length, &idr());
	}
	recording.add("audio", &[&[0]]);
	let store = recording.finish().await;
	let replay = Replay::open(&store, CACHE).await;
	let whole = listed(&replay.vod("360p", ..).await.unwrap());
	let span: f64 = whole.iter().map(|segment| segment.duration).sum();
	assert!((span - 33.3).abs() < 0.001, "{whole:#?}");
	let gaps: Vec<_> = whole
		.iter()
		.filter(|segment| segment.gap)
		.map(|segment| segment.number)
		.collect();
	assert_eq!(
		gaps,
		[3, 4, 8, 9, 10, 11, 14, 15],
		"the long groups' and the pause's: {whole:#?}"
	);
	for segment in whole.iter().filter(|segment| !segment.gap) {
		replay.play("360p", segment).await;
	}
	ranges_agree(&replay, "360p").await;
}

/// A growing recording's playlist lists what is complete so far without waiting for more, and a
/// range already recorded past is as final as a finished one's.
#[tokio::test(start_paused = true)]
async fn a_growing_recording_lists_what_it_holds() {
	let mut recording = segments(10).await;
	recording.stored().await;
	let replay = Replay::open(&recording.store, CACHE).await;
	for name in ["1080p", "audio"] {
		let body = replay.vod(name, ..).await.unwrap();
		assert!(!complete(&body), "{body}");
		assert_eq!(tag(&body, "TARGETDURATION"), Some("4"), "what a live segment may last");
		// A reload downloads no keyframe again.
		let kind = if name == "audio" { Kind::Audio } else { Kind::Video };
		let rendition = replay.rendition(kind, name);
		let probes = || rendition.probes.load(std::sync::atomic::Ordering::Relaxed);
		let probed = probes();
		assert_eq!(replay.vod(name, ..).await.unwrap(), body);
		assert_eq!(probes(), probed, "{name}");
		let numbers = numbers(&listed(&body));
		let expected: Vec<_> = (0..10).map(|n| (n, false)).collect();
		assert!(numbers == expected || numbers == expected[..9], "{body}");
		let body = replay.vod(name, secs(4.0)..secs(8.0)).await.unwrap();
		assert!(complete(&body), "{body}");
		assert!(replay.vod(name, secs(100.0)..).await.is_none());
	}
	add_segment(&mut recording, 10);
	let store = recording.finish().await;
	let replay = Replay::open(&store, CACHE).await;
	let body = replay.vod("1080p", ..).await.unwrap();
	assert!(complete(&body), "{body}");
	assert_eq!(listed(&body).len(), 11);
}

#[cfg(feature = "server")]
async fn get(app: &axum::Router, uri: &str) -> (axum::http::StatusCode, Bytes) {
	use tower::ServiceExt;

	let request = axum::extract::Request::builder().uri(uri);
	let response = app
		.clone()
		.oneshot(request.body(axum::body::Body::empty()).unwrap())
		.await;
	let response = response.unwrap();
	let status = response.status();
	let body = axum::body::to_bytes(response.into_body(), usize::MAX).await.unwrap();
	(status, body)
}

/// A track that has published nothing yet lists as holding nothing, rather than hold the request
/// until it does.
#[tokio::test(start_paused = true)]
async fn a_silent_track_lists_nothing() {
	let recording = Recording::new().await;
	let broadcaster = source(&recording).await;
	let vod = broadcaster.rendition(Kind::Video, "360p").unwrap().vod(..);
	let rendered = kio::clock::timeout(Duration::from_secs(20), vod.render(None)).await;
	assert!(rendered.expect("it stops waiting").unwrap().is_none());
}

/// A recording plays, by its live playlists and by range, though its publisher emptied the catalog
/// before ending, and though an update in the middle can't be read.
#[tokio::test(start_paused = true)]
async fn the_catalog_a_recording_ends_with_hides_nothing() {
	let mut recording = segments(10).await;
	recording.stored().await;
	let mut again = catalog();
	again.video.renditions.get_mut("360p").unwrap().bitrate = Some(1_000_000);
	let counting = recording.counting.clone();
	let at = |secs: u64| Timestamp::from_secs(secs).unwrap();
	recording.catalog.update(&again, at(9)).unwrap();
	recording.stored().await;
	let mut emptied = hang::Catalog::default();
	emptied.sync = again.sync;
	recording.catalog.update(&emptied, at(20)).unwrap();
	let store = recording.finish().await;
	let updates: Vec<_> = futures::TryStreamExt::try_collect::<Vec<_>>(counting.list(None))
		.await
		.unwrap()
		.into_iter()
		.map(|object| object.location.to_string())
		.filter(|path| path.contains("catalog%2Ejson/0"))
		.collect();
	assert_eq!(updates.len(), 3, "{updates:?}");
	for broken in [vec![], vec![updates[1].clone()]] {
		counting.fail(&broken);
		let replay = Replay::open(&store, CACHE).await;
		for name in ["360p", "audio"] {
			let body = replay.vod(name, ..).await.unwrap();
			assert!(complete(&body), "{body}");
			assert_eq!(numbers(&listed(&body)), (0..10).map(|n| (n, false)).collect::<Vec<_>>());

			let kind = if name == "audio" { Kind::Audio } else { Kind::Video };
			let ended = |playlist: &str| playlist.contains("#EXT-X-ENDLIST");
			let live = listed(&replay.playlist_until(kind, name, ended).await);
			assert_eq!(numbers(&live), (2..10).map(|n| (n, false)).collect::<Vec<_>>());
			for segment in &live {
				replay.play(name, segment).await;
			}
		}
		#[cfg(feature = "server")]
		for query in ["", "?start=0"] {
			// A server that has yet to read back answers its first request all the same.
			let mut uri = format!("/rec/master.m3u8{query}");
			let replay = Replay::open(&store, CACHE).await;
			for _ in 0..2 {
				let app = crate::Server::new(replay.served.origin.consume(), Default::default()).router();
				let (status, body) = get(&app, &uri).await;
				assert_eq!(status, axum::http::StatusCode::OK, "{uri}: {body:?}");
				let body = String::from_utf8(body.to_vec()).unwrap();
				if let Some(media) = body.lines().find(|line| line.contains("video/360p/media.m3u8")) {
					uri = format!("/rec/{media}");
				}
			}
			assert!(uri.contains("media.m3u8"), "{uri}");
		}
	}
}

/// A request that lands between a cold broadcaster reading an emptied catalog and learning it ended
/// waits for the last catalog that listed something.
#[cfg(feature = "server")]
#[tokio::test(start_paused = true)]
async fn a_rendition_is_found_while_an_emptied_catalog_ends() {
	let mut recording = segments(4).await;
	let mut emptied = hang::Catalog::default();
	emptied.sync = catalog().sync;
	(recording.catalog)
		.update(&emptied, Timestamp::from_secs(8).unwrap())
		.unwrap();
	let (origin, _driver) = moq_net::origin::Producer::new(moq_net::origin::Config::default());
	let source = moq_mux::Source::new(origin.consume(), recording.broadcast.consume());
	let broadcaster = Broadcaster::spawned(source, Config::default());
	let mut found = std::pin::pin!(broadcaster.found(Kind::Video, "360p"));
	let waiting = kio::clock::timeout(Duration::from_secs(1), &mut found).await;
	assert!(waiting.is_err(), "nothing says the rendition was never listed");
	let _finished = recording.catalog.finish().unwrap();
	let found = kio::clock::timeout(Duration::from_secs(1), found).await;
	assert!(found.expect("the catalog ended").is_some());
}

/// `?start=` and `?end=` on the master or a media playlist ask for a range, every URL of which any
/// server answers.
#[cfg(feature = "server")]
#[tokio::test(start_paused = true)]
async fn a_server_answers_ranges() {
	use axum::http::StatusCode;

	let text = |body: Bytes| String::from_utf8(body.to_vec()).unwrap();
	let store = segments(20).await.finish().await;
	let replay = Replay::open(&store, CACHE).await;
	let app = crate::Server::new(replay.served.origin.consume(), Default::default()).router();

	let (status, master) = get(&app, "/rec/master.m3u8?jwt=x&start=4.5&end=9").await;
	assert_eq!(status, StatusCode::OK);
	let master = text(master);
	let media = (master.lines())
		.find(|line| line.contains("video/360p/media.m3u8"))
		.unwrap();
	assert!(media.ends_with("?jwt=x&start=4.5&end=9"), "{master}");
	let media = format!("/rec/{media}");

	let (status, body) = get(&app, &media).await;
	assert_eq!(status, StatusCode::OK);
	let body = text(body);
	assert!(complete(&body), "{body}");
	let segments: Vec<_> = body.lines().filter(|line| !line.starts_with('#')).collect();
	assert_eq!(segments.len(), 3, "segments 2 to 4: {body}");
	assert!(segments.iter().all(|uri| uri.ends_with(".m4s?jwt=x")), "{body}");
	let map = body
		.lines()
		.find_map(|line| line.strip_prefix("#EXT-X-MAP:URI=\""))
		.unwrap();
	let map = map.trim_end_matches('"');
	assert!(map.ends_with(".mp4?jwt=x"), "{body}");

	let cold = Replay::open(&store, CACHE).await;
	let cold = crate::Server::new(cold.served.origin.consume(), Default::default()).router();
	let base = media.rsplit_once('/').unwrap().0;
	// Each replay is a publisher of its own.
	let master = text(get(&cold, "/rec/master.m3u8").await.1);
	let media = (master.lines())
		.find(|line| line.contains("video/360p/media.m3u8"))
		.unwrap();
	let cold_base = format!("/rec/{}", media.rsplit_once('/').unwrap().0);
	for uri in segments.iter().chain([&map]) {
		let (status, warm) = get(&app, &format!("{base}/{uri}")).await;
		assert_eq!(status, StatusCode::OK, "{uri}");
		assert_eq!(
			get(&cold, &format!("{cold_base}/{uri}")).await,
			(StatusCode::OK, warm),
			"{uri}"
		);
	}

	let path = format!("{base}/media.m3u8");
	let ask = async |query: &str| get(&app, &format!("{path}?{query}")).await;
	let count = |body: Bytes| text(body).matches("#EXTINF").count();
	for (query, listed) in [
		("start=0", 20),
		("end=4", 2),
		("start=30", 5),
		("start=1.999999999&end=2", 1),
	] {
		let (status, body) = ask(query).await;
		assert_eq!((status, count(body)), (StatusCode::OK, listed), "{query}");
	}
	for query in [
		"start=",
		"start=-1",
		"end=1e3",
		"start=.5",
		"start=1.0000000001",
		"start=4&end=4",
		"end=0",
	] {
		assert_eq!(ask(query).await.0, StatusCode::BAD_REQUEST, "{query}");
	}
	assert_eq!(ask("start=100").await.0, StatusCode::NOT_FOUND);
	assert_eq!(get(&app, "/rec/master.m3u8?start=x").await.0, StatusCode::BAD_REQUEST);
	let live = text(get(&app, &path).await.1);
	assert!(
		!live.contains("PLAYLIST-TYPE"),
		"without a range it stays the live playlist: {live}"
	);
}

/// A cold server answers recorded resources from only the rendition requested, then starts all
/// root watchers when a live resource is requested.
#[cfg(feature = "server")]
#[tokio::test(start_paused = true)]
async fn a_cold_server_reads_recorded_resources_without_live_watchers() {
	use crate::server::{Request, Server};
	use axum::http::StatusCode;

	let (recording, _) = avc_recording(40).await;
	let counting = recording.counting.clone();
	let store = recording.finish().await;
	let served = Served::open(&store, CACHE).await;
	let server = Server::new(served.origin.consume(), Default::default());
	let text = |body: Bytes| String::from_utf8(body.to_vec()).unwrap();
	let read = |response: axum::response::Response| async move {
		(
			response.status(),
			axum::body::to_bytes(response.into_body(), usize::MAX).await.unwrap(),
		)
	};
	let parse = |path: &str| {
		let path = path.split_once('?').map_or(path, |(path, _)| path);
		Route::parse(path).unwrap_or_else(|| panic!("invalid test route {path}"))
	};
	fn request<'a>(path: &'a str) -> Request<'a> {
		Request::new(path.split_once('?').map(|(_, query)| query))
	}

	let recorded_start = kio::clock::now();
	let (status, master) = read(
		server
			.respond(&parse("/rec/master.m3u8"), Request::new(Some("start=0")))
			.await,
	)
	.await;
	let master = text(master);
	assert_eq!(status, StatusCode::OK, "{master}");
	let reads = counting.media();
	assert!(reads.is_empty(), "recorded master read media: {reads:?}");
	let media = master
		.lines()
		.find(|line| line.contains("video/360p/media.m3u8"))
		.unwrap();
	let media_route = format!("/rec/{media}");
	let (status, media_body) = read(server.respond(&parse(&media_route), request(&media_route)).await).await;
	let media_body = text(media_body);
	assert_eq!(status, StatusCode::OK, "{media_body}");
	let media_reads = counting.media();
	assert!(!media_reads.is_empty());
	assert!(
		media_reads.iter().all(|(path, _)| path.starts_with("rec/360p/")),
		"{media_reads:?}"
	);
	let init = media_body
		.lines()
		.find_map(|line| line.strip_prefix("#EXT-X-MAP:URI=\""))
		.unwrap()
		.trim_end_matches('\"')
		.to_string();
	let segment = media_body
		.lines()
		.find(|line| !line.starts_with('#'))
		.unwrap()
		.to_string();
	let base = media_route.rsplit_once('/').unwrap().0;
	for path in [init, segment] {
		let route = format!("{base}/{path}");
		let (status, _) = read(server.respond(&parse(&route), request(&route)).await).await;
		assert_eq!(status, StatusCode::OK, "{route}");
		let reads = counting.media();
		assert!(reads.iter().all(|(path, _)| path.starts_with("rec/360p/")), "{reads:?}");
	}

	let (status, live_master) = read(server.respond(&parse("/rec/master.m3u8"), Request::new(None)).await).await;
	let live_master = text(live_master);
	assert_eq!(status, StatusCode::OK, "{live_master}");
	for name in ["360p", "1080p", "audio"] {
		assert!(
			live_master.contains(&format!("{name}/media.m3u8")),
			"{name}: {live_master}"
		);
	}
	assert!(
		recorded_start.elapsed() < crate::server::READY_TIMEOUT,
		"recorded requests stalled"
	);
	let live_reads = counting.media();
	for name in ["1080p", "audio"] {
		assert!(
			live_reads
				.iter()
				.any(|(path, _)| path.starts_with(&format!("rec/{name}/"))),
			"live request did not start {name} watcher: {live_reads:?}"
		);
	}
}

/// A rendition whose live window can't read its newest object still plays by range.
#[cfg(feature = "server")]
#[tokio::test(start_paused = true)]
async fn a_recorded_master_lists_past_an_unreadable_window() {
	let (recording, _) = avc_recording(20).await;
	let counting = recording.counting.clone();
	let store = recording.finish().await;
	counting.fail(&[format!("rec/360p/{:019}-", 32_000_000)]);
	let replay = Replay::open(&store, CACHE).await;
	let app = crate::Server::new(replay.served.origin.consume(), Default::default()).router();

	for (query, video) in [("", false), ("?start=0", true), ("?end=8", true)] {
		let (status, master) = get(&app, &format!("/rec/master.m3u8{query}")).await;
		assert_eq!(status, axum::http::StatusCode::OK);
		let master = String::from_utf8(master.to_vec()).unwrap();
		assert!(master.contains("audio/audio/media.m3u8"), "{master}");
		assert_eq!(master.contains("video/360p/media.m3u8"), video, "{query}: {master}");
	}
}

/// Export `recording`'s source itself, rather than what it stored.
async fn source(recording: &Recording) -> Broadcaster {
	let (origin, _driver) = moq_net::origin::Producer::new(moq_net::origin::Config::default());
	let source = moq_mux::Source::new(origin.consume(), recording.broadcast.consume());
	let broadcaster = Broadcaster::spawned(source, Config::default());
	while broadcaster.rendition(Kind::Video, "360p").is_none() {
		kio::clock::sleep(Duration::from_millis(1)).await;
	}
	broadcaster
}

/// Groups declared skipped, however late, leave the segments around them whole, while a segment
/// next to groups that are only missing is named apart from the whole one another server may hold.
#[tokio::test(start_paused = true)]
async fn a_late_skip_lists_as_a_skip() {
	for skipped in [true, false] {
		let mut recording = Recording::with_catalog(avc_catalog()).await;
		let mut video = recording.sources.remove("360p").unwrap().media;
		let requests = video.requests();
		for start in [0, 1_000, 2_000] {
			group(&video, start, 1_000, &idr());
		}
		// Nothing says yet why the rest of segment 1 is missing.
		requests.drop_groups(3_000_000..9_000_000).unwrap();
		for start in [9_000, 10_000] {
			group(&video, start, 1_000, &idr());
		}
		// The recording ends in a pause.
		requests.drop_groups(11_000_000..14_000_000).unwrap();
		if skipped {
			requests.skip_groups(3_000_000..9_000_000);
			requests.skip_groups(11_000_000..14_000_000);
		}
		video.finish_at(track::Position::group(14_000_000)).unwrap();
		drop((requests, video));

		let render = async |broadcaster: &Broadcaster| {
			let vod = broadcaster.rendition(Kind::Video, "360p").unwrap().vod(..);
			let rendered = kio::clock::timeout(Duration::from_secs(20), vod.render(None)).await;
			rendered.expect("nothing is left to wait for").unwrap().unwrap()
		};
		let live = render(&source(&recording).await).await;
		recording.add("audio", &[&[0]]);
		// A version 2 archive stores no skips, and knows only that nothing follows its newest group.
		let store = recording.finish().await;
		let archived = render(&Replay::open(&store, CACHE).await.broadcaster).await;
		let mut timings = Vec::new();
		for (body, skipped, ended) in [(live, skipped, skipped), (archived, false, true)] {
			assert!(complete(&body), "{body}");
			let whole = listed(&body);
			let mut expected = vec![(0, false), (1, false), (2, true), (3, true), (4, false), (5, false)];
			let mut names = vec![true, skipped, true, true, skipped, ended];
			if !ended {
				// Nothing says the track's last groups aren't merely missing.
				expected.push((6, true));
				names.push(true);
			}
			assert_eq!(numbers(&whole), expected, "{body}");
			let name = |segment: &Listed| segment.uri.split('.').next().unwrap().to_string();
			let plain: Vec<_> = whole.iter().map(|segment| name(segment) == name(&whole[0])).collect();
			assert_eq!(plain, names, "{body}");
			timings.push(whole.iter().map(|segment| segment.duration).take(5).sum::<f64>());
		}
		assert_eq!(timings[0], timings[1], "either way what follows plays at the same time");
	}
}

/// A range no playlist can list fails rather than being cut short, and one with nothing to place
/// its groups by says so.
#[tokio::test(start_paused = true)]
async fn a_range_past_the_limits_is_refused() {
	let mut untimed = avc_catalog();
	untimed.video.renditions.get_mut("1080p").unwrap().track = Some("untimed".to_string());
	let recording = Recording::with_catalog(untimed).await;
	let _untimed = recording
		.broadcast
		.create_track("untimed", track::Info::default())
		.unwrap();
	let video = &recording.sources["360p"].media;
	group(video, 0, 1_000, &idr());
	// Four days on.
	group(video, 4 * 86_400_000, 1_000, &idr());

	let broadcaster = source(&recording).await;
	let rendition = broadcaster.rendition(Kind::Video, "360p").unwrap();
	let refused = rendition.vod(..).render(None).await.unwrap_err();
	assert!(matches!(refused, crate::Error::RangeTooLong), "{refused}");
	assert!(refused.is_range_refused());
	// Within it, a range lists.
	let day = 86_400.0;
	let body = rendition
		.vod(secs(day)..secs(day + 4.0))
		.render(None)
		.await
		.unwrap()
		.unwrap();
	assert_eq!(numbers(&listed(&body)), [(43_200, true), (43_201, true)], "{body}");

	let rendition = broadcaster.rendition(Kind::Video, "1080p").unwrap();
	let refused = rendition.vod(..).render(None).await.unwrap_err();
	assert!(
		matches!(&refused, crate::Error::UntimedTrack { track } if track == "untimed"),
		"{refused}"
	);
	assert!(refused.is_range_refused());
}

/// A recorded master lists a rendition disabled by the time the recording ended, which the live one
/// leaves out.
#[cfg(feature = "server")]
#[tokio::test(start_paused = true)]
async fn a_recorded_master_lists_a_disabled_rendition() {
	let mut recording = segments(10).await;
	let mut disabled = catalog();
	disabled.video.renditions.get_mut("360p").unwrap().enabled = false;
	(recording.catalog)
		.update(&disabled, Timestamp::from_secs(20).unwrap())
		.unwrap();
	let store = recording.finish().await;
	let replay = Replay::open(&store, CACHE).await;
	let app = crate::Server::new(replay.served.origin.consume(), Default::default()).router();
	for (query, video) in [("", false), ("?start=0", true)] {
		let (_, master) = get(&app, &format!("/rec/master.m3u8{query}")).await;
		let master = String::from_utf8(master.to_vec()).unwrap();
		assert!(master.contains("video/1080p/media.m3u8"), "{master}");
		assert_eq!(master.contains("video/360p/media.m3u8"), video, "{query}: {master}");
	}
}

/// A catalog that ends naming only includes isn't empty, so nothing it dropped is recalled.
#[cfg(feature = "server")]
#[tokio::test(start_paused = true)]
async fn a_catalog_of_includes_recalls_nothing() {
	let mut recording = segments(4).await;
	let mut includes = hang::Catalog::default();
	includes.sync = catalog().sync;
	let include = hang::catalog::Include::new(moq_net::path::Relative::new("./child").unwrap());
	includes.include.insert("other".to_string(), include);
	(recording.catalog)
		.update(&includes, Timestamp::from_secs(8).unwrap())
		.unwrap();
	let store = recording.finish().await;
	let replay = Served::open(&store, CACHE).await;
	let app = crate::Server::new(replay.origin.consume(), Default::default()).router();
	let (status, master) = get(&app, "/rec/master.m3u8").await;
	assert_eq!(status, axum::http::StatusCode::NOT_FOUND, "{master:?}");
}
