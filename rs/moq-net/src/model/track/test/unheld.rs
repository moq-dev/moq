//! Groups that landed for a reader and that a pool with no room to hold them evicted first.
//!
//! Every step is explicit: the fill lands, a debt evicts it, and only then does its reader look.

use kio::Task as _;

use super::*;

/// How a reader asks for group 16, the only one it reads.
#[derive(Clone, Copy, Debug)]
enum Asks {
	/// As groups arrive.
	Arrival,
	/// As a publisher does, by rank.
	Ranked,
	/// In key order.
	Ordered,
	/// As a fetch.
	Fetch,
}

const ALL: [Asks; 4] = [Asks::Arrival, Asks::Ranked, Asks::Ordered, Asks::Fetch];

enum Reader {
	Arrival(Subscriber, bool),
	Ordered(Ordered),
	Fetch(Option<kio::Pending<Fetching>>),
}

impl Reader {
	fn new(track: &Producer, asks: Asks) -> Self {
		let window = Subscription::default().with_range(16..17);
		match asks {
			Asks::Arrival => Self::Arrival(track.subscribe(window), false),
			Asks::Ranked => Self::Arrival(track.subscribe(window), true),
			Asks::Ordered => Self::Ordered(track.subscribe(window).ordered()),
			Asks::Fetch => Self::Fetch(Some(track.consume().fetch_group(16, None))),
		}
	}

	/// The next group, `None` for the end.
	fn poll(&mut self) -> Poll<Result<Option<group::Consumer>>> {
		match self {
			Self::Arrival(subscriber, false) => subscriber.poll_recv_group(&kio::Waiter::noop()),
			Self::Arrival(subscriber, true) => subscriber.poll_recv_group_above(None, &kio::Waiter::noop()),
			Self::Ordered(ordered) => ordered.poll_next_group(&kio::Waiter::noop()),
			Self::Fetch(fetch) => match fetch {
				Some(fetching) => {
					let group = ready!(fetching.poll(&kio::Waiter::noop()));
					*fetch = None;
					Poll::Ready(group.map(Some))
				}
				None => Poll::Ready(Ok(None)),
			},
		}
	}
}

fn payload(len: usize) -> Vec<u8> {
	(0..=u8::MAX).cycle().take(len).collect()
}

/// Write group 16 into `group` as the publisher made it: one frame of `len` bytes at 16, ending
/// at 17.
fn write(mut group: group::Producer, len: usize) {
	let frame = Frame::new(Timestamp::from_millis(16).unwrap(), payload(len));
	group.write_frame(frame).unwrap();
	group.finish_at(17).unwrap();
}

/// Serve the fill `requests` was asked for group 16, if any, whole into a pool holding nothing,
/// where another group's debt evicts it before the reader looks again.
fn land(track: &Producer, requests: &Requests, edge: u64) -> bool {
	let Some(fill) = asked(requests) else {
		return false;
	};
	assert!(!fill.is_flight(), "asked for the cache");
	assert_eq!(fill.start(), Position::group(16));
	write(fill.accept(16, None).unwrap().expect("a fresh group"), 16);
	write_group(track, edge);
	assert!(
		!track.state.read().data.lookup.contains_key(&16),
		"evicted before its reader looks"
	);
	true
}

/// A reader of group 16 alone, which every fill it asks lands and the pool evicts first, and the
/// group it is handed all the same, if any. A time start looks its group up before asking for it.
fn evicted(track: &mut Producer, requests: &Requests, asks: Asks) -> (Reader, Option<group::Consumer>) {
	track.start_at(32).unwrap();
	write_group(track, 32);
	let mut reader = Reader::new(track, asks);
	let mut edge = 33;
	loop {
		if let Poll::Ready(Ok(Some(group))) = reader.poll() {
			assert!(edge > 33, "{asks:?}: nothing landed yet");
			return (reader, Some(group));
		}
		if !land(track, requests, edge) {
			assert!(edge > 33, "{asks:?}: group 16 is asked");
			return (reader, None);
		}
		edge += 1;
		assert!(edge <= 35, "{asks:?}: asked without end");
	}
}

