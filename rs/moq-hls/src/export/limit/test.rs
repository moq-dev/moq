use hang::catalog::{AudioCodec, AudioConfig, VideoCodec, VideoConfig};

use super::*;

#[derive(serde::Deserialize)]
struct Limits {
	bytes: usize,
	renditions: usize,
	includes: usize,
}

fn limits() -> Limits {
	serde_json::from_str(include_str!("../../../../hang/fixtures/catalog-limits.json")).unwrap()
}

#[test]
fn a_share_starts_at_hangs_limits_and_never_adds_up_to_more_than_the_total() {
	let limits = limits();
	assert_eq!((RENDITIONS, BYTES), (limits.renditions, 2 * limits.bytes));
	let full = Cost {
		renditions: limits.renditions,
		bytes: 2 * limits.bytes,
	};
	for includes in 0..=CATALOGS {
		assert_eq!(Cost::share(includes), full, "{includes}");
	}
	for includes in CATALOGS..=limits.includes {
		let share = Cost::share(includes);
		assert!(share.renditions * includes <= CATALOGS * RENDITIONS, "{includes}");
		assert!(share.bytes * includes <= CATALOGS * BYTES, "{includes}");
		assert!(share.renditions >= 16, "{includes}");
	}
}

#[test]
fn a_cost_counts_both_kinds() {
	let mut catalog = Catalog::default();
	(catalog.video.renditions).insert("v".into(), VideoConfig::new(VideoCodec::VP8));
	(catalog.audio.renditions).insert("a".into(), AudioConfig::new(AudioCodec::Opus, 48_000, 2));
	let cost = Cost::new(&catalog);
	assert_eq!(cost.renditions, 2);
	assert_eq!(cost.bytes, serde_json::to_vec(&catalog).unwrap().len());
}

#[test]
fn a_cost_fits_up_to_either_limit() {
	let share = Cost {
		renditions: 2,
		bytes: 10,
	};
	assert!(share.fits(share));
	assert!(!Cost { renditions: 3, ..share }.fits(share));
	assert!(!Cost { bytes: 11, ..share }.fits(share));
}

#[test]
fn a_room_still_takes_a_shorter_entry_after_refusing_one() {
	let mut room = Room::new(10);
	assert!(room.take(6));
	assert!(!room.take(5));
	assert!(room.take(4));
	assert!(!room.take(1));
	assert_eq!(room.refused, 2);
}
