use super::*;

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
fn deinterlace_changes_the_stream_and_makes_an_equal_size_rung_useful() {
	assert!(!same_stream(&video(false), &video(true)));
	let rung = crate::Rung::new(1080, moq_net::bandwidth::Rate::from_bps(4_000_000));
	let ladder = Ladder::new([rung]).unwrap();
	let mut catalog = Video::default();
	catalog.insert("video", video(true)).unwrap();
	assert_eq!(ladder.yields(&catalog), [rung]);
}

#[test]
fn deinterlace_only_exempts_the_progressive_replacement_from_the_bitrate_cap() {
	let ladder = Ladder::new([
		crate::Rung::new(720, moq_net::bandwidth::Rate::from_bps(2_000_000)),
		crate::Rung::new(1080, moq_net::bandwidth::Rate::from_bps(4_000_000)),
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
