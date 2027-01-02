use super::*;
use crate::testing::{picture, rung, software};
use crate::{ResolveOptions, Rung};
use moq_net::bandwidth::Rate;
use moq_video::Size;

/// An H.264 rendition at 30 fps.
fn source(width: u32, height: u32, bitrate: Option<u64>) -> VideoConfig {
	let mut config = picture(width, height);
	config.bitrate = bitrate;
	config
}

/// `source` in another codec.
fn coded(mut source: VideoConfig, codec: impl Into<VideoCodec>) -> VideoConfig {
	source.codec = codec.into();
	source
}

/// An H.265 rendition at 30 fps.
fn hevc(width: u32, height: u32) -> VideoConfig {
	coded(
		source(width, height, None),
		hang::catalog::H265 {
			in_band: true,
			profile_space: 0,
			profile_idc: 1,
			profile_compatibility_flags: [0x60, 0, 0, 0],
			tier: hang::catalog::Tier::Main,
			level_idc: 120,
			constraint_flags: [0x90, 0, 0, 0, 0, 0],
		},
	)
}

fn av1(width: u32, height: u32) -> VideoConfig {
	coded(source(width, height, None), AV1::default())
}

/// A rendition whose publisher has yet to open its camera.
fn unsized_source() -> VideoConfig {
	let mut config = source(0, 0, None);
	(config.coded_width, config.coded_height) = (None, None);
	config
}

/// A 1080p rendition carrying fields, or not.
fn video(interlaced: bool) -> VideoConfig {
	let mut video = source(1920, 1080, None);
	video.interlaced = interlaced;
	video
}

fn renditions<'a>(entries: impl IntoIterator<Item = (&'a str, VideoConfig)>) -> Video {
	let mut video = Video::default();
	for (name, config) in entries {
		video.insert(name, config).unwrap();
	}
	video
}

fn fps(fps: u32) -> moq_video::FrameRate {
	moq_video::FrameRate::new(fps, 1).unwrap()
}

/// Every codec the tests build a rendition in.
fn decodes_all() -> Decoders {
	Decoders::assume(&[Codec::H264, Codec::H265, Codec::Av1])
}

/// A target of `short_side` at `bps`, in `codec`, capped at `max` fps.
fn target(short_side: u32, bps: u64, codec: Option<moq_video::encode::Codec>, max: Option<u32>) -> Rung {
	let mut rung = rung(short_side, bps);
	rung.codec = codec;
	rung.max_framerate = max.map(fps);
	rung
}

fn ladder(rungs: impl IntoIterator<Item = Rung>) -> Ladder {
	Ladder::new(rungs).unwrap()
}

fn resolve(ladder: &Ladder, source: &VideoConfig) -> Vec<Resolved> {
	resolve_rungs(ladder, Deinterlace::Auto, "video", source).unwrap()
}

/// [`resolve`], with every rung outside the source's codec a fallback.
fn fallbacks(ladder: &Ladder, source: &VideoConfig) -> Vec<Resolved> {
	resolve_rungs_with_fallback(ladder, Deinterlace::Auto, true, "video", source).unwrap()
}

fn sides(rungs: &[Resolved]) -> Vec<u32> {
	rungs.iter().map(|rung| rung.short_side).collect()
}

fn rates(rungs: &[Resolved]) -> Vec<(u32, u64)> {
	rungs
		.iter()
		.map(|rung| (rung.short_side, rung.bitrate.as_bps()))
		.collect()
}

/// Each rung's name, and whether it is a fallback.
fn named(rungs: &[Resolved]) -> Vec<(&str, bool)> {
	rungs.iter().map(|rung| (rung.name.as_str(), rung.fallback)).collect()
}

/// A 30 fps H.264 rung of a 16:9 source.
fn resolved(short_side: u32) -> Resolved {
	Resolved {
		name: format!("video/{short_side}p"),
		short_side,
		size: Size::new(short_side * 16 / 9, short_side),
		bitrate: Rate::from_bps(600_000),
		cap: None,
		codec: moq_video::encode::Codec::H264,
		framerate: Some(fps(30)),
		cadence: Cadence::All,
		fallback: false,
		color: None,
	}
}