/// The group reaches its reader whole and once, on one flight: from frame 0, with the
/// publisher's bytes at its timestamp, to its declared end, however large it is.
#[test]
fn a_group_the_cache_cannot_hold_reaches_its_reader_once() {
	for (asks, len) in ALL.into_iter().flat_map(|asks| [(asks, 16), (asks, 1 << 20)]) {
		let (mut track, _pool) = pooled_producer(0);
		let requests = track.requests().partial_groups();
		let (mut reader, group) = evicted(&mut track, &requests, asks);
		let mut group = group.unwrap_or_else(|| panic!("{asks:?} of {len}: group 16 is owed"));
		assert_eq!(group.start, 16, "{asks:?} of {len}");
		assert!(
			group.poll_read_frame(&kio::Waiter::noop()).is_pending(),
			"{asks:?} of {len}: nothing is made up"
		);
		let flight = asked(&requests).unwrap_or_else(|| panic!("{asks:?} of {len}: a flight is asked"));
		assert!(flight.is_flight(), "{asks:?} of {len}");
		assert_eq!(flight.start(), Position::group(16), "{asks:?} of {len}: from frame 0");
		write(flight.accept(16, None).unwrap().expect("a fresh group"), len);
		// More debt lands before the reader looks at the flight.
		write_group(&track, 40);

		let Poll::Ready(Ok(Some(frame))) = group.poll_read_frame(&kio::Waiter::noop()) else {
			panic!("{asks:?} of {len}: the frame is read");
		};
		assert_eq!(frame.payload.as_ref(), payload(len), "{asks:?} of {len}");
		assert_eq!(
			frame.timestamp,
			Timestamp::from_millis(16).unwrap(),
			"{asks:?} of {len}"
		);
		assert!(
			matches!(group.poll_read_frame(&kio::Waiter::noop()), Poll::Ready(Ok(None))),
			"{asks:?} of {len}: one frame"
		);
		assert!(
			matches!(group.poll_finished(&kio::Waiter::noop()), Poll::Ready(Ok(1))),
			"{asks:?} of {len}"
		);
		assert_eq!(group.end(), Some(17), "{asks:?} of {len}: its declared end");

		assert!(
			!matches!(reader.poll(), Poll::Ready(Ok(Some(_)))),
			"{asks:?} of {len}: once"
		);
		assert!(asked(&requests).is_none(), "{asks:?} of {len}: asked no more");
	}
}

/// A group its fill says no cache can hold is never asked into the cache again, though the pool
/// has room once its reader looks: the fill would say so again, without end.
#[test]
fn a_group_told_not_to_fit_is_not_asked_into_the_cache_again() {
	for asks in ALL {
		let (mut track, _pool) = pooled_producer(1 << 40);
		let requests = track.requests().partial_groups();
		track.start_at(32).unwrap();
		write_group(&track, 32);
		let mut reader = Reader::new(&track, asks);
		// A time start looks its group up before asking for it, so each is told once at most.
		let mut told = 0;
		let mut group = loop {
			if let Poll::Ready(Ok(Some(group))) = reader.poll() {
				break group;
			}
			assert!(told < 2, "{asks:?}: asked without end");
			let fill = asked(&requests).unwrap_or_else(|| panic!("{asks:?}: group 16 is owed"));
			assert!(fill.evict_groups(16..17), "{asks:?}");
			told += 1;
		};
		assert!(told > 0, "{asks:?}: nothing landed yet");
		assert!(asked(&requests).is_none(), "{asks:?}: not asked again");
		assert!(group.poll_read_frame(&kio::Waiter::noop()).is_pending(), "{asks:?}");
		let flight = asked(&requests).unwrap_or_else(|| panic!("{asks:?}: a flight is asked"));
		assert!(flight.is_flight(), "{asks:?}");
	}
}

