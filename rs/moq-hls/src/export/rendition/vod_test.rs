use super::*;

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
