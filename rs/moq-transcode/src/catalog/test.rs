use super::*;
use crate::Rung;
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

	let plan = ladder.resolve(&catalog).unwrap();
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
	let plan = ladder.resolve(&catalog).unwrap();
	assert_eq!(plan.source, "off");
	assert_eq!(plan.rungs[1].size, Size::new(640, 360));
}

#[test]
fn resolve_distinguishes_a_filtered_ladder_from_an_unusable_source() {
	let rung = Rung::new(1080, Rate::from_bps(4_000_000));
	let ladder = Ladder::new([rung]).unwrap();
	let mut catalog = Video::default();
	assert!(ladder.resolve(&catalog).is_none());
	for bitrate in [None, Some(rung.bitrate.as_bps())] {
		let mut input = video(false);
		input.bitrate = bitrate;
		catalog.renditions.insert("video".into(), input);
		let plan = ladder.resolve(&catalog).unwrap();
		assert_eq!(plan.source, "video");
		assert!(plan.rungs.is_empty());
		assert!(ladder.yields(&catalog).is_empty());
	}
	catalog.renditions.get_mut("video").unwrap().framerate = Some(f64::NAN);
	assert!(ladder.resolve(&catalog).is_none());
	assert!(ladder.yields(&catalog).is_empty());
}

#[test]
fn deinterlace_changes_the_stream_and_makes_an_equal_size_rung_useful() {
	assert!(!same_stream(&video(false), &video(true)));
	let rung = Rung::new(1080, Rate::from_bps(4_000_000));
	let ladder = Ladder::new([rung]).unwrap();
	let mut catalog = Video::default();
	catalog.insert("video", video(true)).unwrap();
	let plan = ladder.resolve(&catalog).unwrap();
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
