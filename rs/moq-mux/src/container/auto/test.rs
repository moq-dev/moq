//! Exports of sources that hand over whole GOPs at once, on a mocked clock.

use std::time::Duration;

use super::MAX_DECLARED;
use crate::container::test_util::{Moving, SPS};

/// What a publisher declares counts, up to a bound.
#[test]
fn the_delay_is_the_largest_declared_past_the_margin() {
	let ms = Duration::from_millis;
	let size = |declared: &[(Option<Duration>, Option<Duration>)]| super::delay(ms(500), declared.iter().copied());
	assert_eq!(size(&[]), ms(500));
	assert_eq!(size(&[(None, None)]), ms(500));
	assert_eq!(
		size(&[(None, Some(ms(2000))), (Some(ms(300)), Some(ms(1900)))]),
		ms(2700)
	);
	assert_eq!(size(&[(Some(Duration::MAX), Some(ms(1)))]), ms(500) + MAX_DECLARED);
}

/// A disabled rendition owes the output nothing, however it ended.
#[test]
fn a_disabled_rendition_stays_so_until_listed_enabled() {
	let mut catalog = crate::catalog::hang::Catalog::<()>::default();
	let mut config = Moving::config("live", None, SPS);
	config.enabled = false;
	catalog.video.renditions.insert("live".to_string(), config);

	let live = "live".to_string();
	let mut disabled = super::Disabled::<String>::default();
	disabled.update(&catalog, |_| true, str::to_owned);
	assert!(disabled.contains(&live));
	let config = catalog.video.renditions.remove("live").unwrap();
	disabled.update(&catalog, |_| true, str::to_owned);
	assert!(disabled.contains(&live), "retired as its track ended");
	disabled.update(&catalog, |_| false, str::to_owned);
	assert!(!disabled.contains(&live), "forgotten with its track");
	catalog.video.renditions.insert("live".to_string(), config);
	catalog.video.renditions.get_mut("live").unwrap().enabled = true;
	disabled.update(&catalog, |_| true, str::to_owned);
	assert!(!disabled.contains(&live));
}
