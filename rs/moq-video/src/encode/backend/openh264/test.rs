use super::super::super::encoder::Backend as Choice;
use super::*;
use crate::frame::{I420, Surface};

const SIZE: crate::Size = crate::Size {
	width: 320,
	height: 240,
};

fn config(bps: u64) -> Config {
	Config {
		backend: Choice::Software,
		bitrate: Some(moq_net::bandwidth::Rate::from_bps(bps)),
		join: std::time::Duration::from_secs(10),
		..Config::new(SIZE.width, SIZE.height, crate::FrameRate::new(30, 1).unwrap())
	}
}

/// A still ramp under grain that changes every frame, `grain` levels of it: more
/// costs more bits at any quantizer.
fn grainy(index: u64, grain: u64) -> Frame {
	let (w, h) = (SIZE.width as u64, SIZE.height as u64);
	let mut noise = 0x2545_f491_4f6c_dd1d ^ (index + 1).wrapping_mul(0x9e37_79b9_7f4a_7c15);
	let mut pixels = vec![128u8; I420::len(SIZE).unwrap()];
	for y in 0..h {
		for x in 0..w {
			noise ^= noise << 13;
			noise ^= noise >> 7;
			noise ^= noise << 17;
			pixels[(y * w + x) as usize] = (48 + (x + y) / 8 + noise % grain) as u8;
		}
	}
	let timestamp = moq_net::Timestamp::from_micros(index * 33_333).unwrap();
	Frame::new(timestamp, Surface::I420(I420::new(SIZE, pixels).unwrap()))
}

/// The coded sizes of each group's frames, over groups of `GROUP` source frames.
fn groups(config: &Config, grain: u64) -> Vec<Vec<usize>> {
	const GROUP: u64 = 24;
	let mut enc = Openh264::new(config).unwrap();
	(0..3)
		.map(|group| {
			(group * GROUP..(group + 1) * GROUP)
				.flat_map(|index| enc.encode_all(&grainy(index, grain), index % GROUP == 0).unwrap())
				.map(|unit| unit.payload.len())
				.collect()
		})
		.collect()
}

/// Cold rate control sizes the opening keyframe like a later one of the same
/// scene, both where its table would have spent a third as much and where it
/// would have spent half again more. A viewer sees the difference as a jump at
/// the group boundary.
#[test]
fn the_opening_keyframe_matches_a_later_one() {
	for (bps, grain) in [(1_000_000, 8), (200_000, 128)] {
		let groups = groups(&config(bps), grain);
		let (opening, later) = (groups[0][0], groups[1][0]);
		assert!(
			opening.abs_diff(later) * 10 < later,
			"{bps} bit/s, grain {grain}: opened with {opening} bytes, then {later}"
		);
	}
}

/// The picture measured before the opening keyframe is not charged to the
/// stream: under a cap that has to skip frames, the first group carries as many
/// as a later one, give or take where the skips land. Charged, it lost a third
/// of them.
#[test]
fn measuring_the_first_picture_skips_no_frames() {
	let groups = groups(&config(1_000_000), 128);
	let (opening, later) = (groups[0].len(), groups[1].len());
	assert!(later < 24, "nothing skipped to hold the cap");
	assert!(
		opening + 2 >= later,
		"the first group carries {opening} frames, a later one {later}"
	);
}
