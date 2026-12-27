use super::*;
use crate::{
	StreamError, Timescale, Timestamp,
	datagram::{Datagram, Producer},
};

const NAME: &str = "audio";

/// A broadcast a front may serve from, over a received route of a carried identity.
struct Upstream {
	broadcast: broadcast::Producer,
	source: Source,
}

impl Upstream {
	fn new() -> Self {
		let broadcast = broadcast::Info::new().produce();
		let source = Source {
			broadcast: broadcast.consume(),
			local: false,
			carried: true,
			claim: false,
		};
		Self { broadcast, source }
	}

	/// One already serving the track.
	fn serving(info: Info) -> (Self, Producer) {
		let upstream = Self::new();
		let track = upstream.broadcast.create_datagrams(NAME, info).unwrap();
		(upstream, track)
	}
}

/// A front, with the token its broadcast's holders keep.
struct Rig {
	front: Front,
	held: kio::Producer<()>,
}

impl Rig {
	fn new(source: Option<&Upstream>) -> Self {
		let front = Front::default();
		front.serve(source.map(|upstream| upstream.source.clone()), false);
		Self {
			front,
			held: kio::Producer::default(),
		}
	}

	fn try_join(&self) -> Result<Consumer> {
		(self.front).join(NAME, stats::Scope::default(), 0, true, self.held.consume())
	}

	fn join(&self) -> Consumer {
		self.try_join().unwrap()
	}

	fn observe(&self) -> Option<Consumer> {
		self.front
			.observe(NAME, stats::Scope::default(), self.held.consume(), false)
	}

	fn serve(&self, upstream: &Upstream) {
		self.front.serve(Some(upstream.source.clone()), false);
	}

	fn park(&self) {
		self.front.serve(None, false);
	}

	/// The names the front keeps anything for.
	fn names(&self) -> usize {
		self.front.0.lock().tracks.len()
	}
}

fn write(track: &mut Producer, key: u64) {
	track.write(Datagram::new(Timestamp::unscaled(key), "x")).unwrap();
}

fn recv(consumer: &mut Consumer) -> Poll<Result<Option<u64>>> {
	(consumer.poll_recv(&kio::Waiter::noop()))
		.map(|next| next.map(|next| next.map(|datagram| datagram.timestamp.value())))
}

#[track_caller]
fn expect(consumer: &mut Consumer, key: u64) {
	match recv(consumer) {
		Poll::Ready(Ok(Some(got))) => assert_eq!(got, key),
		other => panic!("expected {key}, got {other:?}"),
	}
}

#[track_caller]
fn failed(consumer: &mut Consumer) -> Error {
	match recv(consumer) {
		Poll::Ready(Err(err)) => err,
		other => panic!("expected an error, got {other:?}"),
	}
}

fn stream(err: &Error) -> Option<&StreamError> {
	match err {
		Error::Stream(err) => Some(err),
		_ => None,
	}
}

#[kio::test]
async fn a_reader_follows_each_replacement() {
	let (a, mut from_a) = Upstream::serving(Info::default());
	let (b, mut from_b) = Upstream::serving(Info::default());
	let (c, mut from_c) = Upstream::serving(Info::default());
	let rig = Rig::new(Some(&a));
	let mut reader = rig.join();
	let mut idle = rig.join();
	write(&mut from_a, 1);
	expect(&mut reader, 1);
	write(&mut from_a, 2);

	// The old source loses its last reader at once, though neither was polled.
	rig.serve(&b);
	assert_eq!((from_a.priority(), from_b.priority()), (None, Some(0)));
	write(&mut from_b, 30);
	write(&mut from_a, 3);
	write(&mut from_b, 20);
	expect(&mut reader, 30);
	expect(&mut reader, 20);
	assert!(recv(&mut reader).is_pending());

	rig.serve(&c);
	assert_eq!((from_b.priority(), from_c.priority()), (None, Some(0)));
	write(&mut from_c, 40);
	expect(&mut reader, 40);
	expect(&mut idle, 40);
	assert!(recv(&mut idle).is_pending());

	drop((reader, idle));
	assert_eq!(from_c.priority(), None);
	assert_eq!(rig.names(), 0);
}

/// A parked read wakes as another source takes over, and with its first datagram.
#[kio::test]
async fn a_parked_read_continues_on_the_replacement() {
	let (a, _from_a) = Upstream::serving(Info::default());
	let (b, mut from_b) = Upstream::serving(Info::default());
	let rig = Rig::new(Some(&a));
	let mut reader = rig.join();
	let read = kio::clock::sim::spawn(async move { reader.recv().await });
	kio::clock::sleep(std::time::Duration::from_millis(1)).await;
	rig.park();
	kio::clock::sleep(std::time::Duration::from_millis(1)).await;
	rig.serve(&b);
	write(&mut from_b, 7);
	let datagram = read.await.unwrap().unwrap().unwrap();
	assert_eq!(datagram.timestamp.value(), 7);
}

