use hang::catalog::H264;

use super::*;
use crate::{ResolveOptions, Rung};
use moq_net::bandwidth::Rate;
use moq_video::Size;

fn video(interlaced: bool) -> VideoConfig {
	let mut video = VideoConfig::new(hang::catalog::H264 {
		in_band: true,
		profile: 100,
		constraints: 0,
		level: 40,
	});
	video.coded_width = Some(1920);
	video.coded_height = Some(1080);
	video.interlaced = interlaced;
	video
}

#[tokio::test]
async fn deinterlace_probes_separate_field_and_frame_coding() {
	let mut config = moq_video::decode::Config::new();
	config.backend = moq_video::decode::Backend::Software;
	for first in [true, false] {
		let mut decoders = Decoders::new(config.clone());
		for interlaced in [first, !first, first] {
			assert_eq!(decoders.probe(Codec::H264, &video(interlaced)).await, !interlaced);
		}
	}
}

#[test]
fn resolve_uses_the_ranked_source_and_its_coded_aspect() {
	let low = Rung::new(240, Rate::from_bps(350_000));
	let high = Rung::new(360, Rate::from_bps(600_000));
	let ladder = Ladder::new([high, low]).unwrap();
	let mut catalog = Video::default();
	let mut off = video(false);
	off.enabled = false;
	catalog.insert("off", off).unwrap();
	let mut unsupported = video(false);
	unsupported.codec = VideoCodec::Unknown("vp09.00.10.08".into());
	catalog.insert("unsupported", unsupported).unwrap();
	let mut portrait = video(false);
	portrait.coded_width = Some(721);
	portrait.coded_height = Some(1279);
	catalog.insert("portrait", portrait).unwrap();

	let plan = ladder.resolve(&catalog, &ResolveOptions::default()).unwrap();
	assert_eq!(plan.source, "portrait");
	// The long side rounds to the nearest pixel, then down to even.
	let outputs: Vec<_> = plan
		.rungs
		.iter()
		.map(|r| (Rung::new(r.short_side, r.bitrate), r.size))
		.collect();
	assert_eq!(outputs, [(low, Size::new(240, 426)), (high, Size::new(360, 638))]);
	assert_eq!(ladder.yields(&catalog), [low, high]);

	catalog.renditions.get_mut("portrait").unwrap().enabled = false;
	let plan = ladder.resolve(&catalog, &ResolveOptions::default()).unwrap();
	assert_eq!(plan.source, "off");
	assert_eq!(plan.rungs[1].size, Size::new(640, 360));
}

#[test]
fn resolve_distinguishes_a_filtered_ladder_from_an_unusable_source() {
	let rung = Rung::new(1080, Rate::from_bps(4_000_000));
	let ladder = Ladder::new([rung]).unwrap();
	let mut catalog = Video::default();
	let options = ResolveOptions::default();
	assert!(ladder.resolve(&catalog, &options).is_none());
	for bitrate in [None, Some(rung.bitrate.as_bps())] {
		let mut input = video(false);
		input.bitrate = bitrate;
		catalog.renditions.insert("video".into(), input);
		let plan = ladder.resolve(&catalog, &options).unwrap();
		assert_eq!(plan.source, "video");
		assert!(plan.rungs.is_empty());
		assert!(ladder.yields(&catalog).is_empty());
	}
	catalog.renditions.get_mut("video").unwrap().framerate = Some(f64::NAN);
	assert!(ladder.resolve(&catalog, &options).is_none());
	assert!(ladder.yields(&catalog).is_empty());
}

#[test]
fn deinterlace_changes_the_stream_and_makes_an_equal_size_rung_useful() {
	assert!(!same_stream(&video(false), &video(true)));
	let rung = Rung::new(1080, Rate::from_bps(4_000_000));
	let ladder = Ladder::new([rung]).unwrap();
	let mut catalog = Video::default();
	catalog.insert("video", video(true)).unwrap();
	let plan = ladder.resolve(&catalog, &ResolveOptions::default()).unwrap();
	assert_eq!(plan.rungs[0].size, Size::new(1920, 1080));
	assert_eq!(ladder.yields(&catalog), [rung]);
}

#[test]
fn deinterlace_only_exempts_the_progressive_replacement_from_the_bitrate_cap() {
	let ladder = Ladder::new([
		Rung::new(720, Rate::from_bps(2_000_000)),
		Rung::new(1080, Rate::from_bps(4_000_000)),
	])
	.unwrap();
	let mut input = video(true);
	input.bitrate = Some(1_000_000);
	let enabled = resolve_rungs(&ladder, Deinterlace::Auto, "video", &input).unwrap();
	assert_eq!(enabled.len(), 1);
	assert_eq!(enabled[0].short_side, 1080);
	assert!(
		resolve_rungs(&ladder, Deinterlace::Off, "video", &input)
			.unwrap()
			.is_empty()
	);
}

fn source(width: u32, height: u32, bitrate: Option<u64>) -> VideoConfig {
	let mut config = VideoConfig::new(H264 {
		in_band: true,
		profile: 0x64,
		constraints: 0,
		level: 40,
	});
	config.coded_width = Some(width);
	config.coded_height = Some(height);
	config.bitrate = bitrate;
	config.framerate = Some(30.0);
	config
}

#[test]
fn rungs_inherit_a_disabled_source() {
	let mut source_catalog = moq_mux::catalog::hang::Catalog::default();
	let mut src = source(1280, 720, Some(2_500_000));
	src.enabled = false;
	source_catalog.video.insert("video", src).unwrap();

	let mut published = [Published {
		rung: Resolved {
			name: "video/360p".into(),
			short_side: 360,
			size: moq_video::Size::new(640, 360),
			bitrate: moq_net::bandwidth::Rate::from_bps(600_000),
			codec: moq_video::encode::Codec::H264,
			framerate: Some(moq_video::FrameRate::new(30, 1).unwrap()),
			cadence: crate::catalog::Cadence::All,
			fallback: false,
		},
		entry: source(640, 360, Some(600_000)),
		anchor: Default::default(),
	}];

	inherit(&mut published, &source_catalog.video.renditions["video"]);
	let mut out = moq_mux::catalog::hang::Catalog::default();
	populate(&mut out, &source_catalog, &published, None).unwrap();
	assert!(!out.video.renditions["video/360p"].enabled);

	// Following an enabled input re-enables the rungs.
	let healthy = source(1920, 1080, Some(5_000_000));
	source_catalog.video.insert("healthy", healthy.clone()).unwrap();
	inherit(&mut published, &healthy);
	populate(&mut out, &source_catalog, &published, None).unwrap();
	assert!(out.video.renditions["video/360p"].enabled);
}

#[test]
fn rungs_inherit_the_source_preference() {
	let mut source_catalog = moq_mux::catalog::hang::Catalog::default();
	let mut src = source(1280, 720, Some(2_500_000));
	src.preference = 1;
	source_catalog.video.insert("video", src).unwrap();

	let mut published = [Published {
		rung: Resolved {
			name: "video/360p".into(),
			short_side: 360,
			size: moq_video::Size::new(640, 360),
			bitrate: moq_net::bandwidth::Rate::from_bps(600_000),
			codec: moq_video::encode::Codec::H264,
			framerate: Some(moq_video::FrameRate::new(30, 1).unwrap()),
			cadence: crate::catalog::Cadence::All,
			fallback: false,
		},
		entry: source(640, 360, Some(600_000)),
		anchor: Default::default(),
	}];

	inherit(&mut published, &source_catalog.video.renditions["video"]);
	let mut out = moq_mux::catalog::hang::Catalog::default();
	populate(&mut out, &source_catalog, &published, None).unwrap();
	assert_eq!(out.video.renditions["video/360p"].preference, 1);

	// A source catalog edit that only re-ranks the source carries over to the rungs.
	source_catalog.video.renditions.get_mut("video").unwrap().preference = -1;
	inherit(&mut published, &source_catalog.video.renditions["video"]);
	populate(&mut out, &source_catalog, &published, None).unwrap();
	assert_eq!(out.video.renditions["video/360p"].preference, -1);
}

