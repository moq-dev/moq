use std::task::Poll;

use bytes::Bytes;
use futures::FutureExt;
use hang::catalog::{AudioCodec, AudioConfig, JsonConfig, Mode, TextConfig, TextFormat, VideoConfig};

use crate::container::Kind;

type Video = crate::container::Producer<super::hang::Wire, VideoConfig>;

fn producer() -> (moq_net::broadcast::Producer, super::Producer) {
	let mut broadcast = moq_net::broadcast::Info::new().produce();
	let catalog = super::Producer::new(&mut broadcast, Default::default()).unwrap();
	(broadcast, catalog)
}

fn track(broadcast: &moq_net::broadcast::Producer, name: &str) -> moq_net::track::Producer {
	broadcast.create_track(name, None).unwrap()
}

fn vp8() -> VideoConfig {
	VideoConfig::new(hang::catalog::VideoCodec::VP8)
}

fn video(
	broadcast: &moq_net::broadcast::Producer,
	reserved: &super::Reserved,
	name: &str,
	config: impl Into<Option<VideoConfig>>,
) -> crate::Result<Video> {
	let wire = super::hang::Wire::legacy(Kind::Video);
	reserved.video(track(broadcast, name), wire, config)
}

/// A config whose description takes `bytes`, twice that in the hang catalog's hex.
fn described(bytes: usize) -> VideoConfig {
	let mut config = vp8();
	config.description = Some(Bytes::from(vec![0xab; bytes]));
	config
}

fn too_many(err: crate::Error) -> bool {
	matches!(err, crate::Error::Hang(hang::Error::TooManyRenditions(256)))
}

fn too_large(err: crate::Error) -> bool {
	matches!(err, crate::Error::Hang(hang::Error::TooLarge(1048576)))
}

/// What each catalog track reads as now.
fn read(broadcast: &moq_net::broadcast::Producer) -> [super::hang::Catalog; 2] {
	let waiter = kio::Waiter::noop();
	let track = |name| broadcast.consume().track(name).unwrap();
	let mut hang = super::hang::Consumer::<()>::new(track(hang::Catalog::DEFAULT_NAME));
	let msf = track(moq_msf::DEFAULT_NAME).subscribe(None);
	let mut msf = super::msf::Consumer::<()>::new(msf.now_or_never().unwrap().unwrap());
	let Poll::Ready(Ok(Some(hang))) = hang.poll_next(&waiter) else {
		panic!("no hang catalog");
	};
	let Poll::Ready(Ok(Some(msf))) = msf.poll_next(&waiter) else {
		panic!("no MSF catalog");
	};
	[hang.value, msf.value]
}

#[test]
fn the_limits_match_the_shared_fixture() {
	let limits: serde_json::Value =
		serde_json::from_str(include_str!("../../../hang/fixtures/catalog-limits.json")).unwrap();
	assert_eq!(limits["bytes"], super::producer::MAX_BYTES);
	assert_eq!(limits["renditions"], super::producer::MAX_RENDITIONS);
}

/// Names held by unpublished tracks count, so a source declaring too many fails as it does.
#[test]
fn the_257th_media_rendition_is_refused() {
	let _clock = crate::clock::mock();
	let (broadcast, catalog) = producer();
	let reserved = catalog.reserve();
	let mut videos: Vec<_> = (0..254)
		.map(|i| video(&broadcast, &reserved, &format!("v{i}"), (i % 2 == 0).then(vp8)).unwrap())
		.collect();
	let audio = AudioConfig::new(AudioCodec::Opus, 48_000, 2);
	let wire = || super::hang::Wire::legacy(Kind::Audio);
	let _audio = reserved.audio(track(&broadcast, "a"), wire(), audio).unwrap();
	let _text = reserved
		.text(track(&broadcast, "t"), wire(), TextConfig::new(TextFormat::Vtt))
		.unwrap();

	assert!(too_many(video(&broadcast, &reserved, "over", vp8()).err().unwrap()));
	assert!(too_many(video(&broadcast, &reserved, "lazy", None).err().unwrap()));
	// A data track is no rendition.
	let info = catalog.track_info(hang::catalog::PRIORITY.catalog);
	let data = broadcast.create_track("data", info).unwrap();
	let _data = catalog
		.json_stream::<serde_json::Value>(data, JsonConfig::new(Mode::Stream))
		.unwrap();

	// One leaving makes room for another, and every one is published.
	videos.pop();
	videos.push(video(&broadcast, &reserved, "next", None).unwrap());
	for video in &mut videos {
		video.set(vp8()).unwrap();
	}
	drop(reserved);
	for read in read(&broadcast) {
		assert_eq!(
			(
				read.video.renditions.len(),
				read.audio.renditions.len(),
				read.text.renditions.len()
			),
			(254, 1, 1)
		);
	}
}

