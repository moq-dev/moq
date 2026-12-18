use super::*;

fn sizes(ladder: &Ladder) -> Vec<u32> {
	ladder.rungs().iter().map(|rung| rung.short_side).collect()
}

/// The operator writes the ladder top-down (or in whatever order), and it
/// still resolves to one canonical bottom-up ranking.
#[test]
fn custom_ladder_out_of_order() {
	let ladder = Ladder::new([
		Rung::new(720, moq_net::bandwidth::Rate::from_bps(2_500_000)),
		Rung::new(240, moq_net::bandwidth::Rate::from_bps(350_000)),
		Rung::new(480, moq_net::bandwidth::Rate::from_bps(1_200_000)),
	])
	.unwrap();
	assert_eq!(sizes(&ladder), [240, 480, 720]);
	// The neighbour is the next rendition down, which is what the band
	// formula reads.
	assert_eq!(ladder.rungs()[1].bitrate.as_bps(), 1_200_000);
	assert_eq!(ladder.rungs()[0].bitrate.as_bps(), 350_000);
}

/// Two rungs at one maximum: neither is the lower, so there is no ladder.
#[test]
fn duplicate_ceiling_is_refused() {
	let err = Ladder::new([
		Rung::new(720, moq_net::bandwidth::Rate::from_bps(2_500_000)),
		Rung::new(480, moq_net::bandwidth::Rate::from_bps(2_500_000)),
	])
	.unwrap_err();
	assert_eq!(
		err,
		Error::DuplicateBitrate {
			bitrate: moq_net::bandwidth::Rate::from_bps(2_500_000),
			first: 480,
			second: 720,
		}
	);
}

/// Odd sizes round to even, so a ladder can collide on a size it never
/// literally wrote. Silently dropping one rung would move its neighbour's
/// "next lower rendition", so it is refused too.
#[test]
fn duplicate_size_is_refused() {
	let err = Ladder::new([
		Rung::new(721, moq_net::bandwidth::Rate::from_bps(2_500_000)),
		Rung::new(720, moq_net::bandwidth::Rate::from_bps(1_200_000)),
	])
	.unwrap_err();
	assert_eq!(
		err,
		Error::Unordered {
			short_side: 720,
			bitrate: moq_net::bandwidth::Rate::from_bps(2_500_000),
			below_short_side: 720,
			below_bitrate: moq_net::bandwidth::Rate::from_bps(1_200_000),
		}
	);
}

/// Paying more for a smaller picture: bitrate and resolution disagree about
/// which rendition is lower, and guessing either one mis-ranks the ladder.
#[test]
fn resolution_inversion_is_refused() {
	let err = Ladder::new([
		Rung::new(1080, moq_net::bandwidth::Rate::from_bps(1_000_000)),
		Rung::new(360, moq_net::bandwidth::Rate::from_bps(3_000_000)),
	])
	.unwrap_err();
	assert_eq!(
		err,
		Error::Unordered {
			short_side: 360,
			bitrate: moq_net::bandwidth::Rate::from_bps(3_000_000),
			below_short_side: 1080,
			below_bitrate: moq_net::bandwidth::Rate::from_bps(1_000_000),
		}
	);
}

#[test]
fn rung_without_a_rendition_is_refused() {
	assert_eq!(
		Ladder::new([Rung::new(1, moq_net::bandwidth::Rate::from_bps(350_000))]).unwrap_err(),
		Error::Empty {
			short_side: 1,
			bitrate: moq_net::bandwidth::Rate::from_bps(350_000)
		}
	);
	assert_eq!(
		Ladder::new([Rung::new(240, moq_net::bandwidth::Rate::from_bps(0))]).unwrap_err(),
		Error::Empty {
			short_side: 240,
			bitrate: moq_net::bandwidth::Rate::from_bps(0)
		}
	);
}

/// The default rungs are the formula's 16:9 caps at 30 fps, so the ladder and a camera
/// encoder at the same size price a rendition alike.
#[test]
fn default_rungs_follow_the_cap_formula() {
	let rungs: Vec<(u32, u64)> = Ladder::default()
		.rungs()
		.iter()
		.map(|rung| (rung.short_side, rung.bitrate.as_bps() / 10_000))
		.collect();
	assert_eq!(rungs, [(240, 68), (360, 142), (480, 227), (720, 397), (1080, 596)]);
}

#[test]
fn empty_ladder_is_allowed() {
	assert!(Ladder::new([]).unwrap().rungs().is_empty());
}

fn rung(short_side: u32, bps: u64, codec: Option<moq_video::encode::Codec>) -> Rung {
	let mut rung = Rung::new(short_side, moq_net::bandwidth::Rate::from_bps(bps));
	rung.codec = codec;
	rung
}

/// Each codec is ranked on its own: an H.264 compatibility rung can cost more than a
/// taller H.265 one, or the same, and still be the top of its own codec.
#[test]
fn codecs_rank_apart() {
	use moq_video::encode::Codec::{H264, H265};
	let rungs = [
		rung(1080, 8_000_000, Some(H264)),
		rung(720, 2_500_000, None),
		rung(1080, 2_500_000, Some(H265)),
		rung(360, 600_000, Some(H265)),
	];
	let ladder = Ladder::new(rungs).unwrap();
	let order: Vec<_> = ladder
		.rungs()
		.iter()
		.map(|rung| (rung.short_side, rung.output_codec()))
		.collect();
	assert_eq!(order, [(360, H265), (720, H264), (1080, H265), (1080, H264)]);
	// Any input order resolves to the same ladder, ties across codecs included.
	let reversed = Ladder::new(rungs.into_iter().rev()).unwrap();
	assert_eq!(reversed, ladder);
}

/// Within one codec the old rules hold, and an unset codec is H.264.
#[test]
fn a_codec_is_still_ordered_within() {
	use moq_video::encode::Codec::{H264, H265};
	assert_eq!(
		Ladder::new([rung(720, 2_500_000, None), rung(480, 2_500_000, Some(H264))]).unwrap_err(),
		Error::DuplicateBitrate {
			bitrate: moq_net::bandwidth::Rate::from_bps(2_500_000),
			first: 480,
			second: 720,
		}
	);
	// The H.264 rung between them is no excuse: the two H.265 rungs disagree.
	assert_eq!(
		Ladder::new([
			rung(1080, 1_000_000, Some(H265)),
			rung(720, 2_000_000, None),
			rung(360, 3_000_000, Some(H265)),
		])
		.unwrap_err(),
		Error::Unordered {
			short_side: 360,
			bitrate: moq_net::bandwidth::Rate::from_bps(3_000_000),
			below_short_side: 1080,
			below_bitrate: moq_net::bandwidth::Rate::from_bps(1_000_000),
		}
	);
}