#[test]
fn rungs_never_upscale() {
	let rungs = crate::Config::default().ladder;
	let resolved = resolve_rungs(&rungs, Deinterlace::Auto, "video", &source(854, 480, Some(3_000_000))).unwrap();
	let names: Vec<_> = resolved.iter().map(|r| r.name.as_str()).collect();
	// A 480p source keeps only the strictly-lower rungs: the 480p rung is
	// admitted only because its bitrate (2.3M) undercuts the source (3M).
	assert_eq!(names, ["video/240p", "video/360p", "video/480p"]);
}

#[test]
fn fractional_and_unknown_source_rates_stay_explicit() {
	let ladder = crate::Config::default().ladder;
	let mut fractional = source(1280, 720, Some(2_500_000));
	fractional.framerate = Some(30_000.0 / 1_001.0);
	let resolved = resolve_rungs(&ladder, Deinterlace::Auto, "video", &fractional).unwrap();
	assert_eq!(
		resolved[0].framerate,
		Some(moq_video::FrameRate::new(30_000, 1_001).unwrap())
	);

	fractional.framerate = None;
	let resolved = resolve_rungs(&ladder, Deinterlace::Auto, "video", &fractional).unwrap();
	assert_eq!(resolved[0].framerate, None);
}

#[test]
fn filtering_preserves_order_across_source_changes() {
	let ladder = Ladder::new([
		Rung::new(720, moq_net::bandwidth::Rate::from_bps(2_500_000)),
		Rung::new(241, moq_net::bandwidth::Rate::from_bps(350_000)),
		Rung::new(480, moq_net::bandwidth::Rate::from_bps(1_200_000)),
		Rung::new(360, moq_net::bandwidth::Rate::from_bps(600_000)),
	])
	.unwrap();
	for (picture, expected) in [
		(source(1920, 1080, None), vec![240, 360, 480, 720]),
		(source(1280, 720, Some(1_000_000)), vec![240, 360]),
		(source(320, 180, None), vec![]),
		(source(1920, 1080, Some(6_000_000)), vec![240, 360, 480, 720]),
	] {
		let resolved = resolve_rungs(&ladder, Deinterlace::Auto, "video", &picture).unwrap();
		assert_eq!(
			resolved.iter().map(|rung| rung.short_side).collect::<Vec<_>>(),
			expected
		);
		assert!(resolved.windows(2).all(|pair| pair[0].bitrate < pair[1].bitrate));
	}
}

#[test]
fn same_short_side_needs_lower_bitrate() {
	let rungs = Ladder::new([Rung::new(480, moq_net::bandwidth::Rate::from_bps(1_200_000))]).unwrap();
	// Unknown source bitrate: a same-short-side rung can't prove it's below.
	assert!(
		resolve_rungs(&rungs, Deinterlace::Auto, "video", &source(854, 480, None))
			.unwrap()
			.is_empty()
	);
	// Source bitrate below the rung: dropped too.
	assert!(
		resolve_rungs(&rungs, Deinterlace::Auto, "video", &source(854, 480, Some(1_000_000)))
			.unwrap()
			.is_empty()
	);
}

#[test]
fn rung_geometry_follows_source_aspect() {
	let resolved = resolve_rungs(
		&Ladder::new([Rung::new(360, moq_net::bandwidth::Rate::from_bps(600_000))]).unwrap(),
		Deinterlace::Auto,
		"video",
		&source(1920, 1080, Some(6_000_000)),
	)
	.unwrap();
	assert_eq!(resolved.len(), 1);
	assert_eq!(resolved[0].size, moq_video::Size::new(640, 360));

	// Vertical video keeps the same pixel count and bitrate as a rotated landscape frame.
	let resolved = resolve_rungs(
		&Ladder::new([Rung::new(360, moq_net::bandwidth::Rate::from_bps(600_000))]).unwrap(),
		Deinterlace::Auto,
		"video",
		&source(1080, 1920, Some(6_000_000)),
	)
	.unwrap();
	assert_eq!(resolved[0].size, moq_video::Size::new(360, 640));
}

#[test]
fn portrait_ladders_use_the_coded_short_side_and_keep_rotation() {
	let ladder = Ladder::new([
		Rung::new(360, moq_net::bandwidth::Rate::from_bps(600_000)),
		Rung::new(720, moq_net::bandwidth::Rate::from_bps(2_500_000)),
	])
	.unwrap();
	for (width, height, rotation, expected) in [
		(1080, 1920, None, [(360, 640), (720, 1280)]),
		(1920, 1080, Some(90.0), [(640, 360), (1280, 720)]),
	] {
		let input = source(width, height, Some(6_000_000));
		let resolved = resolve_rungs(&ladder, Deinterlace::Auto, "video", &input).unwrap();
		let sizes: Vec<_> = resolved
			.iter()
			.map(|rung| (rung.size.width, rung.size.height))
			.collect();
		assert_eq!(sizes, expected);
		let mut catalog = moq_mux::catalog::hang::Catalog::default();
		catalog.video.rotation = rotation;
		let published: Vec<_> = resolved
			.into_iter()
			.map(|rung| Published {
				entry: source(rung.size.width, rung.size.height, Some(rung.bitrate.as_bps())),
				rung,
				anchor: Default::default(),
			})
			.collect();
		let mut output = moq_mux::catalog::hang::Catalog::default();
		populate(&mut output, &catalog, &published, None).unwrap();
		assert_eq!(output.video.rotation, rotation);
		assert_eq!(output.video.renditions.len(), 2);
	}
	// A narrow portrait cannot admit a rung wider than its coded short side.
	assert!(
		resolve_rungs(&ladder, Deinterlace::Auto, "video", &source(320, 1080, None))
			.unwrap()
			.is_empty()
	);
}

/// A publisher that advertises its codec before opening its camera has no dimensions yet, and
/// `run` keeps waiting for a snapshot it can use. Choosing that rendition instead would fail on
/// geometry and terminate the transcode before any rung could create the demand that opens the
/// camera in the first place.
/// Every codec the tests build a rendition in.
fn decodes_all() -> Decoders {
	Decoders::assume(&[Codec::H264, Codec::H265, Codec::Av1])
}

/// An H.265 rendition at `width`x`height`.
fn hevc(width: u32, height: u32) -> VideoConfig {
	let mut config = VideoConfig::new(hang::catalog::H265 {
		in_band: true,
		profile_space: 0,
		profile_idc: 1,
		profile_compatibility_flags: [0x60, 0, 0, 0],
		tier: hang::catalog::Tier::Main,
		level_idc: 120,
		constraint_flags: [0x90, 0, 0, 0, 0, 0],
	});
	config.coded_width = Some(width);
	config.coded_height = Some(height);
	config
}

