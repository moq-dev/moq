use super::*;

fn follower(inbound: &Inbound) -> Follower {
	let id = {
		let mut sessions = inbound.shared.sessions.lock().unwrap();
		let id = sessions.next;
		sessions.next += 1;
		sessions.rates.insert(id, None);
		id
	};
	Follower {
		shared: inbound.shared.clone(),
		id,
		demand: inbound.shared.estimate.demand(),
		wanted: false,
		idle: true,
		source: None,
	}
}

/// The publisher follows the most congested session, ignores ones without an estimate, and
/// recovers once that session leaves.
#[test]
fn follows_the_lowest_session() {
	let inbound = Inbound::new();
	let estimate = inbound.shared.estimate.weak().consume();
	let (fast, slow) = (follower(&inbound), follower(&inbound));
	let unmeasured = follower(&inbound);
	assert_eq!(estimate.peek(), None);

	fast.set(Some(Rate::from_bps(8_000_000)));
	assert_eq!(estimate.peek(), Some(Rate::from_bps(8_000_000)));
	slow.set(Some(Rate::from_bps(1_000_000)));
	assert_eq!(estimate.peek(), Some(Rate::from_bps(1_000_000)));
	unmeasured.set(None);
	assert_eq!(estimate.peek(), Some(Rate::from_bps(1_000_000)));

	drop(slow);
	assert_eq!(estimate.peek(), Some(Rate::from_bps(8_000_000)));
	drop(fast);
	assert_eq!(estimate.peek(), None);
}

/// A reservation on the publisher's allocator reads its slice of that lowest estimate.
#[test]
fn reservations_divide_it() {
	let inbound = Inbound::new();
	let session = follower(&inbound);
	let broadcast = moq_net::broadcast::Producer::new(Default::default());
	let track = broadcast.unique_track(".avc3", moq_net::track::Info::default());
	let reservation = inbound.allocator().reserve(&track.demand(), Rate::from_bps(4_000_000));
	session.set(Some(Rate::from_bps(2_000_000)));
	let slice = reservation.rate();
	assert!(
		slice.is_some_and(|slice| slice <= Rate::from_bps(2_000_000)),
		"{slice:?}"
	);
}

/// A report carries the lowest session's estimate, and reading it asks no session to sample one.
#[test]
fn a_report_reads_it_without_demand() {
	let inbound = Inbound::new();
	let uplink = crate::report::Uplink {
		connection: None,
		inbound: Some(inbound.clone()),
	};
	let rate = || uplink.transport().rate;
	assert_eq!(rate(), None);
	let (fast, slow) = (follower(&inbound), follower(&inbound));
	fast.set(Some(Rate::from_bps(8_000_000)));
	slow.set(Some(Rate::from_bps(1_000_000)));
	assert_eq!(rate(), Some(1_000_000));
	drop(slow);
	assert_eq!(rate(), Some(8_000_000));
	assert!(!inbound.shared.estimate.demand().wanted(), "a report is no demand");
}