/// One request reaches the replacement whatever number of readers wait, at their highest
/// priority, and each reads from its first datagram.
#[kio::test]
async fn a_replacement_still_answering_is_asked_once() {
	let (a, mut from_a) = Upstream::serving(Info::default());
	let b = Upstream::new();
	let mut requests = b.broadcast.requests().datagrams();
	let mut poll = || match requests.poll_requested(&kio::Waiter::noop()) {
		Poll::Ready(Ok(request)) => Some(request),
		_ => None,
	};
	let rig = Rig::new(Some(&a));
	let mut low = rig.join();
	let mut high = rig.join();
	high.set_priority(9);
	write(&mut from_a, 1);
	expect(&mut low, 1);

	rig.serve(&b);
	assert_eq!(from_a.priority(), None);
	let request = poll().expect("asked for");
	assert_eq!(request.priority(), Some(9));
	assert!(poll().is_none(), "asked twice");
	assert!(recv(&mut low).is_pending());
	low.set_priority(12);
	assert_eq!(request.priority(), Some(12));
	drop(low);
	let mut late = rig.join();
	assert_eq!(request.priority(), Some(9));

	let mut from_b = request.accept(Info::default());
	write(&mut from_b, 5);
	expect(&mut high, 5);
	expect(&mut late, 5);

	// With everyone gone, a request still waiting is withdrawn.
	let c = Upstream::new();
	let mut requests = c.broadcast.requests().datagrams();
	rig.serve(&c);
	drop((high, late));
	if let Poll::Ready(Ok(request)) = requests.poll_requested(&kio::Waiter::noop()) {
		assert!(request.poll_unused(&kio::Waiter::noop()).is_ready());
	}
	assert_eq!(rig.names(), 0);
}

#[kio::test]
async fn readers_wait_while_no_route_serves() {
	let rig = Rig::new(None);
	let mut early = rig.join();
	assert!(recv(&mut early).is_pending());
	assert!(early.poll_info(&kio::Waiter::noop()).is_pending());
	let info = Info::default().with_priority(3);
	let (a, mut from_a) = Upstream::serving(info);
	rig.serve(&a);
	write(&mut from_a, 1);
	expect(&mut early, 1);

	rig.park();
	assert_eq!(from_a.priority(), None);
	assert!(recv(&mut early).is_pending());
	let mut late = rig.join();
	assert!(matches!(late.poll_info(&kio::Waiter::noop()), Poll::Ready(Ok(got)) if got == info));
	let (b, mut from_b) = Upstream::serving(info);
	rig.serve(&b);
	write(&mut from_b, 2);
	expect(&mut early, 2);
	expect(&mut late, 2);

	rig.park();
	rig.front.conclude(Error::Stream(StreamError::Unroutable));
	for reader in [&mut early, &mut late] {
		assert_eq!(stream(&failed(reader)), Some(&StreamError::Unroutable));
	}
	assert_eq!(rig.names(), 0);
	assert!(matches!(rig.try_join(), Err(Error::Stream(StreamError::Unroutable))));
}

/// While another thread is still asking the source, both reads wait for its answer rather than
/// spin on it.
#[kio::test]
async fn a_reader_waits_while_its_source_is_asked() {
	let rig = Rig::new(None);
	let mut reader = rig.join();
	{
		let table = rig.front.0.lock();
		let mut state = table.slots().next().unwrap().1.lock();
		state.turn += 1;
		state.upstream = super::Upstream::Asking;
	}
	assert!(recv(&mut reader).is_pending());
	assert!(reader.poll_info(&kio::Waiter::noop()).is_pending());
	let asking = kio::clock::sim::spawn(async move { reader.info().await });
	kio::clock::sleep(std::time::Duration::from_millis(1)).await;

	let info = Info::default().with_priority(3);
	let (a, _from_a) = Upstream::serving(info);
	rig.serve(&a);
	assert_eq!(asking.await.unwrap().unwrap(), info);
}

/// A track finished as its broadcast closes ends cleanly once nothing takes over, whether its
/// readers saw the end before the front did or after.
#[kio::test]
async fn a_finish_as_the_route_leaves_ends_cleanly() {
	for seen in [true, false] {
		let (a, from_a) = Upstream::serving(Info::default());
		let rig = Rig::new(Some(&a));
		let mut reader = rig.join();
		assert!(recv(&mut reader).is_pending());
		rig.front.selected(false, true);
		from_a.finish();
		a.broadcast.close();
		if seen {
			assert!(recv(&mut reader).is_pending());
			rig.front.selected(false, true);
		}
		rig.front.conclude(Error::Stream(StreamError::Unroutable));
		assert!(matches!(recv(&mut reader), Poll::Ready(Ok(None))));
	}
}