#[tokio::test]
async fn dimensionless_rendition_is_not_a_source_yet() {
	let mut provisional = source(0, 0, None);
	provisional.coded_width = None;
	provisional.coded_height = None;

	let mut video = Video::default();
	video.renditions.insert("video".to_string(), provisional.clone());
	assert!(matches!(
		choose_source(&video, &mut decodes_all()).await,
		Err(Error::NoSource)
	));

	// The keyframe fills the geometry in, and the same rendition becomes usable.
	video.renditions.insert("video".to_string(), source(1920, 1080, None));
	let (name, chosen) = choose_source(&video, &mut decodes_all()).await.unwrap();
	assert_eq!(name, "video");
	assert_eq!(chosen.coded_width, Some(1920));
}

#[test]
fn source_needs_dimensions() {
	let mut config = source(0, 0, Some(1_000_000));
	config.coded_width = None;
	config.coded_height = None;
	assert!(matches!(
		resolve_rungs(
			&Ladder::new([Rung::new(360, moq_net::bandwidth::Rate::from_bps(600_000))]).unwrap(),
			Deinterlace::Auto,
			"video",
			&config
		),
		Err(Error::SourceDimensions(_))
	));
}

/// An out-of-band parameter-set change changes what the decoder injects ahead
/// of every keyframe, even when the codec string and container stay the same.
#[test]
fn a_new_description_is_a_new_decode_stream() {
	let mut before = source(1920, 1080, Some(6_000_000));
	let VideoCodec::H264(h264) = &mut before.codec else {
		unreachable!()
	};
	h264.in_band = false;
	before.description = Some(bytes::Bytes::from_static(b"old avcC"));

	let mut after = before.clone();
	after.description = Some(bytes::Bytes::from_static(b"new avcC"));

	assert!(!same_stream(&before, &after));
}

/// A rung's entry describes the rung, not the source: the codec string's level and every
/// dimension come from what this rung will encode, since a player picks between rungs on
/// exactly those fields before a single frame exists.
/// A transcode on openh264, so a probe is deterministic and never touches a hardware backend.
fn software() -> crate::Config {
	crate::Config {
		encoder: crate::Encoder {
			backend: moq_video::encode::Backend::Software,
			..Default::default()
		},
		..Default::default()
	}
}

#[tokio::test]
async fn rung_entry_describes_the_rung() {
	let rung = Resolved {
		name: "video/360p".to_string(),
		short_side: 360,
		size: moq_video::Size::new(640, 360),
		bitrate: moq_net::bandwidth::Rate::from_bps(600_000),
		codec: moq_video::encode::Codec::H264,
		framerate: Some(moq_video::FrameRate::new(30, 1).unwrap()),
		cadence: crate::catalog::Cadence::All,
		fallback: false,
	};
	let mut source = source(1920, 1080, Some(6_000_000));
	source.optimize_for_latency = Some(true);

	let entry = rung_entry(&rung, &source, &software()).await.unwrap();

	// Read out of the encoder that will serve this rung, so the entry describes the rung rather
	// than the source: a player picks between rungs on exactly these fields, before a single
	// frame of any of them exists.
	let hang::catalog::VideoCodec::H264(h264) = &entry.codec else {
		panic!("expected H.264, got {}", entry.codec)
	};
	assert!(h264.in_band, "an avc3 rung carries its parameter sets in band");
	assert_eq!(entry.coded_width, Some(640));
	assert_eq!(entry.coded_height, Some(360));
	assert_eq!(entry.bitrate, Some(600_000));
	assert_eq!(entry.framerate, Some(30.0));
	// Inherited from the source: latency is a property of the stream, not the ladder.
	assert_eq!(entry.optimize_for_latency, Some(true));
}

#[tokio::test]
async fn an_unknown_rate_stays_unknown_after_probe() {
	let rung = Resolved {
		name: "video/360p".to_string(),
		short_side: 360,
		size: moq_video::Size::new(640, 360),
		bitrate: moq_net::bandwidth::Rate::from_bps(600_000),
		codec: moq_video::encode::Codec::H264,
		framerate: None,
		cadence: crate::catalog::Cadence::All,
		fallback: false,
	};
	let entry = rung_entry(&rung, &source(1920, 1080, Some(6_000_000)), &software())
		.await
		.unwrap();
	assert_eq!(entry.framerate, None);
}

/// A name is handed out once and never again: a retired rung's replacement
/// carries different content, so it needs a name no cache already holds groups
/// of.
#[test]
fn names_are_never_reused() {
	let rung = |short_side, codec| Resolved {
		name: String::new(),
		short_side,
		size: moq_video::Size::new(short_side * 16 / 9, short_side),
		bitrate: moq_net::bandwidth::Rate::from_bps(600_000),
		codec,
		framerate: None,
		cadence: crate::catalog::Cadence::All,
		fallback: false,
	};
	use moq_video::encode::Codec::{H264, H265};
	let mut names = Names::default();
	let none = BTreeSet::new();
	assert_eq!(names.mint(&rung(360, H264), &none), "video/360p");
	assert_eq!(names.mint(&rung(120, H264), &none), "video/120p");
	assert_eq!(names.mint(&rung(360, H264), &none), "video/360p.2");
	assert_eq!(names.mint(&rung(360, H264), &none), "video/360p.3");
	assert_eq!(names.mint(&rung(120, H264), &none), "video/120p.2");
	// The same short side in another codec is another rendition, with its own revisions.
	assert_eq!(names.mint(&rung(360, H265), &none), "video/360p-h265");
	assert_eq!(names.mint(&rung(360, H265), &none), "video/360p-h265.2");
	// A name the source passes a rendition through under is skipped, and stays spent.
	let reserved = BTreeSet::from(["video/720p".to_string(), "video/720p.2".to_string()]);
	assert_eq!(names.mint(&rung(720, H264), &reserved), "video/720p.3");
	assert_eq!(names.mint(&rung(720, H264), &none), "video/720p.4");
}