/// A decoder change moves a track to a new name, which a full catalog has room for.
#[test]
fn a_full_catalog_takes_a_decoder_change() {
	let _clock = crate::clock::mock();
	let (broadcast, catalog) = producer();
	let reserved = catalog.reserve();
	let mut videos: Vec<_> = (0..256)
		.map(|i| video(&broadcast, &reserved, &format!("v{i}"), vp8()).unwrap())
		.collect();
	drop(reserved);

	let mut config = vp8();
	config.coded_width = Some(640);
	config.coded_height = Some(360);
	config.codec = "avc3.42c01e".parse().unwrap();
	videos[7].reconfigure(config).unwrap();
	assert_eq!(videos[7].name(), "v7/1");
	for read in read(&broadcast) {
		assert_eq!(read.video.renditions.len(), 256);
		assert!(read.video.renditions.contains_key("v7/1"));
		assert!(!read.video.renditions.contains_key("v7"));
	}

	// One the catalog has no room for leaves the old track listed and writable.
	let mut config = described(600 * 1024);
	config.codec = "avc1.42c01e".parse().unwrap();
	assert!(too_large(videos[7].reconfigure(config).unwrap_err()));
	assert_eq!(videos[7].name(), "v7/1");
	assert!(catalog.snapshot().video.renditions.contains_key("v7/1"));
	videos[7].modify().unwrap().commit().unwrap();
}

/// Refused as it is declared, live or not, with the renditions before it untouched.
#[test]
fn a_rendition_past_the_size_limit_is_refused() {
	let _clock = crate::clock::mock();
	for live in [false, true] {
		let (broadcast, catalog) = producer();
		let reserved = catalog.reserve();
		let hold = (!live).then(|| reserved.clone());
		let _first = video(&broadcast, &reserved, "first", described(300 * 1024)).unwrap();
		drop(reserved);

		// Too large alone, and too large beside the first.
		for bytes in [600 * 1024, 300 * 1024] {
			let refused = video(&broadcast, &catalog.reserve(), &format!("v{bytes}"), described(bytes));
			assert!(too_large(refused.err().unwrap()), "live: {live}, {bytes} bytes");
		}
		let mut small = video(&broadcast, &catalog.reserve(), "small", described(16)).unwrap();
		// A published one can't grow past it either.
		let label = "x".repeat(600 * 1024);
		assert!(too_large(
			small
				.set({
					let mut config = described(16);
					config.label = Some(label);
					config
				})
				.unwrap_err()
		));

		drop(hold);
		for read in read(&broadcast) {
			let names: Vec<_> = read.video.renditions.keys().map(String::as_str).collect();
			assert_eq!(names, ["first", "small"], "live: {live}");
			assert_eq!(read.video.renditions["small"].label, None);
		}
	}
}

/// Many small entries reach the limit together, whichever format is the larger.
#[test]
fn renditions_together_reach_the_size_limit() {
	let _clock = crate::clock::mock();
	let (broadcast, catalog) = producer();
	let reserved = catalog.reserve();
	let mut videos = Vec::new();
	let refused = loop {
		let name = format!("v{}", videos.len());
		match video(&broadcast, &reserved, &name, described(8 * 1024)) {
			Ok(video) => videos.push(video),
			Err(err) => break err,
		}
	};
	assert!(too_large(refused));
	// 16 KiB of hex each, with the entry around it.
	assert_eq!(videos.len(), 63);
	drop(reserved);
	assert_eq!(read(&broadcast)[0].video.renditions.len(), 63);
}

/// A commit is refused while the initial publish is withheld, rather than failing that publish
/// where nobody can act on it.
#[test]
fn a_withheld_commit_past_the_size_limit_is_refused() {
	let _clock = crate::clock::mock();
	let (broadcast, mut catalog) = producer();
	let reserved = catalog.reserve();
	let _video = video(&broadcast, &reserved, "v", vp8()).unwrap();
	let mut guard = catalog.modify(None).unwrap();
	guard.video.renditions.insert("big".into(), described(600 * 1024));
	assert!(too_large(guard.commit().unwrap_err()));

	// The edit is the caller's to undo, and the publish goes out without it.
	let mut guard = catalog.modify(None).unwrap();
	guard.video.renditions.remove("big");
	guard.commit().unwrap();
	drop(reserved);
	assert_eq!(read(&broadcast)[0].video.renditions.len(), 1);
}