#[kio::test]
async fn a_waiting_observer_follows_a_nested_front() {
	let (a, _track) = Upstream::serving(Info::default());
	let outer = Rig::new(Some(&a));
	let mut observer = outer.observe().unwrap();
	let inner = Rig::new(None);
	let chained = Upstream::new();
	chained.broadcast.route_datagrams(inner.front.clone());
	outer.serve(&chained);
	assert!(outer.front.source().unwrap().datagrams_live("other").is_none());
	assert!(recv(&mut observer).is_pending());
	let b = Upstream::new();
	inner.serve(&b);
	assert!(recv(&mut observer).is_pending());
	let mut track = b.broadcast.create_datagrams(NAME, Info::default()).unwrap();
	assert!(recv(&mut observer).is_pending());
	assert_eq!(track.priority(), None);
	write(&mut track, 2);
	expect(&mut observer, 2);
	drop(observer);
	assert_eq!(inner.names(), 0);
}

/// Concluding a front leaves its readers on the last source, to its end.
#[kio::test]
async fn a_concluded_front_is_read_to_the_end() {
	let (a, mut from_a) = Upstream::serving(Info::default());
	let rig = Rig::new(Some(&a));
	let mut reader = rig.join();
	rig.front.conclude(Error::Stream(StreamError::Unroutable));
	a.broadcast.close();
	write(&mut from_a, 1);
	from_a.finish();
	expect(&mut reader, 1);
	assert!(matches!(recv(&mut reader), Poll::Ready(Ok(None))));

	let (b, from_b) = Upstream::serving(Info::default());
	let rig = Rig::new(Some(&b));
	let mut reader = rig.join();
	rig.front.conclude(Error::Stream(StreamError::Unroutable));
	from_b.abort(Error::Stream(StreamError::GoingAway));
	assert_eq!(stream(&failed(&mut reader)), Some(&StreamError::GoingAway));
}

/// Every property must match, whether the replacement answers before or after it takes over,
/// and a mismatch ends every reader and leaves the replacement at once.
#[kio::test]
async fn a_replacement_must_be_the_same_track() {
	let info = Info::default().with_timescale(Timescale::MILLI);
	for other in [info.with_priority(1), Info::default()] {
		for answered in [true, false] {
			let (a, _from_a) = Upstream::serving(info);
			let rig = Rig::new(Some(&a));
			let mut reader = rig.join();
			let mut idle = rig.join();
			let b = Upstream::new();
			let mut requests = b.broadcast.requests().datagrams();
			let from_b = match answered {
				true => {
					let from_b = b.broadcast.create_datagrams(NAME, other).unwrap();
					rig.serve(&b);
					from_b
				}
				false => {
					rig.serve(&b);
					let Poll::Ready(Ok(request)) = requests.poll_requested(&kio::Waiter::noop()) else {
						panic!("not asked for");
					};
					let from_b = request.accept(other);
					assert_eq!(stream(&failed(&mut idle)), Some(&StreamError::NotSupported));
					from_b
				}
			};
			assert_eq!(from_b.priority(), None);
			assert_eq!(stream(&failed(&mut reader)), Some(&StreamError::NotSupported));
			assert_eq!(stream(&failed(&mut idle)), Some(&StreamError::NotSupported));
			assert_eq!(rig.names(), 0);
			// A lookup after it is of a new track.
			let fresh = rig.join();
			assert!(matches!(fresh.poll_info(&kio::Waiter::noop()), Poll::Ready(Ok(got)) if got == other));
		}
	}
}

#[kio::test]
async fn priorities_and_positions_survive_a_switch() {
	let (a, mut from_a) = Upstream::serving(Info::default());
	let (b, mut from_b) = Upstream::serving(Info::default());
	let rig = Rig::new(Some(&a));
	let mut first = rig.join();
	first.set_priority(5);
	write(&mut from_a, 1);
	let mut copy = first.clone();
	expect(&mut first, 1);
	expect(&mut copy, 1);
	copy.set_priority(-3);
	assert_eq!((first.priority(), copy.priority()), (5, -3));

	rig.serve(&b);
	assert_eq!(from_b.priority(), Some(5));
	write(&mut from_b, 2);
	let mut behind = first.clone();
	drop(first);
	assert_eq!(from_b.priority(), Some(5));
	behind.set_priority(-9);
	assert_eq!(from_b.priority(), Some(-3));
	expect(&mut copy, 2);
	expect(&mut behind, 2);
	assert!(recv(&mut behind).is_pending());
}