/// [`Ladder::yields`] names exactly the rungs a transcode resolves on a host that
/// decodes everything: the choice of source and every filter on it.
#[tokio::test]
async fn yields_what_a_transcode_resolves() {
	let ladder = crate::Config::default().ladder;
	let mut dimensionless = source(1920, 1080, None);
	dimensionless.coded_width = None;
	let mut remote = source(1920, 1080, None);
	remote.broadcast = Some(Relative::new("../other.hang").unwrap());
	let mut vp9 = source(1920, 1080, None);
	vp9.codec = VideoCodec::Unknown("vp09.00.10.08".to_string());
	let mut disabled = source(1920, 1080, None);
	disabled.enabled = false;
	let mut unrated = source(1920, 1080, None);
	unrated.framerate = Some(f64::NAN);
	let capped = ladder.rungs()[2].bitrate.as_bps();

	/// A case's name, its renditions, and the short sides it yields.
	type Case = (&'static str, Vec<(&'static str, VideoConfig)>, Vec<u32>);
	let cases: Vec<Case> = vec![
		(
			"landscape",
			vec![("video", source(1920, 1080, None))],
			vec![240, 360, 480, 720],
		),
		(
			"portrait",
			vec![("video", source(1080, 1920, None))],
			vec![240, 360, 480, 720],
		),
		("narrow portrait", vec![("video", source(320, 1080, None))], vec![240]),
		(
			"equal, unknown rate",
			vec![("video", source(1280, 720, None))],
			vec![240, 360, 480],
		),
		(
			"equal, lower rate",
			vec![("video", source(1280, 720, Some(9_000_000)))],
			vec![240, 360, 480, 720],
		),
		// At the 480p rung's own maximum, which it must undercut.
		(
			"bitrate-capped",
			vec![("video", source(1920, 1080, Some(capped)))],
			vec![240, 360],
		),
		("too small", vec![("video", source(320, 180, None))], vec![]),
		(
			"best first",
			vec![("low", source(640, 360, None)), ("high", source(1920, 1080, None))],
			vec![240, 360, 480, 720],
		),
		("unsized waits", vec![("video", dimensionless.clone())], vec![]),
		(
			"unsized ranks last",
			vec![("low", source(640, 360, None)), ("unsized", dimensionless)],
			vec![240],
		),
		(
			"remote skipped",
			vec![("low", source(640, 360, None)), ("remote", remote)],
			vec![240],
		),
		(
			"unsupported skipped",
			vec![("low", source(640, 360, None)), ("vp9", vp9)],
			vec![240],
		),
		(
			"enabled first",
			vec![("low", source(640, 360, None)), ("off", disabled)],
			vec![240],
		),
		("unusable rate", vec![("video", unrated)], vec![]),
		("empty", vec![], vec![]),
	];
	for (case, renditions, expected) in cases {
		let mut video = Video::default();
		for (name, config) in renditions {
			video.renditions.insert(name.to_string(), config);
		}
		let yielded = ladder.yields(&video);
		let resolved = match choose_source(&video, &mut decodes_all()).await {
			Ok((name, config)) => resolve_rungs(&ladder, Deinterlace::Auto, &name, &config)
				.map(|rungs| rungs.iter().map(|rung| (rung.short_side, rung.bitrate)).collect())
				.unwrap_or_default(),
			Err(_) => Vec::new(),
		};
		let pairs: Vec<_> = yielded.iter().map(|rung| (rung.short_side, rung.bitrate)).collect();
		assert_eq!(pairs, resolved, "{case}");
		let sides: Vec<_> = yielded.iter().map(|rung| rung.short_side).collect();
		assert_eq!(sides, expected, "{case}");
	}
}

#[tokio::test]
async fn chooses_highest_local_rendition() {
	let mut video = Video::default();
	video.insert("low", source(640, 360, None)).unwrap();
	video.insert("high", source(1920, 1080, None)).unwrap();
	let mut remote = source(3840, 2160, None);
	remote.broadcast = Some(Relative::new("./other").unwrap());
	video.insert("remote", remote).unwrap();

	let (name, config) = choose_source(&video, &mut decodes_all()).await.unwrap();
	assert_eq!(name, "high");
	assert_eq!(config.coded_height, Some(1080));
}

#[tokio::test]
async fn chooses_av1_source() {
	let mut video = Video::default();
	let mut av1 = VideoConfig::new(hang::catalog::AV1::default());
	av1.coded_width = Some(1920);
	av1.coded_height = Some(1080);
	video.insert("av1", av1).unwrap();

	let (name, config) = choose_source(&video, &mut decodes_all()).await.unwrap();
	assert_eq!(name, "av1");
	assert!(matches!(config.codec, VideoCodec::AV1(_)));
}

#[tokio::test]
async fn skips_unsupported_av1_source() {
	let mut video = Video::default();
	let mut av1 = VideoConfig::new(hang::catalog::AV1 {
		bit_depth: 10,
		..hang::catalog::AV1::default()
	});
	av1.coded_width = Some(3840);
	av1.coded_height = Some(2160);
	video.insert("av1", av1).unwrap();
	video.insert("h264", source(1920, 1080, None)).unwrap();

	let (name, config) = choose_source(&video, &mut decodes_all()).await.unwrap();
	assert_eq!(name, "h264");
	assert!(matches!(config.codec, VideoCodec::H264(_)));
}

/// A software-only host decodes H.264 and nothing else, so a taller H.265
/// rendition loses to it rather than failing once a rung opens its decoder.
#[tokio::test]
async fn skips_a_rendition_this_host_cannot_decode() {
	let mut video = Video::default();
	video.insert("hevc", hevc(1920, 1080)).unwrap();
	video.insert("avc", source(640, 360, None)).unwrap();
	let mut av1 = VideoConfig::new(hang::catalog::AV1::default());
	av1.coded_width = Some(3840);
	av1.coded_height = Some(2160);
	video.insert("av1", av1).unwrap();

	let mut decoders = Decoders::assume(&[Codec::H264]);
	let (name, _) = choose_source(&video, &mut decoders).await.unwrap();
	assert_eq!(name, "avc");

	// Hardware that decodes H.265 keeps the usual pick of the largest it can.
	let (name, _) = choose_source(&video, &mut Decoders::assume(&[Codec::H264, Codec::H265]))
		.await
		.unwrap();
	assert_eq!(name, "hevc");
}

/// Nothing on offer decodes here: a refusal carrying why the largest
/// rendition's decoder refused, rather than waiting on a complete catalog.
#[tokio::test]
async fn refuses_when_no_rendition_decodes() {
	let mut video = Video::default();
	video.insert("small", hevc(640, 360)).unwrap();
	video.insert("large", hevc(1920, 1080)).unwrap();

	let mut config = moq_video::decode::Config::new();
	config.backend = moq_video::decode::Backend::Named("missing".to_string());
	match choose_source(&video, &mut Decoders::new(config)).await {
		Err(Error::Video(moq_video::Error::UnknownDecoder { name, codec, .. })) => {
			assert_eq!(name, "missing");
			assert_eq!(codec, Codec::H265);
		}
		other => panic!("expected the decoder's refusal, got {other:?}"),
	}
}

/// A probe can fail once and succeed when the refusal path opens the decoder
/// again. That rendition is the source. Returning `NoSource` would leave
/// `run` waiting on a catalog a static source never updates, with the stale
/// refusal still cached.
#[tokio::test]
async fn a_reopen_that_succeeds_is_the_source() {
	let mut video = Video::default();
	video.insert("avc", source(640, 360, None)).unwrap();

	// Cached as refused without opening, the shape of a probe that failed once.
	let mut decoders = Decoders::assume(&[]);
	decoders.config.backend = moq_video::decode::Backend::Software;
	let (name, _) = choose_source(&video, &mut decoders).await.unwrap();
	assert_eq!(name, "avc");
	assert!(decoders.probe(Codec::H264, &source(640, 360, None)).await);
}

/// A decodable rendition still waiting on its first keyframe will be usable,
/// so an undecodable one that already knows its picture is no reason to refuse.
/// A simulcast publisher fills in each rendition's geometry separately.
#[tokio::test]
async fn a_pending_decodable_rendition_defers_the_refusal() {
	let mut pending = source(0, 0, None);
	pending.coded_width = None;
	pending.coded_height = None;

	let mut video = Video::default();
	video.insert("hevc", hevc(1920, 1080)).unwrap();
	video.insert("avc", pending).unwrap();

	let mut decoders = Decoders::assume(&[Codec::H264]);
	assert!(matches!(
		choose_source(&video, &mut decoders).await,
		Err(Error::NoSource)
	));

	video.renditions.insert("avc".to_string(), source(640, 360, None));
	let (name, _) = choose_source(&video, &mut decoders).await.unwrap();
	assert_eq!(name, "avc");
}

