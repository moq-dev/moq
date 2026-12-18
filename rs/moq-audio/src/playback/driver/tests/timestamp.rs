use super::super::DelayFilter;
use std::time::Duration;

#[test]
fn rejects_inverted_and_isolated_playback_times() {
	let mut filter = DelayFilter::default();
	let mut sample = |ms| filter.observe(Some(Duration::from_millis(ms)));
	assert_eq!(sample(10), None);
	assert_eq!(sample(5000), Some(Duration::from_millis(10)));
	assert_eq!(sample(20), Some(Duration::from_millis(20)));
	assert_eq!(sample(30), Some(Duration::from_millis(30)));
	assert_eq!(sample(30), Some(Duration::from_millis(30)));
	assert_eq!(filter.observe(None), Some(Duration::from_millis(30)));
}

#[test]
fn ignores_isolated_delay_spikes_and_converges() {
	let mut filter = DelayFilter::default();
	let observe = |filter: &mut DelayFilter, ms| filter.observe(Some(Duration::from_millis(ms)));
	assert_eq!(observe(&mut filter, 150), None);
	assert_eq!(observe(&mut filter, 150), Some(Duration::from_millis(150)));
	assert_eq!(observe(&mut filter, 0), Some(Duration::from_millis(150)));
	assert_eq!(observe(&mut filter, 150), Some(Duration::from_millis(150)));
	assert_eq!(observe(&mut filter, 200), Some(Duration::from_millis(150)));
	assert_eq!(observe(&mut filter, 200), Some(Duration::from_millis(200)));
}
