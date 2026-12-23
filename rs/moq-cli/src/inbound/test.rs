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
		source: None,
		rate: None,
		active: true,
		sent: None,
	}
}

/// The publisher follows the best session, ignores ones without an estimate, and backs off once
/// only slow ones are left.
#[test]
fn follows_the_highest_session() {
	let inbound = Inbound::new();
	let estimate = inbound.shared.estimate.weak().consume();
	let (mut fast, mut slow) = (follower(&inbound), follower(&inbound));
	let mut unmeasured = follower(&inbound);
	assert_eq!(estimate.peek(), None);

	slow.set(Some(Rate::from_bps(1_000_000)));
	assert_eq!(estimate.peek(), Some(Rate::from_bps(1_000_000)));
	fast.set(Some(Rate::from_bps(8_000_000)));
	assert_eq!(estimate.peek(), Some(Rate::from_bps(8_000_000)));
	unmeasured.set(None);
	assert_eq!(estimate.peek(), Some(Rate::from_bps(8_000_000)));

	drop(fast);
	assert_eq!(estimate.peek(), Some(Rate::from_bps(1_000_000)));
	drop(slow);
	assert_eq!(estimate.peek(), None);
}

/// A paused session's estimate is as old as its pause, so it stops counting until the session
/// carries media again. Once every one is paused, the publisher holds its rate.
#[test]
fn a_paused_session_stops_counting() {
	let inbound = Inbound::new();
	let estimate = inbound.shared.estimate.weak().consume();
	let (mut fast, mut slow) = (follower(&inbound), follower(&inbound));
	fast.set(Some(Rate::from_bps(8_000_000)));
	slow.set(Some(Rate::from_bps(1_000_000)));

	// The totals each has sent, a window apart: keep-alives or media.
	fast.measure(Some(100_000));
	slow.measure(Some(100_000));
	assert_eq!(estimate.peek(), Some(Rate::from_bps(8_000_000)), "both just joined");
	fast.measure(Some(100_200));
	slow.measure(Some(104_000));
	assert_eq!(estimate.peek(), Some(Rate::from_bps(1_000_000)));
	slow.measure(Some(104_200));
	assert_eq!(estimate.peek(), None, "nothing is measured");
	fast.measure(Some(104_200));
	assert_eq!(estimate.peek(), Some(Rate::from_bps(8_000_000)), "it resumed");

	// Traffic from while nothing read the estimate says nothing about the next window.
	slow.stop();
	fast.stop();
	assert_eq!(estimate.peek(), None);
	slow.set(Some(Rate::from_bps(1_000_000)));
	slow.measure(Some(200_000));
	slow.measure(Some(200_200));
	assert_eq!(estimate.peek(), None, "it only sent keep-alives");
}

/// A reservation on the publisher's allocator reads its slice of that highest estimate.
#[test]
fn reservations_divide_it() {
	let inbound = Inbound::new();
	let mut session = follower(&inbound);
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