/// A source refusing the flight ends the read there: the reader gets no frame and no clean end,
/// and nothing asks again.
#[test]
fn a_refused_flight_makes_up_nothing() {
	for asks in ALL {
		let (mut track, _pool) = pooled_producer(0);
		let requests = track.requests().partial_groups();
		let (mut reader, group) = evicted(&mut track, &requests, asks);
		let mut group = group.unwrap_or_else(|| panic!("{asks:?}: group 16 is owed"));
		assert!(group.poll_read_frame(&kio::Waiter::noop()).is_pending(), "{asks:?}");
		let flight = asked(&requests).unwrap_or_else(|| panic!("{asks:?}: a flight is asked"));
		flight.refuse_groups(16..17, Error::Stream(StreamError::NotFound));
		drop(flight);

		assert!(
			matches!(group.poll_read_frame(&kio::Waiter::noop()), Poll::Ready(Err(_))),
			"{asks:?}: failed, not ended"
		);
		assert!(
			!matches!(group.poll_finished(&kio::Waiter::noop()), Poll::Ready(Ok(_))),
			"{asks:?}"
		);
		assert_eq!(group.end(), None, "{asks:?}");
		drop(group);
		assert!(
			!matches!(reader.poll(), Poll::Ready(Ok(Some(_)))),
			"{asks:?}: handed out once"
		);
		assert!(asked(&requests).is_none(), "{asks:?}: asked no more");
	}
}

/// A source that refuses the group itself is believed: no group is handed out at all.
#[test]
fn a_refused_group_is_not_handed_out() {
	for asks in ALL {
		let (mut track, _pool) = pooled_producer(0);
		let requests = track.requests().partial_groups();
		track.start_at(32).unwrap();
		write_group(&track, 32);
		let mut reader = Reader::new(&track, asks);
		assert!(reader.poll().is_pending(), "{asks:?}");
		let fill = asked(&requests).unwrap_or_else(|| panic!("{asks:?}: group 16 is asked"));
		fill.refuse_groups(16..17, Error::Stream(StreamError::NotFound));
		drop(fill);
		write_group(&track, 33);
		assert!(!matches!(reader.poll(), Poll::Ready(Ok(Some(_)))), "{asks:?}");
		assert!(asked(&requests).is_none(), "{asks:?}: asked no more");
	}
}

/// With handlers that serve whole groups alone, as before lite-07, nothing brings the group
/// back without the cache holding it, so its reader still gives it up rather than asking
/// without end.
#[test]
fn a_group_no_flight_serves_is_given_up() {
	for asks in ALL {
		let (mut track, _pool) = pooled_producer(0);
		let requests = track.requests();
		let (_reader, group) = evicted(&mut track, &requests, asks);
		assert!(group.is_none(), "{asks:?}");
	}
}

/// A group owed but not held still ages: the budget gives it up as it would any other, rather
/// than handing out one nobody wants any more.
#[test]
fn an_unheld_group_past_its_budget_is_given_up() {
	for asks in [Asks::Arrival, Asks::Ranked, Asks::Ordered] {
		let (mut track, _pool) = pooled_producer(0);
		let requests = track.requests().partial_groups();
		track.start_at(32).unwrap();
		write_group(&track, 32);
		let mut reader = Reader::new(&track, asks);
		// The time start's lookup, then the group.
		for edge in [33, 34] {
			assert!(reader.poll().is_pending(), "{asks:?}");
			assert!(land(&track, &requests, edge), "{asks:?}");
		}
		let window = within(Duration::ZERO, 17);
		match &mut reader {
			Reader::Arrival(subscriber, _) => subscriber.update(window).unwrap(),
			Reader::Ordered(ordered) => ordered.update(window).unwrap(),
			Reader::Fetch(_) => unreachable!(),
		}
		assert!(!matches!(reader.poll(), Poll::Ready(Ok(Some(_)))), "{asks:?}");
		assert!(
			asked(&requests).is_none_or(|fill| !fill.is_flight()),
			"{asks:?}: no flight"
		);
	}
}

/// A fetch judges its group before what the cache lost of it: one that aged out meanwhile is
/// stale, not owed.
#[test]
fn a_stale_fetch_is_not_handed_a_lost_group() {
	let pool = cache::Pool::new(cache::Config::default().with_capacity(0));
	let broadcast = broadcast::Info {
		pool,
		..Default::default()
	};
	let info = Info::timed().with_max_age(Duration::from_millis(20));
	let mut track = Producer::new(Arc::new(broadcast), "test", info);
	let requests = track.requests().partial_groups();
	track.start_at(32).unwrap();
	write_group(&track, 32);
	let mut reader = Reader::new(&track, Asks::Fetch);
	assert!(reader.poll().is_pending());
	assert!(land(&track, &requests, 33));
	// The next group presents a full max age after it.
	write_group(&track, 60);
	assert!(matches!(
		reader.poll(),
		Poll::Ready(Err(Error::Stream(StreamError::Old)))
	));
	assert!(asked(&requests).is_none(), "asked no more");
}

