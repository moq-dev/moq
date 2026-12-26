use super::*;
use crate::catalog::hang::Catalog as Full;

/// Yields empty catalogs at the timestamps it holds, then ends.
struct Stamped(std::vec::IntoIter<Timestamp>);

impl Stream for Stamped {
	type Ext = ();

	fn poll_next(&mut self, _waiter: &kio::Waiter) -> Poll<crate::Result<Option<moq_json::Timed<Full>>>> {
		let next = self.0.next();
		Poll::Ready(Ok(next.map(|at| moq_json::Timed::new(Full::default(), at))))
	}
}

/// Every update of a catalog published at `stamps`, as whether it was held for its media, when it
/// takes effect, and when what it adds begins.
fn updates(stamps: Vec<Timestamp>, timed: bool) -> Vec<(bool, Option<u64>, Option<u64>)> {
	let mut schedule = Schedule::new(Stamped(stamps.into_iter()));
	let waiter = kio::Waiter::noop();
	let mut updates = Vec::new();
	loop {
		let (held, update) = match schedule.poll_arrived(timed, &waiter, |_| ()) {
			Poll::Ready(update) => (false, update.unwrap()),
			Poll::Pending => (true, schedule.take()),
		};
		let Some(Update { at, since, .. }) = update else {
			break;
		};
		let millis = |time: Duration| time.as_millis() as u64;
		updates.push((held, at.map(millis), since.map(millis)));
	}
	assert!(!schedule.live());
	updates
}

/// Each update after the first waits for its media, and a run a tick apart begins together.
#[test]
fn a_timed_update_is_held_for_its_media() {
	let stamps: Vec<_> = [5, 1_000, 1_001, 2_000]
		.map(|ms| Timestamp::from_millis(ms).unwrap())
		.into();
	assert_eq!(
		updates(stamps.clone(), true),
		[
			(false, None, None),
			(true, Some(1_000), Some(1_000)),
			(true, Some(1_001), Some(1_000)),
			(true, Some(2_000), Some(2_000)),
		]
	);
	// An export with a max delay applies each on arrival.
	assert_eq!(updates(stamps, false), [(false, None, None); 4]);
}

/// A scale-less catalog track says nothing about time, so its updates apply on arrival.
#[test]
fn an_unscaled_update_applies_on_arrival() {
	let stamps = [0, 1, 7].map(Timestamp::unscaled).into();
	assert_eq!(updates(stamps, true), [(false, None, None); 3]);
}