/// The current source stays while it is still decodable, even when a taller
/// rendition appears, and is replaced once its codec changes to one this host
/// can't decode.
#[tokio::test]
async fn follow_keeps_a_valid_source() {
	let mut video = Video::default();
	video.insert("avc", source(640, 360, None)).unwrap();
	let mut decoders = Decoders::assume(&[Codec::H264]);

	video.insert("tall", source(1920, 1080, None)).unwrap();
	video.insert("hevc", hevc(3840, 2160)).unwrap();
	let (name, _) = follow_source(&video, "avc", &mut decoders).await.unwrap();
	assert_eq!(name, "avc");

	video.renditions.insert("avc".to_string(), hevc(640, 360));
	let (name, _) = follow_source(&video, "avc", &mut decoders).await.unwrap();
	assert_eq!(name, "tall");
}

/// A disabled rendition sends no frames, so an enabled one wins even when it ranks lower,
/// and a disabled one is chosen only when nothing enabled is on offer.
#[tokio::test]
async fn chooses_an_enabled_source_first() {
	let mut video = Video::default();
	let mut high = source(1920, 1080, None);
	high.enabled = false;
	video.insert("high", high).unwrap();
	video.insert("low", source(640, 360, None)).unwrap();

	let (name, _) = choose_source(&video, &mut decodes_all()).await.unwrap();
	assert_eq!(name, "low");

	video.renditions.get_mut("low").unwrap().enabled = false;
	let (name, config) = choose_source(&video, &mut decodes_all()).await.unwrap();
	assert_eq!(name, "high");
	assert!(!config.enabled);
}

/// A source that is disabled gives way to an enabled rendition, but stays put when every
/// rendition is disabled, so its rungs inherit `enabled: false` instead of switching.
#[tokio::test]
async fn follow_leaves_a_disabled_source_only_for_an_enabled_one() {
	let mut video = Video::default();
	let mut low = source(640, 360, None);
	low.enabled = false;
	video.insert("low", low).unwrap();
	let mut high = source(1920, 1080, None);
	high.enabled = false;
	video.insert("high", high).unwrap();
	let mut decoders = decodes_all();

	let (name, config) = follow_source(&video, "low", &mut decoders).await.unwrap();
	assert_eq!(name, "low");
	assert!(!config.enabled);

	video.renditions.get_mut("high").unwrap().enabled = true;
	let (name, _) = follow_source(&video, "low", &mut decoders).await.unwrap();
	assert_eq!(name, "high");
}

/// Probing opens a real decoder, so each codec is opened once per transcoder
/// rather than once per catalog edit.
#[tokio::test]
async fn each_codec_is_probed_once() {
	let mut config = moq_video::decode::Config::new();
	config.backend = moq_video::decode::Backend::Named("missing".to_string());
	let mut decoders = Decoders::new(config);

	// Every catalog edit reshapes the rendition; the H.265 verdict stands.
	for height in [360, 720, 1080] {
		assert!(!decoders.probe(Codec::H265, &hevc(height * 16 / 9, height)).await);
	}
	assert_eq!(decoders.probed, [((Codec::H265, false), false)]);
}

/// The ladder transcodes video alone: audio is referenced in the source, with every field kept,
/// so a player decodes exactly what the source published.
#[test]
fn populate_passes_audio_through_untouched() {
	let mut child = moq_mux::catalog::hang::Catalog::<()>::default();
	let mut audio = hang::catalog::AudioConfig::new(hang::catalog::AudioCodec::Opus, 48_000, 2);
	audio.description = Some(
		moq_mux::codec::opus::Config::new(48_000, 2)
			.with_pre_skip(312)
			.encode()
			.unwrap(),
	);
	audio.bitrate = Some(128_000);
	audio.track = Some("1.m4s".to_string());
	audio.jitter = Some(std::time::Duration::from_millis(20));
	child.audio.insert("audio", audio.clone()).unwrap();

	let rel = Relative::new(".").unwrap();
	let mut out = moq_mux::catalog::hang::Catalog::<()>::default();
	populate(&mut out, &child, &[], Some(&rel)).unwrap();

	let mut expected = audio;
	expected.broadcast = Some(rel);
	assert_eq!(out.audio.renditions.get("audio"), Some(&expected));
	assert_eq!(out.audio.renditions.len(), 1);
}

#[test]
fn populate_preserves_the_child_clock() {
	let mut child = moq_mux::catalog::hang::Catalog::<()>::default();
	child
		.video
		.insert("video", source(1920, 1080, Some(6_000_000)))
		.unwrap();
	let clock = hang::catalog::Clock::new(moq_net::Timestamp::from_micros(1_751_846_400_000_000).unwrap()).unwrap();
	child.sync.clock = Some(clock);

	let mut out = moq_mux::catalog::hang::Catalog::<()>::default();
	populate(&mut out, &child, &[], None).unwrap();
	assert_eq!(out.sync.clock, Some(clock), "a derivative keeps the child's clock");
}

#[test]
fn populate_mirrors_a_clockless_child() {
	let child = moq_mux::catalog::hang::Catalog::<()>::default();
	let mut out = moq_mux::catalog::hang::Catalog::<()>::default();
	out.sync.clock = Some(hang::catalog::Clock::new(moq_net::Timestamp::from_micros(1).unwrap()).unwrap());
	populate(&mut out, &child, &[], None).unwrap();
	assert_eq!(out.sync.clock, None, "no clock is invented for a child without one");
}

/// A change keeps the source's stamp while it passes the last publish, compared in the catalog
/// track's milliseconds; one that doesn't lands a unit past it, as does a scale-less key.
#[test]
fn derived_stamps_follow_the_source_without_rewinding() {
	let _clock = kio::clock::Deadlines::with_wall(kio::clock::Instant::ZERO, kio::clock::Manual::WALL_START).enter();
	let mut output = moq_net::broadcast::Info::new().produce();
	let mut derived = Derived::new(&mut output, None).unwrap();
	let mut publish = |at| {
		let mut snapshot = moq_json::Timed::new(moq_mux::catalog::hang::Catalog::<()>::default(), at);
		derived.publish(&mut snapshot, &[]).unwrap();
		derived.last.unwrap()
	};
	let ms = |ms| moq_net::Timestamp::from_millis(ms).unwrap();

	assert_eq!(publish(ms(5)), ms(5));
	assert_eq!(publish(ms(5)), ms(6), "a republished stamp moves past the last");
	assert_eq!(publish(ms(3)), ms(7), "an earlier stamp moves past the last");
	let within = moq_net::Timestamp::from_micros(7_500).unwrap();
	assert_eq!(
		publish(within),
		ms(8),
		"a stamp inside the last millisecond moves past it"
	);
	assert_eq!(publish(ms(20)), ms(20));
	assert_eq!(publish(moq_net::Timestamp::unscaled(30)), ms(21), "a key is no time");
	assert_eq!(publish(ms(30)), ms(30));
}