#[kio::test]
async fn an_observer_adds_no_demand() {
	let rig = Rig::new(None);
	assert!(rig.observe().is_none());
	let (a, mut from_a) = Upstream::serving(Info::default());
	rig.serve(&a);
	let mut observer = rig.observe().unwrap();
	assert_eq!(from_a.priority(), None);
	write(&mut from_a, 1);
	expect(&mut observer, 1);

	// A source without the track is asked nothing, and joined as the track appears.
	let b = Upstream::new();
	let mut requests = b.broadcast.requests().datagrams();
	rig.serve(&b);
	assert!(recv(&mut observer).is_pending());
	assert!(requests.poll_requested(&kio::Waiter::noop()).is_pending());
	let mut from_b = b.broadcast.create_datagrams(NAME, Info::default()).unwrap();
	assert!(recv(&mut observer).is_pending());
	assert_eq!(from_b.priority(), None);
	write(&mut from_b, 2);
	expect(&mut observer, 2);

	// Its priority makes it a reader, which asks for the track.
	let c = Upstream::new();
	let mut requests = c.broadcast.requests().datagrams();
	rig.serve(&c);
	observer.set_priority(4);
	let Poll::Ready(Ok(request)) = requests.poll_requested(&kio::Waiter::noop()) else {
		panic!("not asked for");
	};
	assert_eq!(request.priority(), Some(4));
	drop(observer);

	// One already being read is observed with it, even between routes.
	let reader = rig.join();
	rig.park();
	let observer = rig.observe().unwrap();
	assert!(observer.is_clone(&reader));
}

/// Interleave a promotion between starting a passive lookup and reporting its miss.
#[kio::test]
async fn a_promotion_during_a_passive_lookup_requests_the_track() {
	let source = Upstream::new();
	let mut requests = source.broadcast.requests().datagrams();
	let rig = Rig::new(Some(&source));
	let mut state = State::new(stats::Scope::default(), None, Some(rig.held.consume()), None);
	state.upstream = super::Upstream::Asking;
	let turn = state.turn;
	let reader = rig.front.register(&mut rig.front.0.lock(), NAME.into(), state);
	let lookup = reader.0.clone();
	let mut observer = Consumer::routed(reader);
	observer.set_priority(4);
	lookup.absent(turn);

	let waiter = kio::Waiter::noop();
	let Poll::Ready(Ok(request)) = requests.poll_requested(&waiter) else {
		panic!("the promotion lost its demand");
	};
	assert_eq!(request.priority(), Some(4));
	assert!(requests.poll_requested(&waiter).is_pending());
	let mut track = request.accept(Info::default());
	write(&mut track, 1);
	expect(&mut observer, 1);
	drop(observer);
	assert_eq!(track.priority(), None);
}

/// A hold taken before a switch still stands in for a reader arriving after it.
#[kio::test]
async fn a_hold_is_adopted_across_a_switch() {
	let (a, _from_a) = Upstream::serving(Info::default());
	let (b, mut from_b) = Upstream::serving(Info::default());
	let rig = Rig::new(Some(&a));
	let asked = rig.join();
	let held = asked.observe();
	assert!(held.is_clone(&asked));
	drop(asked);
	rig.serve(&b);
	write(&mut from_b, 1);
	let fresh = rig.join();
	assert!(held.is_clone(&fresh));
	let mut adopted = held.clone();
	adopted.set_priority(2);
	assert_eq!(from_b.priority(), Some(2));
	expect(&mut adopted, 1);

	let (other, _track) = Upstream::serving(Info::default());
	assert!(!held.is_clone(&Rig::new(Some(&other)).join()));
	assert!(!held.is_clone(&other.broadcast.consume().datagrams(NAME).unwrap()));
}

/// What a track's end means, by the source it came from.
#[kio::test]
async fn an_end_is_judged_by_its_source() {
	#[derive(Debug, PartialEq)]
	enum After {
		Ended,
		Waits,
		Again,
	}
	let gone = || Error::Stream(StreamError::GoingAway);
	let lost = || Error::Stream(StreamError::Unroutable);
	let reset = || Error::Stream(StreamError::Internal);
	let absent = || Error::Stream(StreamError::NotFound);
	let refused = || Error::Stream(StreamError::Unauthorized);
	let session = || Error::Session(crate::SessionError::Cancel);
	let remote = (false, true, false);
	let (local, minted, claim) = ((true, true, false), (false, false, false), (false, false, true));
	for ((is_local, carried, is_claim), closing, end, after) in [
		(remote, false, Ok(()), After::Ended),
		(remote, true, Ok(()), After::Waits),
		(local, true, Ok(()), After::Waits),
		(remote, false, Err(lost()), After::Waits),
		(claim, false, Err(lost()), After::Waits),
		(local, false, Err(lost()), After::Ended),
		(local, true, Err(lost()), After::Waits),
		(minted, false, Err(lost()), After::Ended),
		(remote, false, Err(gone()), After::Waits),
		(minted, false, Err(session()), After::Waits),
		(remote, false, Err(reset()), After::Again),
		(minted, false, Err(reset()), After::Ended),
		(claim, false, Err(reset()), After::Ended),
		(local, false, Err(Error::Dropped), After::Ended),
		(remote, false, Err(absent()), After::Ended),
		(remote, true, Err(absent()), After::Waits),
		(remote, true, Err(refused()), After::Ended),
		(remote, false, Err(refused()), After::Ended),
	] {
		let case = format!("{:?}", (is_local, carried, is_claim, closing, &end));
		let mut a = Upstream::new();
		a.source.local = is_local;
		a.source.carried = carried;
		a.source.claim = is_claim;
		let mut requests = a.broadcast.requests().datagrams();
		let mut poll = || match requests.poll_requested(&kio::Waiter::noop()) {
			Poll::Ready(Ok(request)) => Some(request),
			_ => None,
		};
		let rig = Rig::new(Some(&a));
		let mut reader = rig.join();
		let track = poll().unwrap().accept(Info::default());
		assert!(recv(&mut reader).is_pending());
		if closing {
			a.broadcast.close();
		}
		let expected = end.clone();
		match end {
			Ok(()) => track.finish(),
			Err(err) => track.abort(err),
		}
		let got = match recv(&mut reader) {
			Poll::Pending => match poll() {
				Some(again) => {
					// Only once for each source.
					again.accept(Info::default()).abort(reset());
					assert!(matches!(recv(&mut reader), Poll::Ready(Err(_))), "{case}");
					After::Again
				}
				None => After::Waits,
			},
			Poll::Ready(end) => {
				let end = end.map(|next| assert_eq!(next, None, "{case}"));
				assert_eq!(format!("{end:?}"), format!("{expected:?}"), "{case}");
				After::Ended
			}
		};
		assert_eq!(got, after, "{case}");
		if after == After::Waits {
			let (b, mut from_b) = Upstream::serving(Info::default());
			rig.serve(&b);
			write(&mut from_b, 1);
			expect(&mut reader, 1);
		}
	}
}