/// A slice another fetch left cached serves none of a whole fetch, so it does not stand in for
/// the group the cache lost.
#[test]
fn a_cached_slice_does_not_hide_a_lost_group() {
	let (mut track, _pool) = pooled_producer(1 << 40);
	let requests = track.requests().partial_groups();
	track.start_at(32).unwrap();
	write_group(&track, 32);
	let mut reader = Reader::new(&track, Asks::Fetch);
	assert!(reader.poll().is_pending());
	let whole = asked(&requests).expect("the group is asked");
	let _slice = track.consume().fetch_group(
		16,
		group::Fetch {
			frame_start: 1,
			..Default::default()
		},
	);
	let slice = asked(&requests).expect("the slice is asked");
	let mut slice = slice.accept(16, None).unwrap().expect("a fresh group");
	let frame = Frame::new(Timestamp::from_millis(17).unwrap(), &b"tail"[..]);
	slice.write_frame(frame).unwrap();
	slice.finish().unwrap();
	assert!(track.state.read().data.lookup.contains_key(&16), "the slice is cached");

	assert!(whole.evict_groups(16..17));
	let Poll::Ready(Ok(Some(mut group))) = reader.poll() else {
		panic!("group 16 is owed");
	};
	assert!(group.poll_read_frame(&kio::Waiter::noop()).is_pending());
	let flight = asked(&requests).expect("a flight is asked");
	assert_eq!((flight.is_flight(), flight.start()), (true, Position::group(16)));
}

/// What a moq-transport publisher said of the group comes from the flight too: a header written
/// before it lands would describe a plain group.
#[test]
fn a_lost_groups_relay_state_waits_for_its_flight() {
	for asks in ALL {
		let (mut track, _pool) = pooled_producer(0);
		let requests = track.requests().partial_groups();
		let (_reader, group) = evicted(&mut track, &requests, asks);
		let mut group = group.unwrap_or_else(|| panic!("{asks:?}: group 16 is owed"));
		assert!(group.poll_wire(&kio::Waiter::noop()).is_pending(), "{asks:?}");
		let flight = asked(&requests).unwrap_or_else(|| panic!("{asks:?}: a flight is asked"));
		let landing = flight.accept(16, None).unwrap().expect("a fresh group");
		assert!(
			group.poll_wire(&kio::Waiter::noop()).is_pending(),
			"{asks:?}: not set yet"
		);
		let wire = group::Wire {
			sparse: false,
			first_object: true,
			first_id: 6,
			extensions: true,
			has_end: true,
			hole: None,
			last: None,
		};
		landing.set_wire(wire).unwrap();
		write(landing, 16);
		let Poll::Ready(Ok(Some(wire))) = group.poll_wire(&kio::Waiter::noop()) else {
			panic!("{asks:?}: the publisher's relay state");
		};
		assert_eq!(
			(wire.first_id, wire.extensions, wire.has_end),
			(6, true, true),
			"{asks:?}"
		);
		assert!(
			matches!(group.poll_read_frame(&kio::Waiter::noop()), Poll::Ready(Ok(Some(_)))),
			"{asks:?}"
		);
	}
}

/// A group that finished empty before the pool evicted it said all there is to say of it: its
/// header waits for no flight.
#[test]
fn an_evicted_empty_groups_relay_state_is_known() {
	let (track, _pool) = pooled_producer(1 << 40);
	let requests = track.requests().partial_groups();
	let group = track.create_empty(group::Info { start: 16 }).unwrap();
	group.finish().unwrap();
	let mut reader = track.consume().peek_group(16).expect("cached");
	write_group(&track, 32);
	track.evict(16);
	assert!(!track.state.read().data.lookup.contains_key(&16), "evicted");
	assert!(matches!(reader.poll_wire(&kio::Waiter::noop()), Poll::Ready(Ok(None))));
	assert!(asked(&requests).is_none(), "no flight");
}