/// The first snapshot's clock, or lack of one, is the one every later snapshot carries.
#[test]
fn anchor_holds_the_first_clock() {
	let clock = |micros| Some(hang::catalog::Clock::new(moq_net::Timestamp::from_micros(micros).unwrap()).unwrap());
	let pinned = |anchor: &mut Anchor, to| {
		let mut snapshot = moq_mux::catalog::hang::Catalog::<()>::default();
		snapshot.sync.clock = to;
		anchor.pin(&mut snapshot);
		snapshot.sync.clock
	};

	let mut anchor = Anchor::default();
	assert_eq!(pinned(&mut anchor, clock(1)), clock(1));
	assert_eq!(pinned(&mut anchor, clock(1)), clock(1));
	assert_eq!(pinned(&mut anchor, clock(2)), clock(1));
	assert_eq!(pinned(&mut anchor, None), clock(1));

	// The same mapping in other units is left as the source wrote it.
	let mut anchor = Anchor::default();
	let millis = Some(hang::catalog::Clock::new(moq_net::Timestamp::from_millis(5).unwrap()).unwrap());
	assert_eq!(pinned(&mut anchor, clock(5_000)), clock(5_000));
	assert_eq!(pinned(&mut anchor, millis), millis);
	assert_eq!(pinned(&mut anchor, clock(5_001)), clock(5_000));
	// 5,000.5 microseconds floors to the anchor's microsecond but is a different mapping.
	let nanos = Some(
		hang::catalog::Clock::new(
			moq_net::Timestamp::new(5_000_500, moq_net::Timescale::new(1_000_000_000).unwrap()).unwrap(),
		)
		.unwrap(),
	);
	assert_eq!(pinned(&mut anchor, nanos), clock(5_000));

	let mut anchor = Anchor::default();
	assert_eq!(pinned(&mut anchor, None), None);
	assert_eq!(pinned(&mut anchor, clock(2)), None, "a clockless start stays clockless");
}

/// A derivative joins on the source's interval, whether it lists only its rungs or the source's
/// renditions too, and keeps the first one declared.
#[test]
fn populate_carries_the_source_interval() {
	let interval = |secs| Some(std::time::Duration::from_secs(secs));
	let mut child = moq_mux::catalog::hang::Catalog::<()>::default();
	let rel = Relative::new(".").unwrap();

	// The source declares its interval only once it has measured one.
	let mut out = moq_mux::catalog::hang::Catalog::<()>::default();
	populate(&mut out, &child, &[], None).unwrap();
	assert_eq!(out.sync.interval, None, "nothing to promise yet");

	child.sync.interval = interval(4);
	populate(&mut out, &child, &[], None).unwrap();
	assert_eq!(
		out.sync.interval,
		interval(4),
		"only rungs: they cut where the source does"
	);

	let mut out = moq_mux::catalog::hang::Catalog::<()>::default();
	populate(&mut out, &child, &[], Some(&rel)).unwrap();
	assert_eq!(out.sync.interval, interval(4));

	let mut out = moq_mux::catalog::hang::Catalog::<()>::default();
	out.sync.interval = interval(2);
	populate(&mut out, &child, &[], Some(&rel)).unwrap();
	assert_eq!(out.sync.interval, interval(2), "fixed once declared");
}

/// A derivative mirrors its source's mapping as metadata while retaining its local capture clock.
#[tokio::test(start_paused = true)]
async fn a_derivative_keeps_its_capture_clock() {
	use std::time::Duration;

	// A minute in, the source's mapping is far from the one a fresh clock would advertise.
	let ago = Duration::from_secs(60);
	let _ = moq_net::clock::Instant::now();
	tokio::time::advance(ago).await;
	let clock = moq_mux::Clock::at(
		moq_net::clock::Instant::now().saturating_sub(ago),
		kio::clock::wall() - ago,
	)
	.unwrap();
	let mut input = moq_net::broadcast::Info::default().produce();
	let source = moq_mux::catalog::Producer::new(
		&mut input,
		moq_mux::catalog::Config::default().with_clock(clock.clone()),
	)
	.unwrap();

	let mut output = moq_net::broadcast::Info::default().produce();
	let mut derived = moq_mux::catalog::Producer::new(&mut output, moq_mux::catalog::Config::default()).unwrap();
	let mut guard = derived.modify(None).unwrap();
	populate(&mut guard, &source.snapshot(), &[], None).unwrap();
	guard.commit().unwrap();
	let capture = derived.clock();
	assert_ne!(capture.wall(), clock.wall());

	let info = moq_net::track::Info::default().with_timescale(moq_net::Timescale::MILLI);
	let mut status = derived
		.json_snapshot::<u32>(
			output.create_track("status", info).unwrap(),
			moq_mux::json::Config::default(),
		)
		.unwrap();
	let mut subscriber = status.consume();
	tokio::time::advance(Duration::from_secs(3)).await;
	status.update(&1, capture.now()).unwrap();

	let waiter = kio::Waiter::noop();
	let std::task::Poll::Ready(Ok(Some(mut group))) = subscriber.poll_recv_group(&waiter) else {
		panic!("the update is published");
	};
	let std::task::Poll::Ready(Ok(Some(frame))) = group.poll_read_frame(&waiter) else {
		panic!("the update is published");
	};
	assert_eq!(frame.timestamp.as_millis().unwrap(), capture.now().as_millis().unwrap());
}

fn rung(short_side: u32, bps: u64, codec: Option<moq_video::encode::Codec>, max: Option<u32>) -> Rung {
	let mut rung = Rung::new(short_side, Rate::from_bps(bps));
	rung.codec = codec;
	rung.max_framerate = max.map(|fps| moq_video::FrameRate::new(fps, 1).unwrap());
	rung
}

/// One in how many source pictures a cadence keeps.
fn divisor(cadence: Cadence) -> u32 {
	match cadence {
		Cadence::All => 1,
		Cadence::Divided { divisor, .. } => divisor.get(),
	}
}

/// An H.264 rung from an HEVC 1080p60 source at 6 Mbps serves players that can't decode the
/// source, so it is kept at the source's size though it costs more. A rung in the source's codec
/// still has to undercut it, and no codec upscales.
#[test]
fn a_compatibility_rung_keeps_the_source_size_at_any_bitrate() {
	use moq_video::encode::Codec::{H264, H265};
	let mut input = hevc(1920, 1080);
	input.bitrate = Some(6_000_000);
	input.framerate = Some(60.0);
	let ladder = Ladder::new([
		rung(1440, 12_000_000, Some(H264), None),
		rung(1080, 8_000_000, Some(H264), None),
		rung(720, 2_500_000, None, Some(30)),
		rung(1080, 7_000_000, Some(H265), None),
		rung(720, 3_000_000, Some(H265), None),
	])
	.unwrap();
	let resolved = resolve_rungs_with_fallback(&ladder, Deinterlace::Auto, true, "video", &input).unwrap();
	let rate = |fps| Some(moq_video::FrameRate::new(fps, 1).unwrap());
	let shapes: Vec<_> = resolved
		.iter()
		.map(|rung| {
			(
				rung.name.as_str(),
				rung.size,
				rung.codec,
				rung.framerate,
				divisor(rung.cadence),
			)
		})
		.collect();
	assert_eq!(
		shapes,
		[
			("video/720p", Size::new(1280, 720), H264, rate(30), 2),
			("video/720p-h265", Size::new(1280, 720), H265, rate(60), 1),
			("video/1080p", Size::new(1920, 1080), H264, rate(60), 1),
		]
	);

	// From an H.264 source the H.264 rungs are the ones held to its bitrate, and the H.265 one
	// at its size is the fallback.
	let mut input = source(1920, 1080, Some(6_000_000));
	input.framerate = Some(60.0);
	let names: Vec<_> = resolve_rungs_with_fallback(&ladder, Deinterlace::Auto, true, "video", &input)
		.unwrap()
		.into_iter()
		.map(|rung| rung.name)
		.collect();
	assert_eq!(names, ["video/720p", "video/720p-h265", "video/1080p-h265"]);
}