/// A publisher dropping its track resets the stream and has nothing to serve the retry, so the
/// reset is how the track ended.
#[kio::test]
async fn a_retry_finding_nothing_reports_the_failure() {
	let a = Upstream::new();
	let requests = a.broadcast.requests();
	let mut datagrams = requests.datagrams();
	let rig = Rig::new(Some(&a));
	let mut reader = rig.join();
	let mut poll = || match datagrams.poll_requested(&kio::Waiter::noop()) {
		Poll::Ready(Ok(request)) => request,
		_ => panic!("not asked for"),
	};
	let track = poll().accept(Info::default());
	assert!(recv(&mut reader).is_pending());
	track.abort(Error::Stream(StreamError::Internal));
	assert!(recv(&mut reader).is_pending());
	poll().reject(Error::Stream(StreamError::NotFound));
	assert_eq!(stream(&failed(&mut reader)), Some(&StreamError::Internal));
}

/// A route that lost the track is asked again as the table moves, though the move came first.
/// A claim that lost the path is not, for a track no source ever accepted.
#[kio::test]
async fn a_lost_track_is_asked_again_on_news() {
	let lost = || Error::Stream(StreamError::Unroutable);
	for (claim_lost, delivered) in [(false, false), (false, true), (true, true), (true, false)] {
		let mut a = Upstream::new();
		a.source.claim = true;
		let mut requests = a.broadcast.requests().datagrams();
		let mut poll = || match requests.poll_requested(&kio::Waiter::noop()) {
			Poll::Ready(Ok(request)) => Some(request),
			_ => None,
		};
		let rig = Rig::new(Some(&a));
		let mut reader = rig.join();
		let mut request = poll().unwrap();
		if delivered {
			let track = request.accept(Info::default());
			assert!(recv(&mut reader).is_pending());
			track.abort(lost());
			assert!(recv(&mut reader).is_pending());
			rig.front.selected(false, true);
			request = poll().expect("asked again");
		}
		request.reject(lost());
		assert!(recv(&mut reader).is_pending());
		assert!(poll().is_none());
		rig.front.selected(claim_lost, true);
		if claim_lost && !delivered {
			assert_eq!(stream(&failed(&mut reader)), Some(&StreamError::Unroutable));
			assert!(poll().is_none());
			continue;
		}
		let request = poll().expect("asked again");
		rig.front.selected(false, true);
		request.reject(lost());
		assert!(recv(&mut reader).is_pending());
		let request = poll().expect("asked for the news that came before the loss");
		request.reject(lost());
		assert!(recv(&mut reader).is_pending());
		assert!(poll().is_none());
		rig.front.conclude(Error::Stream(StreamError::Cancel));
		assert_eq!(stream(&failed(&mut reader)), Some(&StreamError::Unroutable));
	}
}

/// A refusal is judged by whether the source it came from lost the path, not the one before.
#[kio::test]
async fn a_refusal_is_judged_by_the_serving_source() {
	for claim_lost in [true, false] {
		let rig = Rig::new(None);
		let mut reader = rig.join();
		rig.front.selected(!claim_lost, false);
		let mut a = Upstream::new();
		a.source.claim = claim_lost;
		let mut requests = a.broadcast.requests().datagrams();
		rig.front.serve(Some(a.source.clone()), claim_lost);
		let Poll::Ready(Ok(request)) = requests.poll_requested(&kio::Waiter::noop()) else {
			panic!("not asked for");
		};
		request.reject(Error::Stream(StreamError::Unroutable));
		match claim_lost {
			true => assert_eq!(stream(&failed(&mut reader)), Some(&StreamError::Unroutable)),
			false => assert!(recv(&mut reader).is_pending()),
		}
	}
}

