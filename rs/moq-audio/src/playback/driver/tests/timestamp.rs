use super::super::confirmed_delay;
use std::time::Duration;

#[test]
fn rejects_inverted_and_isolated_playback_times() {
	let mut previous = None;
	let mut sample = |ms| confirmed_delay(&mut previous, Some(Duration::from_millis(ms)));
	assert_eq!(sample(10), Some(Duration::from_millis(10)));
	assert_eq!(sample(5000), Some(Duration::from_millis(10)));
	assert_eq!(sample(20), Some(Duration::from_millis(20)));
	assert_eq!(sample(30), Some(Duration::from_millis(20)));
	assert_eq!(sample(30), Some(Duration::from_millis(30)));
	assert_eq!(confirmed_delay(&mut previous, None), Some(Duration::from_millis(30)));
}