/// An AV1 rung is named after its codec, and one in the source's codec is no fallback.
#[test]
fn an_av1_source_ranks_its_own_codec_first() {
	use moq_video::encode::Codec::{Av1, H265};
	let ladder = Ladder::new([
		rung(480, 1_000_000, Some(Av1), None),
		rung(480, 1_100_000, Some(H265), None),
	])
	.unwrap();
	let mut input = source(1920, 1080, None);
	input.codec = VideoCodec::AV1(AV1::default());
	let resolved = resolve_rungs_with_fallback(&ladder, Deinterlace::Auto, true, "video", &input).unwrap();
	let rungs: Vec<_> = resolved
		.iter()
		.map(|rung| (rung.name.as_str(), rung.fallback))
		.collect();
	assert_eq!(rungs, [("video/480p-av1", false), ("video/480p-h265", true)]);
}

/// The smallest whole divisor that brings the source within the cap, and the exact rate it
/// leaves; a source already within it is left alone.
#[test]
fn a_capped_rate_divides_by_the_smallest_whole_number() {
	let rate = |num, den| moq_video::FrameRate::new(num, den).unwrap();
	for (source, max, kept, output) in [
		(rate(60, 1), rate(30, 1), 2, rate(30, 1)),
		(rate(50, 1), rate(30, 1), 2, rate(25, 1)),
		(rate(50, 1), rate(25, 1), 2, rate(25, 1)),
		(rate(60_000, 1_001), rate(30, 1), 2, rate(30_000, 1_001)),
		(rate(120, 1), rate(30, 1), 4, rate(30, 1)),
		(rate(60, 1), rate(24, 1), 3, rate(20, 1)),
		(rate(30, 1), rate(30, 1), 1, rate(30, 1)),
		(rate(25, 1), rate(30, 1), 1, rate(25, 1)),
	] {
		let (framerate, cadence) = decimate(Some(source), Some(max)).unwrap();
		assert_eq!(
			(framerate, divisor(cadence)),
			(Some(output), kept),
			"{source} capped at {max}"
		);
		if kept > 1 {
			assert_eq!(
				cadence,
				Cadence::Divided {
					source,
					divisor: std::num::NonZeroU32::new(kept).unwrap()
				}
			);
		}
		assert!(output <= max);
	}
	// No cap keeps whatever the source advertises, even nothing.
	assert_eq!(decimate(None, None), Some((None, Cadence::All)));
	// A cap can't be honored at an unknown rate, so the rung waits for one.
	assert_eq!(decimate(None, Some(rate(30, 1))), None);
	let ladder = Ladder::new([rung(120, 100_000, None, Some(30))]).unwrap();
	let mut input = source(320, 240, None);
	input.framerate = None;
	assert!(
		resolve_rungs(&ladder, Deinterlace::Auto, "video", &input)
			.unwrap()
			.is_empty()
	);
}

/// An explicit codec other than the source's opts its whole codec group, implicit H.264 rungs
/// included, into one tier below the source, so a player that decodes only that codec compares
/// them all. A rung in the source's codec shares its tier.
#[test]
fn fallback_rungs_share_one_tier_below_the_source() {
	use moq_video::encode::Codec::{H264, H265};
	let mut input = hevc(1920, 1080);
	input.bitrate = Some(6_000_000);
	input.framerate = Some(60.0);
	let ladder = Ladder::new([
		rung(1080, 8_000_000, Some(H264), None),
		rung(720, 2_500_000, None, Some(30)),
		rung(720, 3_000_000, Some(H265), None),
	])
	.unwrap();
	let publish = |input: &VideoConfig| -> Vec<Published> {
		resolve_rungs_with_fallback(&ladder, Deinterlace::Auto, true, "video", input)
			.unwrap()
			.into_iter()
			.map(|rung| Published {
				entry: source(rung.size.width, rung.size.height, Some(rung.bitrate.as_bps())),
				rung,
				anchor: Default::default(),
			})
			.collect()
	};
	let mut published = publish(&input);
	let codecs: Vec<_> = published
		.iter()
		.map(|rung| (rung.rung.codec, rung.rung.fallback))
		.collect();
	assert_eq!(codecs, [(H264, true), (H265, false), (H264, true)]);
	for (preference, expected) in [(0, [-1, 0, -1]), (1, [0, 1, 0]), (i32::MIN, [i32::MIN; 3])] {
		input.preference = preference;
		inherit(&mut published, &input);
		let tiers: Vec<_> = published.iter().map(|rung| rung.entry.preference).collect();
		assert_eq!(tiers, expected, "below a source at {preference}");
	}

	// From an AV1 source, which no rung encodes, every explicitly named codec is a fallback.
	let mut av1 = VideoConfig::new(hang::catalog::AV1::default());
	av1.coded_width = Some(1920);
	av1.coded_height = Some(1080);
	av1.framerate = Some(60.0);
	let mut published = publish(&av1);
	inherit(&mut published, &av1);
	assert_eq!(published.len(), 3);
	assert!(published.iter().all(|rung| rung.entry.preference == -1));
}

/// A ladder with codec fallback disabled keeps every rung in the source's tier and under its
/// bitrate whatever the source's codec. Enabling `codec_fallback` makes every rung outside the
/// source's codec a fallback.
#[test]
fn an_implicit_ladder_is_never_a_fallback() {
	let ladder = Ladder::new([rung(720, 2_500_000, None, None), rung(1080, 8_000_000, None, None)]).unwrap();
	let mut h265 = hevc(1920, 1080);
	h265.bitrate = Some(6_000_000);
	let mut av1 = VideoConfig::new(hang::catalog::AV1::default());
	av1.coded_width = Some(1920);
	av1.coded_height = Some(1080);
	av1.bitrate = Some(6_000_000);
	for input in [h265, av1] {
		let resolved = resolve_rungs(&ladder, Deinterlace::Auto, "video", &input).unwrap();
		let shapes: Vec<_> = resolved
			.iter()
			.map(|rung| (rung.name.as_str(), rung.fallback))
			.collect();
		// 1080p costs more than the source, so it is dropped as it always was.
		assert_eq!(shapes, [("video/720p", false)], "{}", input.codec);
		let mut published: Vec<_> = resolved
			.into_iter()
			.map(|rung| Published {
				entry: source(1280, 720, Some(2_500_000)),
				rung,
				anchor: Default::default(),
			})
			.collect();
		let mut input = input;
		input.preference = 2;
		inherit(&mut published, &input);
		assert_eq!(published[0].entry.preference, 2, "{}", input.codec);
	}

	// Naming a codec does not enable fallback policy or exempt the rung from filtering.
	let ladder = Ladder::new([
		rung(720, 2_500_000, None, None),
		rung(1080, 8_000_000, Some(moq_video::encode::Codec::H264), None),
	])
	.unwrap();
	let mut input = hevc(1920, 1080);
	input.bitrate = Some(6_000_000);
	let resolved = resolve_rungs(&ladder, Deinterlace::Auto, "video", &input).unwrap();
	let shapes: Vec<_> = resolved
		.iter()
		.map(|rung| (rung.name.as_str(), rung.fallback))
		.collect();
	assert_eq!(shapes, [("video/720p", false)]);

	// The explicit policy enables fallback behavior when requested.
	let ladder = Ladder::new([
		rung(720, 2_500_000, Some(moq_video::encode::Codec::H265), Some(30)),
		rung(1080, 8_000_000, None, None),
	])
	.unwrap();
	input.framerate = Some(60.0);
	let resolved = resolve_rungs_with_fallback(&ladder, Deinterlace::Auto, true, "video", &input).unwrap();
	let shapes: Vec<_> = resolved
		.iter()
		.map(|rung| (rung.name.as_str(), rung.fallback))
		.collect();
	assert_eq!(shapes, [("video/720p-h265", false), ("video/1080p", true)]);

	let mut catalog = Video::default();
	catalog.insert("video", input).unwrap();
	let mut options = ResolveOptions::default();
	let plan = ladder.resolve(&catalog, &options).unwrap();
	assert_eq!(plan.rungs.len(), 1);
	assert_eq!(plan.rungs[0].short_side, 720);
	options.codec_fallback = true;
	let plan = ladder.resolve(&catalog, &options).unwrap();
	assert_eq!(plan.rungs.len(), 2);
	assert_eq!(plan.rungs[1].short_side, 1080);
	assert_eq!(plan.rungs[1].codec, moq_video::encode::Codec::H264);
}