#[kio::test]
async fn a_front_without_the_track_refuses_the_lookup() {
	let upstream = Upstream::new();
	let rig = Rig::new(Some(&upstream));
	assert!(matches!(rig.try_join(), Err(Error::Stream(StreamError::NotFound))));
	assert_eq!(rig.names(), 0);
}

/// A reader keeps the front's broadcast held until it drops or its track ends.
#[kio::test]
async fn a_reader_holds_the_front() {
	let (a, from_a) = Upstream::serving(Info::default());
	let rig = Rig::new(Some(&a));
	assert!(!rig.held.wanted());
	let reader = rig.join();
	let mut copy = reader.clone();
	drop(reader);
	rig.park();
	assert!(rig.held.wanted());
	rig.serve(&a);
	from_a.finish();
	assert!(matches!(recv(&mut copy), Poll::Ready(Ok(None))));
	assert!(!rig.held.wanted());
}

#[kio::test]
async fn a_dropped_front_ends_its_readers() {
	let (a, from_a) = Upstream::serving(Info::default());
	let rig = Rig::new(Some(&a));
	let mut reader = rig.join();
	rig.front.abort(Error::Closed);
	assert_eq!(from_a.priority(), None);
	assert!(matches!(failed(&mut reader), Error::Closed));
}

/// Reading takes neither the front's lock nor another hop: every reader shares the source's one
/// buffer, held no longer than without a front.
#[kio::test]
async fn an_unchanged_route_reads_as_directly() {
	let (a, mut from_a) = Upstream::serving(Info::default());
	let rig = Rig::new(Some(&a));
	let mut direct = from_a.consume();
	let mut readers: Vec<_> = (0..64).map(|_| rig.join()).collect();
	assert!(readers.iter_mut().all(|reader| recv(reader).is_pending()));
	let table = rig.front.0.lock();
	for key in 0..32 {
		write(&mut from_a, key);
		expect(&mut direct, key);
		for reader in &mut readers {
			expect(reader, key);
		}
		assert_eq!(from_a.state.read().held.borrow().buffer.len(), 0);
	}
	drop(table);

	write(&mut from_a, 100);
	kio::clock::sleep(super::super::MAX_AGE).await;
	expect(&mut direct, 100);
	expect(&mut readers[0], 100);
	kio::clock::sleep(std::time::Duration::from_millis(1)).await;
	assert!(recv(&mut readers[1]).is_pending());
}

/// A front serving from another origin's front follows both.
#[kio::test]
async fn a_chained_front_follows_either() {
	let (a, mut from_a) = Upstream::serving(Info::default());
	let (b, mut from_b) = Upstream::serving(Info::default());
	let (c, mut from_c) = Upstream::serving(Info::default());
	let inner = Rig::new(Some(&a));
	let chained = Upstream::new();
	chained.broadcast.route_datagrams(inner.front.clone());
	let outer = Rig::new(Some(&chained));
	let mut reader = outer.join();
	reader.set_priority(6);
	write(&mut from_a, 1);
	let mut copy = reader.clone();
	expect(&mut reader, 1);
	expect(&mut copy, 1);

	inner.serve(&b);
	assert_eq!((from_a.priority(), from_b.priority()), (None, Some(6)));
	write(&mut from_b, 2);
	expect(&mut reader, 2);
	{
		let told = from_b.state.read().via.told();
		let node = crate::NodeId::new(7).unwrap();
		let upstream = told.stream();
		upstream.say(vec![node].into());
		let relays = reader.via().read(&kio::Waiter::noop()).unwrap();
		assert_eq!(&relays[..], [node]);
	}

	// Torn down, the inner front only stops serving.
	chained.broadcast.close();
	inner.front.abort(Error::Closed);
	assert!(recv(&mut reader).is_pending());
	assert_eq!(from_b.priority(), None);

	outer.serve(&c);
	assert_eq!((from_b.priority(), from_c.priority()), (None, Some(6)));
	write(&mut from_c, 3);
	expect(&mut reader, 3);
	assert_eq!(inner.names(), 0);
}

