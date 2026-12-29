use super::*;

#[test]
fn long_gop_offset_follows_the_aac_group_covering_six_seconds() {
	// Transport stream PTS from the long_gops fixture. One more 48 kHz AAC frame
	// in an earlier PES moves the audio group by 1,920 ticks on the 90 kHz clock.
	let nanos = |pts| Timestamp::from_scale(pts, 90_000).unwrap().as_nanos().unwrap();
	let video = nanos(402_000);
	let length = Duration::from_secs(2).as_nanos();
	for (pts, expected) in [(525_600, 1_373_333_334), (527_520, 1_394_666_667)] {
		let audio = nanos(pts);
		let offset = start_offset(video, &[(video, video, length), (audio, audio, length)]);
		assert_eq!(offset, Some(Duration::from_nanos(expected)));
	}
}

#[test]
fn start_info_uses_the_latest_first_media_sample() {
	let first = Timestamp::from_millis(4_466).unwrap().as_nanos().unwrap();
	let video = Timestamp::from_millis(4_466).unwrap().as_nanos().unwrap();
	let audio = Timestamp::from_millis(5_861).unwrap().as_nanos().unwrap();
	assert_eq!(
		start_offset(first, &[(first, video, 2_000_000_000), (first, audio, 2_000_000_000)]),
		Some(Duration::from_millis(1_395))
	);
	assert_eq!(start_offset(first, &[(first, video, 2_000_000_000)]), None);
	let later = [
		(first, video, 2_000_000_000),
		(first + 1_000_000_000, first + 1_500_000_000, 2_000_000_000),
	];
	assert_eq!(
		start_offset(
			first,
			&[
				(first, video, 2_000_000_000),
				(20_000_000_000, 20_000_000_000, 2_000_000_000)
			]
		),
		None
	);
	assert_eq!(start_offset(first, &later), Some(Duration::from_millis(1_500)));
}