fn publish(rungs: impl IntoIterator<Item = Resolved>) -> Vec<Published> {
	let entry = |rung: &Resolved| source(rung.size.width, rung.size.height, Some(rung.bitrate.as_bps()));
	rungs
		.into_iter()
		.map(|rung| Published {
			entry: entry(&rung),
			rung,
			anchor: Default::default(),
		})
		.collect()
}

fn clock(at: moq_net::Timestamp) -> Option<hang::catalog::Clock> {
	Some(hang::catalog::Clock::new(at).unwrap())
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
	let ladder = self::ladder([high, low]);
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
	let ladder = self::ladder([rung]);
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

/// What the decoder is given ahead of a keyframe, or does to its pictures, is part of the stream it
/// decodes, though the codec string and container stay the same: a change rebuilds the decode.
#[test]
fn fields_and_parameter_sets_are_part_of_the_decode_stream() {
	assert!(!same_stream(&video(false), &video(true)));
	let mut before = video(false);
	before.description = Some(bytes::Bytes::from_static(b"old avcC"));
	let mut after = before.clone();
	after.description = Some(bytes::Bytes::from_static(b"new avcC"));
	assert!(same_stream(&before, &before.clone()));
	assert!(!same_stream(&before, &after));
}

/// Converting fields to progressive video makes a rung at the source's size useful at any bitrate.
/// A smaller rung fits with or without deinterlacing, under the source's bitrate either way.
#[test]
fn deinterlace_keeps_the_progressive_replacement() {
	let ladder = self::ladder([rung(720, 2_000_000), rung(1080, 4_000_000)]);
	let mut input = video(true);
	input.bitrate = Some(1_000_000);
	assert_eq!(rates(&resolve(&ladder, &input)), [(720, 786_432), (1080, 4_000_000)]);
	let disabled = resolve_rungs(&ladder, Deinterlace::Off, "video", &input).unwrap();
	assert_eq!(rates(&disabled), [(720, 786_432)]);
	assert_eq!(ladder.yields(&renditions([("video", input)])), ladder.rungs());
}

/// Rungs follow their source's `enabled` and preference, and a source catalog edit that changes only
/// those carries over to them.
#[test]
fn rungs_inherit_their_sources_standing() {
	let mut published = publish([resolved(360)]);
	for (enabled, preference) in [(false, 0), (true, 1), (true, -1)] {
		let mut input = source(1280, 720, Some(2_500_000));
		(input.enabled, input.preference) = (enabled, preference);
		let mut child = moq_mux::catalog::hang::Catalog::default();
		child.video.insert("video", input.clone()).unwrap();
		inherit(&mut published, &input);
		let mut out = moq_mux::catalog::hang::Catalog::default();
		populate(&mut out, &child, &published, None).unwrap();
		let entry = &out.video.renditions["video/360p"];
		assert_eq!((entry.enabled, entry.preference), (enabled, preference));
	}
}

/// A source's exact rate carries to its rungs, and one it doesn't declare stays unknown, zero being
/// hang's unknown rate too. A capped rung waits for a real one while the rest publish.
#[tokio::test]
async fn fractional_and_unknown_source_rates_stay_explicit() {
	let ladder = self::ladder([target(120, 100_000, None, Some(30)), target(180, 200_000, None, None)]);
	let ntsc = moq_video::FrameRate::new(30_000, 1_001).unwrap();
	for (declared, sides, rate) in [
		(Some(30_000.0 / 1_001.0), vec![120, 180], Some(ntsc)),
		(None, vec![180], None),
		(Some(0.0), vec![180], None),
	] {
		let mut input = source(320, 240, None);
		input.framerate = declared;
		let resolved = resolve(&ladder, &input);
		assert_eq!(self::sides(&resolved), sides, "{declared:?}");
		for rung in &resolved {
			assert_eq!((rung.framerate, rung.cadence), (rate, Cadence::All), "{declared:?}");
			let entry = rung_entry(rung, &input, &software(&[])).await.unwrap();
			assert_eq!(entry.framerate, rate.map(|rate| rate.as_f64()));
		}
	}
}

/// Rungs keep the source's coded aspect and orientation, and never upscale it: a rung no wider than
/// the coded short side fits, and one at it needs a known bitrate to undercut.
#[test]
fn rungs_take_their_geometry_from_the_source() {
	let ladder = self::ladder([rung(361, 600_000), rung(720, 2_500_000)]);
	for (width, height, bitrate, expected) in [
		(1920, 1080, Some(6_000_000), vec![(640, 360), (1280, 720)]),
		(1080, 1920, Some(6_000_000), vec![(360, 640), (720, 1280)]),
		(1280, 720, Some(3_000_000), vec![(640, 360), (1280, 720)]),
		(1280, 720, Some(2_500_000), vec![(640, 360)]),
		(1280, 720, Some(220_000), vec![(640, 360)]),
		(1280, 720, None, vec![(640, 360)]),
		(320, 1080, None, vec![]),
	] {
		let resolved = resolve(&ladder, &source(width, height, bitrate));
		let sizes: Vec<_> = resolved
			.iter()
			.map(|rung| (rung.size.width, rung.size.height))
			.collect();
		assert_eq!(sizes, expected, "{width}x{height} at {bitrate:?}");
		assert!(resolved.windows(2).all(|pair| pair[0].bitrate < pair[1].bitrate));
	}
	assert!(matches!(
		resolve_rungs(&ladder, Deinterlace::Auto, "video", &unsized_source()),
		Err(Error::SourceDimensions(_))
	));
}

/// A rung's entry is read out of the encoder that will serve it, so it describes the rung rather than
/// the source: a player picks between rungs on exactly these fields, before a single frame exists.
#[tokio::test]
async fn rung_entry_describes_the_rung() {
	let mut source = source(1920, 1080, Some(6_000_000));
	source.optimize_for_latency = Some(true);
	let entry = rung_entry(&resolved(360), &source, &software(&[])).await.unwrap();

	let VideoCodec::H264(h264) = &entry.codec else {
		panic!("expected H.264, got {}", entry.codec)
	};
	assert!(h264.in_band, "an avc3 rung carries its parameter sets in band");
	assert_eq!((entry.coded_width, entry.coded_height), (Some(640), Some(360)));
	assert_eq!(entry.bitrate, Some(600_000));
	assert_eq!(entry.framerate, Some(30.0));
	// Inherited from the source: latency is a property of the stream, not the ladder.
	assert_eq!(entry.optimize_for_latency, Some(true));
}

/// The probe opens in the colour the source declares, as serving does, so an encoder that refuses
/// it leaves the rung out. A source that changes colour probes again.
#[tokio::test]
async fn a_rung_probes_in_the_source_colour() {
	let ladder = self::ladder([rung(360, 600_000)]);
	let limited = source(1280, 720, Some(2_500_000));
	let mut full = limited.clone();
	let mut color = hang::catalog::Color::default();
	color.range = Some(hang::catalog::ColorRange::Full);
	full.color = Some(color);

	let resolved = resolve(&ladder, &full);
	assert!(!resolved[0].same_shape(&resolve(&ladder, &limited)[0]));
	let entry = rung_entry(&resolved[0], &full, &software(&[])).await.unwrap();
	let probed = entry.color.expect("the probe signalled no colour");
	assert_eq!(probed.range, Some(hang::catalog::ColorRange::Full));
}

/// A name is handed out once and never again: a retired rung's replacement
/// carries different content, so it needs a name no cache already holds groups
/// of.
#[test]
fn names_are_never_reused() {
	let rung = |short_side, codec| Resolved {
		codec,
		..resolved(short_side)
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
	// Nor does either carry the other's probed entry, which holds the codec string.
	assert!(rung(360, H264).same_shape(&rung(360, H264)));
	assert!(!rung(360, H264).same_shape(&rung(360, H265)));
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
		// The 480p and 720p rungs cost at least as much as the source, so all four are scaled down.
		(
			"bitrate-capped",
			vec![("video", source(1920, 1080, Some(capped)))],
			vec![240, 360, 480, 720],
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
			Ok(Some((name, config))) => resolve_rungs(&ladder, Deinterlace::Auto, &name, &config)
				.map(|rungs| self::sides(&rungs))
				.unwrap_or_default(),
			_ => Vec::new(),
		};
		let sides: Vec<_> = yielded.iter().map(|rung| rung.short_side).collect();
		assert_eq!(sides, resolved, "{case}");
		assert!(yielded.iter().all(|rung| ladder.rungs().contains(rung)), "{case}");
		assert_eq!(sides, expected, "{case}");
	}
}

/// The largest usable rendition is the source. An enabled one wins even when it ranks lower, since a
/// disabled one sends no frames, and one in another broadcast, or that this host can't decode, never
/// does: a software-only host decodes H.264 and nothing else, so a taller H.265 rendition loses to it
/// rather than failing once a rung opens its decoder.
///
/// One whose publisher has yet to open its camera has no dimensions, and `run` keeps waiting for a
/// snapshot it can use. Choosing it instead would fail on geometry before any rung could create the
/// demand that opens the camera. It will be usable, so an undecodable rendition that already knows its
/// picture is no reason to refuse: a simulcast publisher fills in each one's geometry separately.
#[tokio::test]
async fn chooses_the_best_usable_source() {
	use Codec::{Av1, H264, H265};
	let all = &[H264, H265, Av1][..];
	let low = || ("low", source(640, 360, None));
	let high = || ("high", source(1920, 1080, None));
	let disabled = |(name, mut config): (&'static str, VideoConfig)| {
		config.enabled = false;
		(name, config)
	};
	let mut remote = source(3840, 2160, None);
	remote.broadcast = Some(Relative::new("./other").unwrap());
	let ten_bit = coded(
		source(3840, 2160, None),
		AV1 {
			bit_depth: 10,
			..AV1::default()
		},
	);
	let hevc = ("hevc", self::hevc(1920, 1080));
	let av1 = ("av1", self::av1(3840, 2160));
	for (decodes, offered, expected) in [
		(all, vec![low(), high(), ("remote", remote)], Some("high")),
		(all, vec![av1.clone(), high()], Some("av1")),
		(all, vec![("av1", ten_bit), high()], Some("high")),
		(&[H264], vec![hevc.clone(), low(), av1.clone()], Some("low")),
		(&[H264, H265], vec![hevc.clone(), low(), av1], Some("hevc")),
		(all, vec![disabled(high()), low()], Some("low")),
		(all, vec![disabled(high()), disabled(low())], Some("high")),
		(all, vec![("video", unsized_source())], None),
		(&[H264], vec![hevc.clone(), ("low", unsized_source())], None),
		(&[H264], vec![hevc, low()], Some("low")),
	] {
		let offered = renditions(offered);
		let chosen = choose_source(&offered, &mut Decoders::assume(decodes)).await;
		match expected {
			Some(name) => {
				let (chosen, config) = chosen.unwrap().unwrap();
				assert_eq!((chosen.as_str(), &config), (name, &offered.renditions[name]));
			}
			None => assert!(matches!(chosen, Ok(None)), "{chosen:?}"),
		}
	}
}

/// Nothing on offer decodes here: a refusal carrying why the largest
/// rendition's decoder refused, rather than waiting on a complete catalog.
#[tokio::test]
async fn refuses_when_no_rendition_decodes() {
	let video = renditions([("small", hevc(640, 360)), ("large", hevc(1920, 1080))]);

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
/// again. That rendition is the source. Returning `None` would leave
/// `run` waiting on a catalog a static source never updates, with the stale
/// refusal still cached.
#[tokio::test]
async fn a_reopen_that_succeeds_is_the_source() {
	let video = renditions([("avc", source(640, 360, None))]);

	// Cached as refused without opening, the shape of a probe that failed once.
	let mut decoders = Decoders::assume(&[]);
	decoders.config.backend = moq_video::decode::Backend::Software;
	let (name, _) = choose_source(&video, &mut decoders).await.unwrap().unwrap();
	assert_eq!(name, "avc");
	assert!(decoders.probe(Codec::H264, &source(640, 360, None)).await);
}

/// The current source stays while it is still decodable, even when a taller rendition appears, and is
/// replaced once its codec changes to one this host can't decode. A disabled one gives way to an
/// enabled rendition, but stays put when every rendition is disabled, so its rungs inherit
/// `enabled: false` instead of switching.
#[tokio::test]
async fn follow_keeps_a_valid_source() {
	let mut video = renditions([
		("avc", source(640, 360, None)),
		("tall", source(1920, 1080, None)),
		("hevc", hevc(3840, 2160)),
	]);
	let mut decoders = Decoders::assume(&[Codec::H264]);
	let mut follows = async |video: &Video| follow_source(video, "avc", &mut decoders).await.unwrap().unwrap().0;
	assert_eq!(follows(&video).await, "avc");

	for config in video.renditions.values_mut() {
		config.enabled = false;
	}
	assert_eq!(follows(&video).await, "avc");
	video.renditions.get_mut("tall").unwrap().enabled = true;
	assert_eq!(follows(&video).await, "tall");

	video.renditions.insert("avc".to_string(), hevc(640, 360));
	assert_eq!(follows(&video).await, "tall");
}

/// A finished source stays listed, but the ladder moves to the live rendition that replaced it.
#[tokio::test]
async fn follow_source_leaves_a_finished_one() {
	let mut video = renditions([("a", source(1920, 1080, None))]);
	video.renditions.get_mut("a").unwrap().end = Some(1_000);
	let mut decoders = Decoders::assume(&[Codec::H264]);
	assert_eq!(follow_source(&video, "a", &mut decoders).await.unwrap().unwrap().0, "a");
	video.renditions.insert("b".to_string(), source(640, 360, None));
	assert_eq!(follow_source(&video, "a", &mut decoders).await.unwrap().unwrap().0, "b");
	assert_eq!(choose_source(&video, &mut decoders).await.unwrap().unwrap().0, "b");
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

/// A derivative carries its child's clock and rotation, inventing neither for a child without one.
#[test]
fn populate_mirrors_the_childs_clock_and_rotation() {
	let at = |micros| clock(moq_net::Timestamp::from_micros(micros).unwrap());
	for (clock, rotation) in [(at(1_751_846_400_000_000), Some(90.0)), (None, None)] {
		let mut child = moq_mux::catalog::hang::Catalog::<()>::default();
		child.sync.clock = clock;
		child.video.rotation = rotation;
		let mut out = moq_mux::catalog::hang::Catalog::<()>::default();
		(out.sync.clock, out.video.rotation) = (at(1), Some(180.0));
		populate(&mut out, &child, &[], None).unwrap();
		assert_eq!((out.sync.clock, out.video.rotation), (clock, rotation));
	}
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
	let clock = |micros| self::clock(moq_net::Timestamp::from_micros(micros).unwrap());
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
	let millis = self::clock(moq_net::Timestamp::from_millis(5).unwrap());
	assert_eq!(pinned(&mut anchor, clock(5_000)), clock(5_000));
	assert_eq!(pinned(&mut anchor, millis), millis);
	assert_eq!(pinned(&mut anchor, clock(5_001)), clock(5_000));
	// 5,000.5 microseconds floors to the anchor's microsecond but is a different mapping.
	let nanos =
		self::clock(moq_net::Timestamp::new(5_000_500, moq_net::Timescale::new(1_000_000_000).unwrap()).unwrap());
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

/// One in how many source pictures a cadence keeps.
fn divisor(cadence: Cadence) -> u32 {
	match cadence {
		Cadence::All => 1,
		Cadence::Divided { divisor, .. } => divisor.get(),
	}
}

/// An H.264 rung from an HEVC 1080p60 source at 6 Mbps serves players that can't decode the
/// source, so it is kept at the source's size though it costs more. A same-size rung in the
/// source's codec still has to undercut it, and no codec upscales.
#[test]
fn a_compatibility_rung_keeps_the_source_size_at_any_bitrate() {
	use moq_video::encode::Codec::{H264, H265};
	let mut input = hevc(1920, 1080);
	input.bitrate = Some(6_000_000);
	input.framerate = Some(60.0);
	let ladder = self::ladder([
		target(1440, 12_000_000, Some(H264), None),
		target(1080, 8_000_000, Some(H264), None),
		target(720, 2_500_000, None, Some(30)),
		target(1080, 7_000_000, Some(H265), None),
		target(720, 3_000_000, Some(H265), None),
	]);
	let resolved = fallbacks(&ladder, &input);
	let rate = |fps| Some(self::fps(fps));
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

	// At 1080p an H.264 source holds the H.264 rung to its bitrate and makes H.265 the fallback.
	let mut input = source(1920, 1080, Some(6_000_000));
	input.framerate = Some(60.0);
	let names: Vec<_> = fallbacks(&ladder, &input).into_iter().map(|rung| rung.name).collect();
	assert_eq!(names, ["video/720p", "video/720p-h265", "video/1080p-h265"]);
}

/// An AV1 rung is named after its codec, and one in the source's codec is no fallback.
#[test]
fn an_av1_source_ranks_its_own_codec_first() {
	use moq_video::encode::Codec::{Av1, H265};
	let ladder = self::ladder([
		target(480, 1_000_000, Some(Av1), None),
		target(480, 1_100_000, Some(H265), None),
	]);
	let mut input = source(1920, 1080, None);
	input.codec = VideoCodec::AV1(AV1::default());
	let resolved = fallbacks(&ladder, &input);
	assert_eq!(named(&resolved), [("video/480p-av1", false), ("video/480p-h265", true)]);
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
	let ladder = self::ladder([target(120, 100_000, None, Some(30))]);
	let mut input = source(320, 240, None);
	input.framerate = None;
	assert!(resolve(&ladder, &input).is_empty());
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
	let ladder = self::ladder([
		target(1080, 8_000_000, Some(H264), None),
		target(720, 2_500_000, None, Some(30)),
		target(720, 3_000_000, Some(H265), None),
	]);
	let mut published = publish(fallbacks(&ladder, &input));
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
	let mut av1 = self::av1(1920, 1080);
	av1.framerate = Some(60.0);
	let mut published = publish(fallbacks(&ladder, &av1));
	inherit(&mut published, &av1);
	assert_eq!(published.len(), 3);
	assert!(published.iter().all(|rung| rung.entry.preference == -1));
}

/// A ladder with codec fallback disabled keeps every rung in the source's tier.
/// Enabling `codec_fallback` makes every rung outside the source's codec a fallback.
#[test]
fn an_implicit_ladder_is_never_a_fallback() {
	let ladder = self::ladder([target(720, 2_500_000, None, None), target(1080, 8_000_000, None, None)]);
	let mut h265 = hevc(1920, 1080);
	h265.bitrate = Some(6_000_000);
	let mut av1 = self::av1(1920, 1080);
	av1.bitrate = Some(6_000_000);
	for input in [h265, av1] {
		let resolved = resolve(&ladder, &input);
		// 1080p costs more than the source, so it is dropped as it always was.
		assert_eq!(named(&resolved), [("video/720p", false)], "{}", input.codec);
		let mut published = publish(resolved);
		let mut input = input;
		input.preference = 2;
		inherit(&mut published, &input);
		assert_eq!(published[0].entry.preference, 2, "{}", input.codec);
	}

	// Naming a codec does not enable fallback policy or exempt the rung from filtering.
	let ladder = self::ladder([
		target(720, 2_500_000, None, None),
		target(1080, 8_000_000, Some(moq_video::encode::Codec::H264), None),
	]);
	let mut input = hevc(1920, 1080);
	input.bitrate = Some(6_000_000);
	let resolved = resolve(&ladder, &input);
	assert_eq!(named(&resolved), [("video/720p", false)]);

	// The explicit policy enables fallback behavior when requested.
	let ladder = self::ladder([
		target(720, 2_500_000, Some(moq_video::encode::Codec::H265), Some(30)),
		target(1080, 8_000_000, None, None),
	]);
	input.framerate = Some(60.0);
	let resolved = fallbacks(&ladder, &input);
	assert_eq!(named(&resolved), [("video/720p-h265", false), ("video/1080p", true)]);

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

	let published = publish([720, 360, 180].map(resolved));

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
	let rate = self::fps;
	let capped = |fps, divisor| Resolved {
		framerate: Some(moq_video::FrameRate::new(fps, divisor).unwrap()),
		cadence: Cadence::Divided {
			source: rate(fps),
			divisor: std::num::NonZeroU32::new(divisor).unwrap(),
		},
		..resolved(120)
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

#[path = "cap_test.rs"]
mod cap;

#[test]
fn a_same_size_bitrate_tie_retires_the_rung() {
	let ladder = ladder([rung(240, 300_000)]);
	let serving = resolve(&ladder, &source(320, 240, Some(300_001))).pop().unwrap();
	let tied = source(320, 240, Some(300_000));
	assert!(resolve(&ladder, &tied).is_empty());
	assert!(!holds(&ladder, Deinterlace::Auto, &serving, &tied, &Context::default()));
}