/// A subscription is counted once, however often its route changes, and its datagrams once each.
#[kio::test]
async fn a_switch_counts_no_reader_twice() {
	let registry = stats::Registry::new(stats::Config::new().with_tracks(true));
	let session = registry
		.tier(stats::Tier::default())
		.session(stats::SessionInfo::new(crate::Path::from_static("root")));
	let path = crate::Path::from_static("room");
	let scope = session.egress(path.clone()).track(NAME);
	let egress = || session.track(&path, NAME).map(|entry| entry.egress);
	let (a, mut from_a) = Upstream::serving(Info::default());
	let (b, mut from_b) = Upstream::serving(Info::default());
	let rig = Rig::new(Some(&a));
	let lookup = |counted| (rig.front.join(NAME, scope.clone(), 0, counted, rig.held.consume())).unwrap();
	let mut reader = lookup(true);
	let mut held = lookup(false);
	write(&mut from_a, 1);
	expect(&mut reader, 1);
	assert_eq!(egress().map(|got| (got.subscriptions, got.datagrams)), Some((1, 1)));
	rig.serve(&b);
	assert_eq!(egress().unwrap().subscriptions, 1);
	let billed = held.delegate();
	held.set_priority(3);
	let copy = held.clone();
	rig.serve(&a);
	assert_eq!(egress().unwrap().subscriptions, 3);
	write(&mut from_a, 2);
	expect(&mut reader, 2);
	expect(&mut held, 2);
	// Left to the writer of the wire that took it over.
	assert_eq!(egress().unwrap().datagrams, 2);
	billed.meter().datagram(1);
	assert_eq!(egress().unwrap().datagrams, 3);
	drop((copy, held));
	assert_eq!(egress().unwrap().subscriptions, 1);
	drop(reader);
	assert_eq!(egress().map_or(0, |got| got.subscriptions), 0);
	write(&mut from_b, 3);
}

/// Seeded sequences of everything a front, a source, and a reader may do, against the plain
/// statement of what readers see: whatever is written to the serving source from when they join
/// it, in order, and nothing else.
#[kio::test]
async fn any_sequence_keeps_one_subscription() {
	for seed in 1..=400 {
		Sequence::new(seed).run(120).await;
	}
}

struct Read {
	consumer: Consumer,
	/// `None` for an observer.
	priority: Option<i8>,
	/// Written since it joined the serving source, and yet to be read.
	owed: Vec<u64>,
}

/// A source's track as the test publishes it.
enum Published {
	Asked(crate::datagram::Request),
	Live(Producer),
	Nothing,
}

struct Sequence {
	seed: u64,
	rig: Rig,
	readers: Vec<Read>,
	serving: Option<(Upstream, broadcast::DatagramRequests, Published)>,
	/// Every track no longer served, each of which must have been let go.
	retired: Vec<Producer>,
	key: u64,
	concluded: bool,
	log: Vec<String>,
}

impl Sequence {
	fn new(seed: u64) -> Self {
		Self {
			seed: seed.wrapping_mul(0x9e37_79b9_7f4a_7c15),
			rig: Rig::new(None),
			readers: Vec::new(),
			serving: None,
			retired: Vec::new(),
			key: 0,
			concluded: false,
			log: vec![format!("seed {seed}")],
		}
	}

	fn random(&mut self, below: u64) -> u64 {
		self.seed ^= self.seed << 13;
		self.seed ^= self.seed >> 7;
		self.seed ^= self.seed << 17;
		self.seed % below
	}

	fn pick(&mut self) -> Option<usize> {
		match self.readers.len() {
			0 => None,
			len => Some(self.random(len as u64) as usize),
		}
	}

	async fn run(mut self, steps: usize) {
		for _ in 0..steps {
			self.step();
			self.check();
			// Each step has its own share of the simulator's budgets, far within a datagram's age.
			kio::clock::sleep(std::time::Duration::from_nanos(1)).await;
		}
		self.readers.clear();
		self.check();
		assert_eq!(self.rig.names(), 0, "{:?}", self.log);
		assert!(!self.rig.held.wanted(), "{:?}", self.log);
	}

	fn retire(&mut self) {
		if let Some((_, _, Published::Live(track))) = self.serving.take() {
			self.retired.push(track);
		}
		self.readers.iter_mut().for_each(|read| read.owed.clear());
	}

