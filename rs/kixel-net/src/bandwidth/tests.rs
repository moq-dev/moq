use super::*;

#[test]
fn a_limit_reports_each_change_to_every_clone() {
	let cap = Cap::new(Rate::from_kbps(8));
	let limit = Limit::default();
	let mut watch = limit.clone();
	assert_eq!(watch.get(), None);
	assert!(watch.poll_changed(&kio::Waiter::noop()).is_pending());

	limit.set(cap);
	assert_eq!(watch.poll_changed(&kio::Waiter::noop()), Poll::Ready(Some(cap)));
	assert!(watch.poll_changed(&kio::Waiter::noop()).is_pending());

	// A clone starts at the current cap.
	let mut late = limit.clone();
	assert!(late.poll_changed(&kio::Waiter::noop()).is_pending());
	limit.set(None);
	assert_eq!(late.poll_changed(&kio::Waiter::noop()), Poll::Ready(None));
}

#[test]
fn a_limit_get_marks_the_cap_seen() {
	let low = Cap::new(Rate::from_kbps(8));
	let high = Cap::new(Rate::from_kbps(16));
	let limit = Limit::new(low);
	let mut watch = limit.clone();

	// A cap read between the clone and a restore still reports the restore.
	limit.set(high);
	assert_eq!(watch.get(), Some(high));
	limit.set(low);
	assert_eq!(watch.poll_changed(&kio::Waiter::noop()), Poll::Ready(Some(low)));
}