/// A direct edit past any limit is refused before the initial publish as after it.
#[test]
fn an_edit_past_a_limit_is_undone() {
	let _clock = crate::clock::mock();
	for live in [false, true] {
		let (broadcast, mut catalog) = producer();
		let reserved = catalog.reserve();
		let hold = (!live).then(|| reserved.clone());
		let _video = video(&broadcast, &reserved, "v", vp8()).unwrap();
		drop(reserved);
		let before = catalog.snapshot();
		let mut edit = |config: VideoConfig, count: usize| {
			catalog.mutate(
				|catalog| {
					for i in 0..count {
						catalog.video.renditions.insert(format!("e{i}"), config.clone());
					}
				},
				None,
			)
		};
		assert!(too_large(edit(described(600 * 1024), 1).unwrap_err()), "live: {live}");
		assert!(too_many(edit(vp8(), 256).unwrap_err()), "live: {live}");
		let include = catalog.mutate(
			|catalog| {
				for i in 0..257 {
					let broadcast = moq_net::path::Relative::new(&format!("./{i}")).unwrap();
					let include = hang::catalog::Include::new(broadcast);
					catalog.include.insert(format!("i{i}"), include);
				}
			},
			None,
		);
		assert!(
			matches!(include, Err(crate::Error::Hang(hang::Error::TooManyIncludes(256)))),
			"live: {live}"
		);
		assert_eq!(catalog.snapshot(), before);
		drop(hold);
		assert_eq!(read(&broadcast)[0].video.renditions.len(), 1);
	}
}

fn frame(ms: u64, keyframe: bool) -> crate::container::Frame {
	crate::container::Frame {
		timestamp: moq_net::Timestamp::from_millis(ms).unwrap(),
		decode: None,
		payload: Bytes::from_static(&[0; 100]),
		keyframe,
		duration: None,
	}
}

/// A producer whose larger catalog, the MSF one, has `room` bytes left beside `config`, which is
/// listed as `v`. It buffers until `hold` drops.
fn nearly_full(
	config: VideoConfig,
	room: usize,
	live: bool,
) -> (
	moq_net::broadcast::Producer,
	super::Producer<hang::catalog::Extra>,
	Video,
	Option<super::Reserved<hang::catalog::Extra>>,
) {
	let mut broadcast = moq_net::broadcast::Info::new().produce();
	let extra = super::hang::Catalog::<hang::catalog::Extra>::default();
	let mut catalog = super::Producer::new(&mut broadcast, super::Config::default().with_catalog(extra)).unwrap();
	let reserved = catalog.reserve();
	let hold = (!live).then(|| reserved.clone());
	let track = broadcast.create_track("v", catalog.track_info(1)).unwrap();
	let wire = super::hang::Wire::legacy(Kind::Video);
	let video = reserved.video(track, wire, config).unwrap();
	drop(reserved);
	let mut pad = |len: usize| {
		catalog.mutate(
			|catalog| {
				let pad = "x".repeat(len).into();
				catalog.ext.set("com.example.pad", pad).unwrap();
			},
			None,
		)
	};
	pad(0).unwrap();
	// Then as much as fits, found by halving.
	let (mut fits, mut over) = (0, super::producer::MAX_BYTES);
	while over - fits > 1 {
		let middle = (fits + over) / 2;
		match pad(middle) {
			Ok(()) => fits = middle,
			Err(_) => over = middle,
		}
	}
	pad(fits - room).unwrap();
	(broadcast, catalog, video, hold)
}

/// A measurement is optional, so one without room leaves the media going.
#[test]
fn an_estimate_without_room_is_left_out() {
	let _clock = crate::clock::mock();
	// Shorter in MSF, which writes a description as base64, so the hang catalog is the full one.
	let config = || described(1_000);
	for (room, listed) in [(2_000, true), (5, false)] {
		let (_broadcast, catalog, mut video, _hold) = nearly_full(config(), room, true);
		for at in 0..100 {
			video.write(frame(at * 40, at % 25 == 0)).unwrap();
		}
		let framerate = catalog.snapshot().video.renditions["v"].framerate;
		assert_eq!(framerate.is_some(), listed, "{room} bytes of room");
		drop(video.finish().unwrap());
		assert!(catalog.closed().is_none());
	}
}

/// What MSF will declare is measured with the edit that declares it, not at the initial publish.
#[test]
fn a_withheld_declaration_without_room_is_refused() {
	let _clock = crate::clock::mock();
	let (broadcast, catalog, mut video, hold) = nearly_full(vp8(), 0, false);
	let mut config = vp8();
	config.bitrate = Some(5_000_000);
	video.set(config).unwrap_err();
	drop(hold);
	assert!(catalog.closed().is_none());
	assert_eq!(read(&broadcast)[1].video.renditions["v"].bitrate, None);
}

/// The new track is the listed one even when the old track can't be ended.
#[test]
fn a_decoder_change_keeps_a_rendition_when_the_old_track_ended() {
	let _clock = crate::clock::mock();
	let (broadcast, catalog) = producer();
	let mut video = video(&broadcast, &catalog.reserve(), "v", vp8()).unwrap();
	drop(video.track().clone().finish().unwrap());
	let mut config = vp8();
	config.codec = "avc3.42c01e".parse().unwrap();
	video.reconfigure(config).unwrap_err();
	assert_eq!(video.name(), "v/1");
	let listed: Vec<_> = catalog.snapshot().video.renditions.into_keys().collect();
	assert_eq!(listed, ["v/1"]);
}