	fn step(&mut self) {
		let op = self.random(16);
		self.log.push(format!("{op}"));
		match op {
			0 | 1 if !self.concluded => {
				let upstream = Upstream::new();
				let requests = upstream.broadcast.requests().datagrams();
				let published = match self.random(2) {
					0 => Published::Nothing,
					_ => Published::Live(upstream.broadcast.create_datagrams(NAME, Info::default()).unwrap()),
				};
				self.rig.serve(&upstream);
				self.retire();
				self.serving = Some((upstream, requests, published));
			}
			2 if !self.concluded => {
				self.rig.park();
				self.retire();
			}
			3 => {
				self.drain(None);
				self.rig.front.selected(false, true);
			}
			4 if self.random(8) == 0 => {
				self.rig.front.conclude(Error::Stream(StreamError::Unroutable));
				self.concluded = true;
				self.drain(Some(Err(StreamError::Unroutable)));
			}
			5 | 6 => match self.rig.try_join() {
				Ok(consumer) => self.readers.push(Read {
					consumer,
					priority: Some(0),
					owed: Vec::new(),
				}),
				Err(_) => assert!(self.concluded, "{:?}", self.log),
			},
			7 => {
				if let Some(consumer) = self.rig.observe() {
					self.readers.push(Read {
						consumer,
						priority: None,
						owed: Vec::new(),
					});
				}
			}
			8 => {
				if let Some(index) = self.pick() {
					let read = &self.readers[index];
					let copy = Read {
						consumer: read.consumer.clone(),
						priority: read.priority,
						owed: read.owed.clone(),
					};
					self.readers.push(copy);
				}
			}
			9 => {
				let priority = self.random(20) as i8 - 10;
				if let Some(index) = self.pick() {
					self.readers[index].consumer.set_priority(priority);
					self.readers[index].priority = Some(priority);
				}
			}
			10 => {
				if let Some(index) = self.pick() {
					self.readers.swap_remove(index);
				}
			}
			11..=13 => {
				if let Some((_, _, Published::Live(track))) = &mut self.serving {
					self.key += 1;
					write(track, self.key);
					for read in &mut self.readers {
						read.owed.push(self.key);
					}
				}
				for track in &mut self.retired {
					// One accepted once nobody wanted it is over already.
					let _ = track.write(Datagram::new(Timestamp::unscaled(1_000_000), "stale"));
				}
			}
			14 => {
				if let Some((_, _, published)) = &mut self.serving
					&& let Published::Asked(_) = published
				{
					let Published::Asked(request) = std::mem::replace(published, Published::Nothing) else {
						unreachable!()
					};
					*published = Published::Live(request.accept(Info::default()));
				}
			}
			15 => {
				let end = match self.random(4) {
					0 => Ok(()),
					1 => Err(StreamError::Internal),
					2 => Err(StreamError::Unauthorized),
					_ => Err(StreamError::Unroutable),
				};
				let lost = end == Err(StreamError::Unroutable);
				// An abort drops what is unread, which a finish still delivers.
				if end.is_err() {
					self.drain(None);
				}
				if let Some((_, _, published)) = &mut self.serving {
					match std::mem::replace(published, Published::Nothing) {
						Published::Live(track) => {
							match end.clone() {
								Ok(()) => track.finish(),
								Err(err) => track.abort(Error::Stream(err)),
							}
							self.drain(Some(end));
						}
						asked => *published = asked,
					}
				}
				// The news that brings back whoever the source lost.
				if lost {
					self.rig.front.selected(false, true);
				}
			}
			_ => {}
		}
		// Usually read, and otherwise left behind for a later step.
		if self.random(4) != 0 {
			self.drain(None);
		}
	}

	/// Read everything owed, forgetting the readers that ended, which only `terminal` may do.
	fn drain(&mut self, terminal: Option<std::result::Result<(), StreamError>>) {
		let log = &self.log;
		self.readers.retain_mut(|read| {
			loop {
				match recv(&mut read.consumer) {
					Poll::Pending => {
						assert_eq!(read.owed, [0; 0], "{log:?}");
						return true;
					}
					Poll::Ready(Ok(Some(key))) => assert_eq!(read.owed.remove(0), key, "{log:?}"),
					Poll::Ready(end) => {
						let end = end
							.map(drop)
							.map_err(|err| stream(&err).cloned().expect("a stream error"));
						assert_eq!(Some(end), terminal, "{log:?}");
						assert_eq!(read.owed, [0; 0], "{log:?}");
						return false;
					}
				}
			}
		});
	}

	fn check(&mut self) {
		let log = &self.log;
		for track in &self.retired {
			assert!(track.poll_unused(&kio::Waiter::noop()).is_ready(), "{log:?}");
		}
		let Some((_, requests, published)) = &mut self.serving else {
			return;
		};
		while let Poll::Ready(Ok(request)) = requests.poll_requested(&kio::Waiter::noop()) {
			if request.poll_unused(&kio::Waiter::noop()).is_ready() {
				continue;
			}
			// The one before it was withdrawn by its last reader.
			if let Published::Asked(asked) = published {
				assert!(asked.poll_unused(&kio::Waiter::noop()).is_ready(), "{log:?}");
			}
			assert!(!matches!(published, Published::Live(_)), "asked twice: {log:?}");
			*published = Published::Asked(request);
		}
		// Withdrawn by its last reader, so the next one asks afresh.
		if let Published::Asked(asked) = published
			&& asked.poll_unused(&kio::Waiter::noop()).is_ready()
		{
			*published = Published::Nothing;
		}
		let wanted = self.readers.iter().filter_map(|read| read.priority).max();
		match published {
			Published::Live(track) => assert_eq!(track.priority(), wanted, "{log:?}"),
			Published::Asked(request) => assert_eq!(request.priority(), wanted, "{log:?}"),
			Published::Nothing => {}
		}
	}
}