/// Two rungs alike but for their codec are different renditions: neither carries the other's
/// name or probed entry, which holds the codec string.
#[test]
fn rungs_in_two_codecs_never_share_a_shape() {
	use moq_video::encode::Codec::{H264, H265};
	let ladder = Ladder::new([
		rung(720, 2_500_000, Some(H264), Some(30)),
		rung(720, 2_500_000, Some(H265), Some(30)),
	])
	.unwrap();
	let mut input = hevc(1920, 1080);
	input.framerate = Some(60.0);
	let resolved = resolve_rungs(&ladder, Deinterlace::Auto, "video", &input).unwrap();
	let [h264, h265] = resolved.as_slice() else {
		panic!("expected both rungs, got {resolved:?}")
	};
	assert_eq!((h264.codec, h265.codec), (H264, H265));
	assert_eq!((h264.size, h264.framerate), (h265.size, h265.framerate));
	assert!(!h264.same_shape(h265));
	let mut names = Names::default();
	assert_ne!(names.mint(h264, &BTreeSet::new()), names.mint(h265, &BTreeSet::new()));
}

/// Zero is hang's unknown rate: a capped rung waits for a real one while the rest publish.
#[test]
fn a_zero_rate_withdraws_only_the_capped_rungs() {
	let ladder = Ladder::new([rung(120, 100_000, None, Some(30)), rung(180, 200_000, None, None)]).unwrap();
	let mut input = source(320, 240, None);
	input.framerate = Some(0.0);
	let resolved = resolve_rungs(&ladder, Deinterlace::Auto, "video", &input).unwrap();
	let shapes: Vec<_> = resolved
		.iter()
		.map(|rung| (rung.name.as_str(), rung.framerate, rung.cadence))
		.collect();
	assert_eq!(shapes, [("video/180p", None, Cadence::All)]);
}

/// The source keeps its IDs: a rung only a newer snapshot collides with, before the ladder
/// resolves again, is left out rather than hiding the source's rendition. Audio IDs count too.
#[test]
fn a_rung_never_hides_a_source_rendition() {
	let mut child = moq_mux::catalog::hang::Catalog::<()>::default();
	let mut src = hevc(1280, 720);
	src.bitrate = Some(3_000_000);
	child.video.insert("video/720p", src.clone()).unwrap();
	let audio = hang::catalog::AudioConfig::new(hang::catalog::AudioCodec::Opus, 48_000, 2);
	child.audio.insert("video/360p", audio).unwrap();
	let mut remote = source(320, 180, Some(300_000));
	remote.broadcast = Some(Relative::new("../other.hang").unwrap());
	child.video.insert("video/180p", remote).unwrap();

	let rung = |short_side: u32, width| Resolved {
		name: format!("video/{short_side}p"),
		short_side,
		size: Size::new(width, short_side),
		bitrate: Rate::from_bps(1_000_000),
		codec: moq_video::encode::Codec::H264,
		framerate: None,
		cadence: Cadence::All,
		fallback: true,
	};
	let published = [720, 360, 180].map(|short_side| {
		let rung = rung(short_side, short_side * 16 / 9);
		Published {
			entry: source(rung.size.width, rung.size.height, Some(1_000_000)),
			rung,
			anchor: Default::default(),
		}
	});

	let rel = Relative::new(".").unwrap();
	let mut out = moq_mux::catalog::hang::Catalog::<()>::default();
	populate(&mut out, &child, &published, Some(&rel)).unwrap();
	let mut kept = src;
	kept.broadcast = Some(rel.clone());
	assert_eq!(out.video.renditions.get("video/720p"), Some(&kept));
	assert!(!out.video.renditions.contains_key("video/360p"));
	assert!(out.audio.renditions.contains_key("video/360p"));
	// A reference into another broadcast isn't passed through, so it holds no ID here.
	assert_eq!(out.video.renditions.get("video/180p"), Some(&published[2].entry));
	assert_eq!(out.video.renditions.len(), 2);

	// Which IDs a ladder names its rungs past: the ones passed through.
	assert_eq!(
		Context::new(&child).reserved,
		BTreeSet::from(["video/720p".to_string(), "video/360p".to_string()])
	);
}

/// Every group keeps its keyframe, so a source whose longest group spans fewer frames than a
/// capped rung's divisor can't meet the cap, and the rung is left out. The span is compared
/// exactly, to within a microsecond of timestamp precision.
#[test]
fn a_cap_short_groups_rule_out_leaves_the_rung_out() {
	let rate = |fps| moq_video::FrameRate::new(fps, 1).unwrap();
	let capped = |fps, divisor| Resolved {
		name: "video/120p".to_string(),
		short_side: 120,
		size: Size::new(160, 120),
		bitrate: Rate::from_bps(100_000),
		codec: moq_video::encode::Codec::H264,
		framerate: Some(moq_video::FrameRate::new(fps, divisor).unwrap()),
		cadence: Cadence::Divided {
			source: rate(fps),
			divisor: std::num::NonZeroU32::new(divisor).unwrap(),
		},
		fallback: false,
	};
	let uncapped = Resolved {
		cadence: Cadence::All,
		framerate: Some(rate(60)),
		..capped(60, 2)
	};
	for (fps, divisor, interval, expected) in [
		(60, 2, None, true),
		(60, 2, Some(2_000_000), true),
		// Two frames at 60 fps span 33,333.3 us, which hang rounds up to 34 ms.
		(60, 2, Some(34_000), true),
		(60, 2, Some(33_333), true),
		(60, 2, Some(33_332), false),
		// One frame reads 17 ms.
		(60, 2, Some(17_000), false),
		// 100 ms holds two and a half 25 fps frames: enough for a divisor of two, not three.
		(25, 2, Some(100_000), true),
		(25, 3, Some(100_000), false),
	] {
		let interval = interval.map(std::time::Duration::from_micros);
		let case = format!("{fps} fps / {divisor} in groups of at most {interval:?}");
		assert_eq!(paces(&capped(fps, divisor), interval), expected, "{case}");
		assert!(paces(&uncapped, interval), "{case}");
	}
}
