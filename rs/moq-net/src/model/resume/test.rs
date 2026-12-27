use crate::frame::Frame;
use std::time::Duration;

use futures_util::FutureExt;

use super::*;
use crate::{SessionError, Timestamp, broadcast};

#[cfg(feature = "async")]
mod reader_model;
#[cfg(feature = "async")]
mod release_model;
#[cfg(feature = "async")]
mod roamed;
#[cfg(feature = "async")]
mod stale_model;

#[test]
fn retrying_a_read_yields_and_reopens_the_parked_read() {
	let wake = Arc::new(Wake::default());
	let task = kio::Waiter::new(wake.clone().into());
	let mut idle = None;
	let mut gate = Idle::start(&mut idle, &task);
	// Repeated arrivals invalidate successive passes. A finite stream also terminates
	// on a reader that incorrectly retries every pass inline.
	let mut arrivals = 0..100;
	let result =
		gate.with_waiter(|waiter| subscriber::retry(waiter, || arrivals.next().is_none().then_some(Poll::Ready(()))));
	gate.finish(&mut idle, (), result.is_pending());
	assert!(result.is_pending());
	assert!(wake.0.load(std::sync::atomic::Ordering::Relaxed));
	assert!(!Idle::parked(&idle, (), &task));
}

#[test]
fn pending_history_above_known_groups_does_not_budget_old_verdicts() {
	let history = track::Range {
		start: track::Start::Time(6700),
		..Default::default()
	};
	let live = track::Range {
		start: track::Start::Live {
			min: None,
			max: Some(Duration::from_secs(1)),
		},
		..Default::default()
	};
	let ranges = BTreeMap::from([(0, history), (1, live)]);
	let resolved = BTreeMap::from([(
		1,
		Resolved {
			start: 0,
			end: None,
			floored: true,
		},
	)]);

	let selected = reader::gap_ranges(&ranges, &resolved);
	assert_eq!(selected.keys().copied().collect::<Vec<_>>(), [1]);

	let layers = reader::gap_history_layers(&ranges, &resolved, vec![6000], Some(6000));
	assert_eq!(layers.len(), 1);
	assert_eq!(
		layers[0].1.runs(0).collect::<Vec<_>>(),
		std::iter::once(6000..=u64::MAX).collect::<Vec<_>>()
	);

	let layers = reader::gap_history_layers(&ranges, &resolved, vec![6000, 8000], Some(8000));
	assert_eq!(
		layers[0].1.runs(0).collect::<Vec<_>>(),
		std::iter::once(6000..=u64::MAX).collect::<Vec<_>>()
	);

	let layers = reader::gap_history_layers(&ranges, &resolved, vec![8000], Some(8000));
	assert_eq!(
		layers[0].1.runs(0).collect::<Vec<_>>(),
		std::iter::once(0..=u64::MAX).collect::<Vec<_>>()
	);
}

/// A route's copy of the track.
fn copy() -> track::Producer {
	track::Producer::new(
		Arc::new(broadcast::Info::default()),
		"video",
		crate::track::Info::timed(),
	)
}

/// A route's copy received from a remote publisher, whose groups may land out of order.
fn received_copy() -> track::Producer {
	let copy = copy();
	copy.received();
	copy
}

/// The logical track `routes` serves.
fn logical(routes: &Producer) -> track::RouteProducer {
	track::RouteRequest::new(Arc::new(broadcast::Info::default()), "video", routes.consume())
		.accept(crate::track::Info::timed())
}

fn subscribe(logical: &track::RouteProducer, max_delay: Duration) -> track::Subscriber {
	subscribe_to(logical.consume(), max_delay)
}

fn subscribe_to(consumer: track::Consumer, max_delay: Duration) -> track::Subscriber {
	let subscription = Subscription::default().with_max(max_delay);
	consumer.subscribe(subscription).now_or_never().unwrap().unwrap()
}

/// Read as a wire publisher does, whose budget still sheds a group its reader fell behind on
/// whatever it holds.
fn session() -> Subscription {
	Subscription {
		session: true,
		..Default::default()
	}
}

fn subscribe_session(logical: &track::RouteProducer, max_delay: Duration) -> track::Subscriber {
	let subscription = session().with_max(max_delay);
	logical
		.consume()
		.subscribe(subscription)
		.now_or_never()
		.unwrap()
		.unwrap()
}

/// A reader of every group from the oldest, as history: none goes stale.
fn history(logical: &track::RouteProducer) -> track::Subscriber {
	let all = Subscription::default().with_ranges([track::Range::ALL]);
	logical.consume().subscribe(all).now_or_never().unwrap().unwrap()
}

fn recv(sub: &mut track::Subscriber) -> group::Consumer {
	let Poll::Ready(group) = sub.poll_recv_group(&kio::Waiter::noop()) else {
		panic!("a group")
	};
	group.unwrap().expect("track ended")
}

fn read(group: &mut group::Consumer) -> Option<Vec<u8>> {
	let Poll::Ready(frame) = group.poll_read_frame(&kio::Waiter::noop()) else {
		panic!("a frame")
	};
	frame.unwrap().map(|frame| frame.payload.to_vec())
}

fn ts(ms: u64) -> Timestamp {
	Timestamp::from_millis(ms).unwrap()
}

#[test]
#[cfg(feature = "async")]
fn a_tracks_abort_wakes_its_handed_out_group_and_keeps_finished_history() {
	for routed in [false, true] {
		let routes = Producer::new();
		let logical = logical(&routes);
		let source = copy();
		routes.serve(source.consume());
		let mut sub = subscribe_to(if routed { logical.consume() } else { source.consume() }, HOUR);
		let mut history = source.create_empty(group::Info { start: 0 }).unwrap();
		history.write_frame(Frame::new(ts(0), b"history".as_ref())).unwrap();
		history.finish().unwrap();
		let mut finished = recv(&mut sub);
		let mut live = source.create_empty(group::Info { start: 1 }).unwrap();
		live.write_frame(Frame::new(ts(1), b"live".as_ref())).unwrap();
		let mut reading = recv(&mut sub);
		assert_eq!(read(&mut reading), Some(b"live".to_vec()));
		let wake = Arc::new(Wake::default());
		let waiter = kio::Waiter::new(wake.clone().into());
		assert!(reading.poll_read_frame(&waiter).is_pending());
		wake.0.store(false, std::sync::atomic::Ordering::Relaxed);
		source.abort(Error::Stream(StreamError::GroupTooLarge)).unwrap();
		assert!(wake.0.load(std::sync::atomic::Ordering::Relaxed), "routed={routed}");
		let result = reading.poll_read_frame(&waiter);
		assert!(
			matches!(result, Poll::Ready(Err(Error::Stream(StreamError::GroupTooLarge)))),
			"routed={routed}: {result:?}"
		);
		assert_eq!(read(&mut finished), Some(b"history".to_vec()));
		assert_eq!(read(&mut finished), None);
		assert!(matches!(
			sub.poll_finished(&waiter),
			Poll::Ready(Err(Error::Stream(StreamError::GroupTooLarge)))
		));
		let result = sub
			.poll_recv_group(&waiter)
			.map(|result| result.map(|group| group.map(|group| group.start)));
		assert!(
			matches!(result, Poll::Ready(Err(Error::Stream(StreamError::GroupTooLarge)))),
			"routed={routed}: {result:?}"
		);
	}
}

/// A task that has not polled yet. Nothing drives these copies' pools, so no wall
/// deadline wakes a read parked on one: once time passes, a test looks again from a
/// fresh task, since the same task's read answers as it parked until a wake.
fn fresh() -> kio::Waiter {
	kio::Waiter::new(Arc::new(Wake::default()).into())
}

/// A later stream header is not a verdict on the group held from a failed route.
#[kio::test]
async fn a_failed_route_waits_for_a_reordered_group_header() {
	let waiter = kio::Waiter::noop();
	for arrives in [true, false] {
		let routes = Producer::new();
		let logical = logical(&routes);
		let a = copy();
		routes.serve(a.consume());
		let mut sub = subscribe(&logical, Duration::from_secs(1));
		let mut open = a.create_empty(group::Info { start: 0 }).unwrap();
		open.write_frame(Frame::new(ts(0), b"first".as_ref())).unwrap();
		let mut held = recv(&mut sub);
		assert_eq!(read(&mut held), Some(b"first".to_vec()));

		let b = received_copy();
		let dynamic = b.requests();
		let mut newer = b.create_empty(group::Info { start: 1 }).unwrap();
		newer.write_frame(Frame::new(ts(2), b"newer".as_ref())).unwrap();
		newer.finish().unwrap();
		routes.serve(b.consume());
		open.handle()
			.abort(Error::Stream(StreamError::Session(SessionError::Cancel)))
			.unwrap();
		a.abort(Error::Stream(StreamError::Session(SessionError::Cancel)))
			.unwrap();
		assert!(held.poll_read_frame(&waiter).is_pending());
		let Poll::Ready(request) = dynamic.poll_requested_fill_group(&waiter) else {
			panic!("recovery fetch")
		};
		request.unwrap().reject(Error::Stream(StreamError::NotFound));
		assert!(
			held.poll_read_frame(&waiter).is_pending(),
			"the gap is still within grace"
		);

		if arrives {
			let mut late = b.create_empty(group::Info { start: 0 }).unwrap();
			late.write_frame(Frame::new(ts(0), b"first".as_ref())).unwrap();
			late.write_frame(Frame::new(ts(1), b"continued".as_ref())).unwrap();
			late.finish().unwrap();
			assert_eq!(read(&mut held), Some(b"continued".to_vec()));
			assert_eq!(read(&mut held), None);
		} else {
			kio::clock::sleep(Duration::from_secs(1)).await;
			assert!(matches!(
				held.poll_read_frame(&fresh()),
				Poll::Ready(Err(Error::Stream(StreamError::NotFound)))
			));
		}
	}
}

/// A frame read through a front, still arriving when the pool evicts the serving copy,
/// reads the rest of its bytes from a flight of the group from that frame: the eviction is
/// no route's doing, so no route continues it.
#[test]
#[cfg(feature = "async")]
fn a_routed_frame_evicted_while_arriving_resumes_on_a_flight() {
	let noop = kio::Waiter::noop();
	let routes = Producer::new();
	let logical = logical(&routes);
	let source = copy();
	let requests = source.requests();
	routes.serve(source.consume());
	let mut sub = subscribe(&logical, HOUR);
	let live = source.create_empty(group::Info { start: 5 }).unwrap();
	let handle = live.handle();
	let payload = bytes::Bytes::from(vec![7; 16]);
	let info = crate::frame::Info {
		size: payload.len() as u64,
		timestamp: ts(5),
	};
	let mut arriving = live.create_frame(info).unwrap();
	arriving.write(payload.slice(..2)).unwrap();
	let mut group = recv(&mut sub);
	let Poll::Ready(Ok(Some(mut frame))) = group.poll_next_frame(&noop) else {
		panic!("the arriving frame");
	};
	assert!(matches!(frame.poll_read_chunk(&noop), Poll::Ready(Ok(Some(chunk))) if chunk == payload[..2]));
	// The join first asks the groups below the one it found, which nothing answers here.
	let Poll::Ready(Ok(Some(below))) = requests.poll_requested_fill(&noop) else {
		panic!("the groups below the join are asked");
	};
	assert_eq!(below.start().group..below.end(), 0..5);
	handle.shed_all();

	let res = frame.poll_read_chunk(&noop);
	assert!(
		res.is_pending(),
		"boarding a flight: {:?}",
		res.map(|res| res.map(|_| ()))
	);
	let fill = match requests.poll_requested_fill(&noop) {
		Poll::Ready(fill) => fill.unwrap().expect("a live track"),
		Poll::Pending => panic!("a flight is asked"),
	};
	assert_eq!(fill.start(), Position { group: 5, frame: 0 });
	let flight = fill.accept(5, None).unwrap().expect("a fresh group");
	let mut flying = flight.create_frame(info).unwrap();
	flying.write(payload.clone()).unwrap();
	let mut rest = Vec::new();
	loop {
		match frame.poll_read_chunk(&noop) {
			Poll::Ready(Ok(Some(chunk))) => rest.extend_from_slice(&chunk),
			Poll::Ready(Ok(None)) => break,
			other => panic!("the rest of the frame: {:?}", other.map(|res| res.map(|_| ()))),
		}
	}
	assert_eq!(rest, payload[2..], "past the bytes already read");
	drop(arriving);
}

#[test]
#[cfg(feature = "async")]
fn an_evicted_frame_finishes_from_a_retained_copy_after_conclusion() {
	let routes = Producer::new();
	let logical = logical(&routes);
	let a = copy();
	routes.serve(a.consume());
	let mut sub = subscribe(&logical, HOUR);
	write(&a, 0);
	let _lease = recv(&mut sub);
	let b = copy();
	routes.serve(b.consume());
	let live = b.create_empty(group::Info { start: 1 }).unwrap();
	let handle = live.handle();
	let mut arriving = live
		.create_frame(crate::frame::Info {
			size: 4,
			timestamp: ts(1),
		})
		.unwrap();
	arriving.write(bytes::Bytes::from_static(b"ab")).unwrap();
	let mut group = recv(&mut sub);
	let waiter = kio::Waiter::noop();
	let Poll::Ready(Ok(Some(mut frame))) = group.poll_next_frame(&waiter) else {
		panic!("a frame")
	};
	assert!(matches!(frame.poll_read_chunk(&waiter), Poll::Ready(Ok(Some(chunk))) if chunk == b"ab"[..]));
	let mut late = a.create_empty(group::Info { start: 1 }).unwrap();
	late.write_frame(Frame::new(ts(1), b"abcd".as_ref())).unwrap();
	late.finish().unwrap();
	routes.conclude();
	handle.shed_all();
	assert!(matches!(frame.poll_read_chunk(&waiter), Poll::Ready(Ok(Some(chunk))) if chunk == b"cd"[..]));
}

/// A front that ends cleanly on the evicted copy, or concludes on it, replaces nothing, so
/// the frame still reads the rest from its flight, whether the front ended before the
/// eviction or while the flight was pending. A front that fails the track ends the frame.
#[test]
#[cfg(feature = "async")]
fn a_routed_frame_keeps_its_flight_once_the_front_ends_cleanly() {
	let noop = kio::Waiter::noop();
	// `None` concludes the front; `Some` ends the track with that result.
	for ending in [None, Some(Ok(())), Some(Err(Error::Stream(StreamError::Unauthorized)))] {
		for boarded in [false, true] {
			let case = format!("ending={ending:?} boarded={boarded}");
			let routes = Producer::new();
			let logical = logical(&routes);
			let source = copy();
			let requests = source.requests();
			routes.serve(source.consume());
			let mut sub = subscribe(&logical, HOUR);
			let live = source.create_empty(group::Info { start: 0 }).unwrap();
			let handle = live.handle();
			let payload = bytes::Bytes::from(vec![7; 16]);
			let info = crate::frame::Info {
				size: payload.len() as u64,
				timestamp: ts(0),
			};
			let mut arriving = live.create_frame(info).unwrap();
			arriving.write(payload.slice(..2)).unwrap();
			let mut group = recv(&mut sub);
			let Poll::Ready(Ok(Some(mut frame))) = group.poll_next_frame(&noop) else {
				panic!("{case}: the arriving frame");
			};
			assert!(matches!(frame.poll_read_chunk(&noop), Poll::Ready(Ok(Some(chunk))) if chunk == payload[..2]));
			let end = || match &ending {
				None => routes.conclude(),
				Some(result) => routes.end(result.clone()),
			};
			if !boarded {
				end();
			}
			handle.shed_all();
			if boarded {
				let res = frame.poll_read_chunk(&noop);
				assert!(
					res.is_pending(),
					"{case}: boarding a flight: {:?}",
					res.map(|res| res.map(|_| ()))
				);
				end();
			}
			if let Some(Err(_)) = &ending {
				let res = frame.poll_read_chunk(&noop).map(|res| res.map(|_| ()));
				assert!(
					matches!(res, Poll::Ready(Err(Error::Stream(StreamError::Unauthorized)))),
					"{case}: {res:?}"
				);
				continue;
			}
			let res = frame.poll_read_chunk(&noop);
			assert!(
				res.is_pending(),
				"{case}: on a flight: {:?}",
				res.map(|res| res.map(|_| ()))
			);
			let fill = match requests.poll_requested_fill(&noop) {
				Poll::Ready(fill) => fill.unwrap().expect("a live track"),
				Poll::Pending => panic!("{case}: a flight is asked"),
			};
			let flight = fill.accept(0, None).unwrap().expect("a fresh group");
			let mut flying = flight.create_frame(info).unwrap();
			flying.write(payload.clone()).unwrap();
			let mut rest = Vec::new();
			loop {
				match frame.poll_read_chunk(&noop) {
					Poll::Ready(Ok(Some(chunk))) => rest.extend_from_slice(&chunk),
					Poll::Ready(Ok(None)) => break,
					other => panic!("{case}: the rest of the frame: {:?}", other.map(|res| res.map(|_| ()))),
				}
			}
			assert_eq!(rest, payload[2..], "{case}");
			drop(arriving);
		}
	}
}

/// The serving copy failing to deliver is no verdict on the track's end: the end waits for
/// the copy the front serves next.
#[test]
fn the_end_waits_out_the_serving_copys_delivery_failure() {
	let routes = Producer::new();
	let logical = logical(&routes);
	let a = copy();
	routes.serve(a.consume());
	let mut sub = subscribe(&logical, HOUR);
	let waiter = kio::Waiter::noop();
	assert!(sub.poll_finished(&waiter).is_pending());
	a.abort(Error::Dropped).unwrap();
	assert!(sub.poll_finished(&waiter).is_pending());
	let mut b = copy();
	routes.serve(b.consume());
	b.finish_at(Position::group(3)).unwrap();
	assert_eq!(
		sub.poll_finished(&waiter).map(Result::unwrap),
		Poll::Ready(Position::group(3))
	);
}

/// The serving copy refusing the reader ends the track's end with that refusal, unless it
/// is a delivery failure, which waits for the front's next copy.
#[test]
fn a_refusing_copy_ends_the_end_only_with_a_verdict() {
	for err in [Error::Stream(StreamError::Unauthorized), Error::Dropped] {
		let routes = Producer::new();
		let logical = logical(&routes);
		let request = track::Request::new(Arc::new(broadcast::Info::default()), "video");
		routes.serve(request.consume());
		let mut sub = subscribe(&logical, HOUR);
		let waiter = kio::Waiter::noop();
		assert!(sub.poll_finished(&waiter).is_pending());
		let verdict = !err.retryable();
		request.reject(err);
		let res = sub.poll_finished(&waiter);
		match verdict {
			true => assert!(
				matches!(res, Poll::Ready(Err(Error::Stream(StreamError::Unauthorized)))),
				"{res:?}"
			),
			false => assert!(res.is_pending(), "{res:?}"),
		}
	}
}

/// A mid-group end caps only the group it falls in: an earlier group is read whole.
#[test]
fn a_mid_group_end_caps_only_its_own_group() {
	let routes = Producer::new();
	let logical = logical(&routes);
	let mut source = copy();
	routes.serve(source.consume());
	let mut sub = subscribe(&logical, HOUR);
	let mut whole = source.create_empty(group::Info { start: 0 }).unwrap();
	whole.write_frame(Frame::new(ts(0), b"a".as_ref())).unwrap();
	whole.write_frame(Frame::new(ts(1), b"b".as_ref())).unwrap();
	whole.finish().unwrap();
	let mut last = source.create_empty(group::Info { start: 2 }).unwrap();
	last.write_frame(Frame::new(ts(2), b"c".as_ref())).unwrap();
	source.finish_at(Position { group: 2, frame: 1 }).unwrap();
	let mut capped = recv(&mut sub);
	assert_eq!(read(&mut capped), Some(b"c".to_vec()));
	assert_eq!(read(&mut capped), None);
	let mut first = recv(&mut sub);
	assert_eq!(read(&mut first), Some(b"a".to_vec()));
	assert_eq!(read(&mut first), Some(b"b".to_vec()));
	assert_eq!(read(&mut first), None);
}

/// The first end any copy declares stands, refined only by a mid-group end just before
/// it. A copy contradicting it breaks the track's identity, which hurts only this track:
/// the reader never fails or panics over it.
#[kio::test]
async fn the_first_declared_end_stands() {
	let mid = Position { group: 4, frame: 3 };
	for (first, next, end) in [
		(Position::group(5), Position::group(5), Position::group(5)),
		(Position::group(5), mid, mid),
		(Position::group(5), Position::group(6), Position::group(5)),
		(Position::group(5), Position::group(3), Position::group(5)),
		(mid, Position::group(5), mid),
		(mid, Position { group: 4, frame: 5 }, mid),
	] {
		let routes = Producer::new();
		let logical = logical(&routes);
		let mut a = copy();
		routes.serve(a.consume());
		let mut sub = subscribe(&logical, HOUR);
		write(&a, first.group - 1);
		assert_eq!(recv(&mut sub).start, first.group - 1);
		a.finish_at(first).unwrap();
		let mut b = copy();
		b.finish_at(next).unwrap();
		routes.serve(b.consume());
		assert_eq!(
			sub.poll_finished(&kio::Waiter::noop()).map(Result::unwrap),
			Poll::Ready(end),
			"{first:?} then {next:?}"
		);
	}
}

/// A reader waiting for the track's end wakes when a copy it replaced declares it.
#[test]
fn a_replaced_copys_end_wakes_a_reader_waiting_for_it() {
	let routes = Producer::new();
	let logical = logical(&routes);
	let mut a = copy();
	routes.serve(a.consume());
	let mut sub = subscribe(&logical, HOUR);
	write(&a, 0);
	assert_eq!(recv(&mut sub).start, 0);
	let b = copy();
	routes.serve(b.consume());
	let wake = Arc::new(Wake::default());
	let waiter = kio::Waiter::new(wake.clone().into());
	assert!(sub.poll_finished(&waiter).is_pending());
	a.finish_at(Position::group(3)).unwrap();
	assert!(wake.0.load(std::sync::atomic::Ordering::Relaxed));
	assert_eq!(
		sub.poll_finished(&waiter).map(Result::unwrap),
		Poll::Ready(Position::group(3))
	);
}

/// A nested front's end reaches the reader through the copy of it the reader replaced
/// before that copy first answered.
#[test]
fn a_nested_end_reaches_the_reader_through_an_unanswered_replaced_copy() {
	let inner_routes = Producer::new();
	let inner = logical(&inner_routes);
	let mut x = copy();
	inner_routes.serve(x.consume());
	x.finish_at(Position::group(3)).unwrap();
	let outer_routes = Producer::new();
	let outer = logical(&outer_routes);
	outer_routes.serve(inner.consume());
	let mut sub = subscribe(&outer, HOUR);
	let b = copy();
	outer_routes.serve(b.consume());
	assert_eq!(
		sub.poll_finished(&kio::Waiter::noop()).map(Result::unwrap),
		Poll::Ready(Position::group(3))
	);
}

/// A gap that stays open across route flaps keeps one backfill per distinct route: a
/// later resume point widens the route's backfill rather than asking again.
#[kio::test]
async fn route_flaps_keep_one_backfill_per_distinct_route() {
	let routes = Producer::new();
	let logical = logical(&routes);
	let tracks = [copy(), copy()];
	routes.serve(tracks[0].consume());
	let mut sub = subscribe(&logical, HOUR);
	for round in 1..24u64 {
		let track = &tracks[round as usize % 2];
		routes.serve(track.consume());
		// Every odd group never lands, so every resume point leaves a gap.
		write(track, round * 2);
		assert_eq!(drain(&mut sub, false), [round * 2]);
		assert!(
			copies(&routes) <= 4,
			"round {round} retained {} copies",
			copies(&routes)
		);
	}
	write(&tracks[1], 1);
	assert_eq!(drain(&mut sub, false), [1]);
}

/// A copy that ended holds nothing past its last group, so it reaches a time start past
/// that group back to its oldest. The serving copy continues the track and places the
/// start where the track holds it, which is where the reader's range starts: a group of
/// the ended copy below it is no part of that range, and nothing between is owed.
#[kio::test]
async fn an_ended_copy_leaves_a_time_start_to_the_serving_copy() {
	let routes = Producer::new();
	let logical = logical(&routes);
	let ended = received_copy();
	ended.anchored();
	routes.serve(ended.consume());
	write(&ended, 64);
	let mut reader = history(&logical);
	let held = recv(&mut reader);
	assert_eq!(held.start, 64);

	// The source fails, and a reader joins before its replacement's copy is served.
	ended.clone().abort(Error::Stream(StreamError::Cancel)).unwrap();
	let joined = Subscription::default()
		.with_ranges([track::Range {
			start: crate::track::Start::Time(66),
			end: None,
			..Default::default()
		}])
		.with_max(None);
	let mut joined = logical.consume().subscribe(joined).now_or_never().unwrap().unwrap();
	assert_eq!(drain(&mut joined, false), Vec::<u64>::new());
	let serving = received_copy();
	serving.anchored();
	routes.serve(serving.consume());
	// Fetched ahead of the live feed's 66.
	write(&serving, 67);
	write(&serving, 66);
	let mut read = drain(&mut joined, false);
	read.sort_unstable();
	assert_eq!(read, [66, 67]);
	assert_eq!(joined.resolved_range(0).map(|resolved| resolved.start), Some(66));
	drop(held);
}

/// A routed reader's time start that its serving copy can't place yet says what it waits
/// on and where it ends, as a plain reader's does, so a publisher whose floor already keeps
/// out the group containing it can say where the range starts.
#[kio::test]
async fn a_routed_reader_tells_a_waiting_time_start() {
	let routes = Producer::new();
	let logical = logical(&routes);
	let serving = received_copy();
	serving.anchored();
	routes.serve(serving.consume());
	write(&serving, 1000);
	let ranges = Subscription::default()
		.with_ranges([track::Range {
			start: crate::track::Start::Time(500),
			end: None,
			..Default::default()
		}])
		.with_max(None);
	let mut open = logical
		.consume()
		.subscribe(ranges.clone())
		.now_or_never()
		.unwrap()
		.unwrap();
	assert!(open.poll_start(&kio::Waiter::noop()).is_pending());
	assert_eq!(open.resolved_range(0), None);
	assert_eq!(open.waiting_keys([0]), [Some((500, None))]);

	// A floor at the time keeps out whichever group contains it: the start waits on nothing.
	let mut floored = logical
		.consume()
		.subscribe(ranges)
		.now_or_never()
		.unwrap()
		.unwrap()
		.with_range(500..);
	assert!(floored.poll_start(&kio::Waiter::noop()).is_ready());
	assert_eq!(floored.resolved_range(0), None);
	assert_eq!(floored.waiting_keys([0]), [Some((500, None))]);
}

/// A routed reader places each range its copy resolved, even while an earlier one waits on
/// a time start: a floor at that time lets the start go out, and the later range names its
/// group rather than none.
#[kio::test]
async fn a_routed_reader_places_a_range_past_one_still_waiting() {
	let routes = Producer::new();
	let logical = logical(&routes);
	let serving = received_copy();
	serving.anchored();
	routes.serve(serving.consume());
	write(&serving, 1000);
	let ranges = Subscription::default()
		.with_ranges([
			track::Range {
				start: crate::track::Start::Time(500),
				end: None,
				..Default::default()
			},
			track::Range {
				start: crate::track::Start::Time(1000),
				end: None,
				..Default::default()
			},
		])
		.with_max(None);
	let mut floored = logical
		.consume()
		.subscribe(ranges)
		.now_or_never()
		.unwrap()
		.unwrap()
		.with_range(500..);
	assert!(floored.poll_start(&kio::Waiter::noop()).is_ready());
	assert_eq!(floored.waiting_keys([0, 1]), [Some((500, None)), None]);
	assert_eq!(
		floored.resolved_keys([0, 1]),
		[
			None,
			Some(Resolved {
				start: 1000,
				end: None,
				floored: true,
			})
		]
	);

	// Once the initial snapshot is consumed, only the copy's new placement reaches the front.
	assert!(floored.take_changes().is_none());
	assert_eq!(floored.take_changes(), Some(BTreeSet::new()));
	serving.time_starts([(500, Some(400))]);
	assert_eq!(floored.take_changes(), Some(BTreeSet::from([0])));
	assert_eq!(floored.resolved_range(0).unwrap().start, 400);
	assert_eq!(floored.take_changes(), Some(BTreeSet::new()));
}

/// A switch asks the next copy for a live join the serving copy placed as that join,
/// placed at the boundary past the frames held, so its groups still go stale past its
/// `max` there and nothing below the boundary is asked again.
#[test]
fn a_switch_asks_a_placed_live_join_with_its_max() {
	let routes = Producer::new();
	let logical = logical(&routes);
	let first = received_copy();
	routes.serve(first.consume());
	write(&first, 64);
	let mut live = subscribe(&logical, HOUR);
	assert_eq!(recv(&mut live).start, 64);
	write(&first, 66);
	let _ = live.poll_recv_group(&kio::Waiter::noop());

	let next = received_copy();
	routes.serve(next.consume());
	let asked = next.subscription().unwrap();
	assert_eq!(asked.ranges, [track::Range::from(track::Start::live(Some(HOUR)))]);
	assert_eq!(asked.placed, [(0, 66)].into());
	assert_eq!(asked.start(), Some(66));
	assert_eq!(asked.max_age(), Some(HOUR));
	assert_eq!(asked.resume, Some(Position::new(66, 1)));
}

/// A parked copy serves whole groups only while the track may still be served: an ended
/// track serves nothing from it.
#[test]
fn an_ended_track_serves_nothing_from_its_parked_copy() {
	let routes = Producer::new();
	let consumer = routes.consume();
	let a = copy();
	routes.serve(a.consume());
	routes.park();
	assert!(consumer.parked().is_some());
	routes.end(Ok(()));
	assert!(consumer.parked().is_none());
}

/// Only the front's verdict ends the track: once concluded, readers still follow the last
/// copy to its end.
#[test]
fn a_concluded_track_has_not_ended() {
	let routes = Producer::new();
	assert!(!routes.ended());
	routes.conclude();
	assert!(!routes.ended(), "readers still follow the last copy");
	routes.end(Err(Error::Stream(StreamError::NotFound)));
	assert!(routes.ended());
}

/// A front's reader reports where its ranges resolved, the groups they name, what of
/// them is accounted for, and whether a group is left unread, as a plain reader of the
/// serving copy does.
#[test]
#[cfg(feature = "async")]
#[expect(
	clippy::single_range_in_vec_init,
	reason = "the runs and accounted groups are lists, here one"
)]
fn a_front_reader_reports_its_ranges_as_a_plain_reader_does() {
	// No start: from the oldest group.
	let range = track::Range {
		start: crate::track::Start::Oldest,
		end: Some(5),
		..Default::default()
	};
	let subscription = Subscription::default().with_ranges([range]);
	for routed in [false, true] {
		let routes = Producer::new();
		let logical = logical(&routes);
		let a = copy();
		routes.serve(a.consume());
		let track = if routed { logical.consume() } else { a.consume() };
		let mut sub = track.subscribe(subscription.clone()).now_or_never().unwrap().unwrap();
		assert!(drain(&mut sub, false).is_empty());
		assert_eq!(sub.floor(), None, "routed={routed}: the start names no group");
		for sequence in 0..4 {
			write(&a, sequence);
		}
		assert_eq!(drain(&mut sub, false), [3, 2, 1, 0], "routed={routed}");
		// It reaches back to the oldest group rather than naming one.
		assert_eq!(sub.floor(), None, "routed={routed}");
		assert_eq!(
			sub.resolved_range(0),
			Some(Resolved {
				start: 0,
				end: Some(6),
				floored: false,
			}),
			"routed={routed}"
		);
		assert_eq!(sub.runs_in_range(0, 10), [0..6], "routed={routed}");
		assert!(!sub.covered(0, &RangeSet::from_iter([0..5])), "routed={routed}");
		assert!(sub.covered(0, &RangeSet::from_iter([0..6])), "routed={routed}");
		let unread = track::Unread {
			after_expiry: None,
			start: 0,
			end: None,
			delivered: &Delivered::default(),
		};
		assert!(!sub.has_unread_group(&unread), "routed={routed}: every group was read");
		write(&a, 4);
		assert!(sub.has_unread_group(&unread), "routed={routed}");
	}
}

#[test]
fn a_finished_routed_track_reads_on_when_a_drained_time_range_widens() {
	let routes = Producer::new();
	let logical = logical(&routes);
	let source = copy();
	for ms in [0, 4000] {
		source
			.append_group(Frame::new(ts(ms), vec![1]))
			.unwrap()
			.finish()
			.unwrap();
	}
	let finished = source.finish().unwrap();
	routes.serve(finished.consume());
	let window = |end| {
		Subscription::default().with_ranges([track::Range {
			start: track::Start::Time(2000),
			end: Some(end),
			order: track::Order::Ascending,
			..Default::default()
		}])
	};
	let mut ordered = logical
		.consume()
		.subscribe(window(3000))
		.now_or_never()
		.unwrap()
		.unwrap()
		.ordered();
	let next = |ordered: &mut track::Ordered| match ordered.poll_next_group(&kio::Waiter::noop()) {
		Poll::Ready(Ok(group)) => group.map(|group| group.start),
		_ => panic!("expected an immediate read"),
	};
	assert_eq!(next(&mut ordered), Some(0));
	assert_eq!(next(&mut ordered), None);
	ordered.update(window(4060)).unwrap();
	assert_eq!(next(&mut ordered), Some(4000));
	assert_eq!(next(&mut ordered), None);
}

/// An ordered read that ran out under a lowered cap passes only what lies below it, on a
/// front's reader as on a plain one: raising the cap reads the rest of a finished track.
#[test]
#[cfg(feature = "async")]
fn an_ordered_read_ended_under_a_cap_reads_on_once_it_rises() {
	let subscription = Subscription::default()
		.with_ranges([track::Range::groups(0..3)])
		.with_max(HOUR);
	for routed in [false, true] {
		let routes = Producer::new();
		let logical = logical(&routes);
		let a = copy();
		routes.serve(a.consume());
		for sequence in 0..3 {
			write(&a, sequence);
		}
		let _finished = a.clone().finish().unwrap();
		let track = if routed { logical.consume() } else { a.consume() };
		let sub = track.subscribe(subscription.clone()).now_or_never().unwrap().unwrap();
		let mut ordered = sub.ordered().with_range(..1);
		let noop = kio::Waiter::noop();
		let next = |ordered: &mut track::Ordered| match ordered.poll_next_group(&noop) {
			Poll::Ready(Ok(group)) => Some(group.map(|group| group.start)),
			_ => None,
		};
		assert_eq!(next(&mut ordered), Some(Some(0)), "routed={routed}");
		assert_eq!(next(&mut ordered), Some(None), "routed={routed}: nothing below the cap");
		let mut ordered = ordered.with_range(..);
		let mut rest = Vec::new();
		while let Poll::Ready(Ok(Some(group))) = ordered.poll_next_group(&noop) {
			rest.push(group.start);
		}
		assert_eq!(rest, [1, 2], "routed={routed}");
	}
}

/// A copy yielding while it walks off stale groups can still have the first
/// fresh group, ahead of what the new route already holds.
#[kio::test]
async fn ordered_expiry_does_not_let_a_new_route_pass_the_old_one() {
	let routes = Producer::new();
	let logical = logical(&routes);
	let a = copy();
	routes.serve(a.consume());
	let mut sub = subscribe_session(&logical, Duration::from_millis(3));
	append(&a, 0);
	assert_eq!(drain(&mut sub, true), [0]);
	for key in 1..=512 {
		append(&a, key);
	}
	let b = copy();
	append(&b, 513);
	routes.serve(b.consume());
	for key in 509..=513 {
		let next = std::future::poll_fn(|cx| sub.poll_next_group(&kio::Waiter::new(cx.waker().clone()))).await;
		assert_eq!(next.unwrap().unwrap().start, key);
	}
}

/// A front's reader counts the groups its budget skips, as a plain reader does.
#[test]
fn a_front_reader_counts_the_groups_its_budget_skips() {
	for routed in [false, true] {
		let routes = Producer::new();
		let logical = logical(&routes);
		let a = copy();
		routes.serve(a.consume());
		let consumer = if routed { logical.consume() } else { a.consume() };
		let subscribing = consumer.subscribe(session().with_max(Duration::from_secs(1)));
		let mut sub = subscribing.now_or_never().unwrap().unwrap();
		for second in 0..4 {
			append(&a, second * 1000);
		}
		assert_eq!(drain(&mut sub, true), [2000, 3000], "routed={routed}");
		assert_eq!(sub.take_stale().groups, 2, "routed={routed}");
		assert_eq!(sub.take_stale().groups, 0, "routed={routed}: counted once");
	}
}

/// A verdict from the copy serving now ends the group, though the replaced copy it moved
/// off still holds the rest: only a newer route or a delivery failure looks past it.
#[test]
#[cfg(feature = "async")]
fn the_serving_copys_verdict_stands_over_a_replaced_copy_holding_the_group() {
	let routes = Producer::new();
	let logical = logical(&routes);
	let a = copy();
	routes.serve(a.consume());
	let mut sub = subscribe(&logical, Duration::from_secs(10));
	let mut open = a.create_empty(group::Info { start: 0 }).unwrap();
	open.write_frame(Frame::new(ts(0), b"a".as_ref())).unwrap();
	let mut reading = recv(&mut sub);
	assert_eq!(read(&mut reading), Some(b"a".to_vec()));

	let b = copy();
	let mut repeat = b.create_empty(group::Info { start: 0 }).unwrap();
	for (ms, frame) in [(0, b"a"), (1, b"b")] {
		repeat.write_frame(Frame::new(ts(ms), frame.as_ref())).unwrap();
	}
	routes.serve(b.consume());
	assert_eq!(read(&mut reading), Some(b"b".to_vec()), "the stall moved to b");

	for (ms, frame) in [(1, b"b"), (2, b"c")] {
		open.write_frame(Frame::new(ts(ms), frame.as_ref())).unwrap();
	}
	open.finish().unwrap();
	repeat.handle().abort(Error::WrongSize).unwrap();
	let res = reading.read_frame().now_or_never();
	assert!(matches!(res, Some(Err(Error::WrongSize))), "{res:?}");
}

/// A group the serving copy closed short while the front stages the copy to replace it
/// waits for that copy: it reads on once the copy is spliced, and ends where it closed
/// once the stage is dropped.
#[test]
#[cfg(feature = "async")]
fn a_short_group_waits_for_a_staged_replacement() {
	for spliced in [true, false] {
		let routes = Producer::new();
		let front = logical(&routes);
		let a = copy();
		routes.serve(a.consume());
		let mut sub = subscribe(&front, HOUR);
		let mut short = a.create_empty(group::Info { start: 0 }).unwrap();
		short.write_frame(Frame::new(ts(0), b"a".as_ref())).unwrap();
		let mut reading = recv(&mut sub);
		assert_eq!(read(&mut reading), Some(b"a".to_vec()));

		let b = copy();
		let mut whole = b.create_empty(group::Info { start: 0 }).unwrap();
		for (ms, frame) in [(0, b"a"), (1, b"b")] {
			whole.write_frame(Frame::new(ts(ms), frame.as_ref())).unwrap();
		}
		whole.finish_at(2).unwrap();
		let staged = routes.stage(b.consume());
		short.finish().unwrap();
		if spliced {
			assert!(
				reading.read_frame().now_or_never().is_none(),
				"waits for the staged copy"
			);
			routes.splice(b.consume(), staged);
			assert_eq!(read(&mut reading), Some(b"b".to_vec()));
			assert_eq!(read(&mut reading), None);
		} else {
			// Its end waits too, and wakes once the stage is dropped.
			let wake = Arc::new(Wake::default());
			let waiter = kio::Waiter::new(wake.clone().into());
			assert!(reading.poll_finished(&waiter).is_pending(), "waits for the staged copy");
			drop(staged);
			assert!(wake.0.load(std::sync::atomic::Ordering::Relaxed), "woken once dropped");
			assert!(matches!(reading.poll_finished(&waiter), Poll::Ready(Ok(1))));
		}
	}
}

/// A group cut at a Position End while its parked track restages still goes stale: a newer
/// group on the copy being read supersedes it under the reader's budget, rather than the
/// reader waiting on the stage. A cache ceiling under that budget names the verdict, since
/// upstream may still hold the group.
#[test]
#[cfg(feature = "async")]
#[expect(deprecated, reason = "Preserve the legacy cache duration ceiling until removal")]
fn a_cut_group_goes_stale_while_its_track_restages() {
	for (ceiling, named) in [(None, 1000), (Some(500), 500)] {
		let routes = Producer::new();
		let front = logical(&routes);
		let broadcast = broadcast::Info {
			cache_duration: ceiling.map(Duration::from_millis),
			..Default::default()
		};
		let a = track::Producer::new(Arc::new(broadcast), "video", crate::track::Info::timed());
		routes.serve(a.consume());
		let mut sub = subscribe(&front, Duration::from_secs(1));
		let mut cut = a.create_empty(group::Info { start: 0 }).unwrap();
		cut.write_frame(Frame::new(ts(0), b"a".as_ref())).unwrap();
		let mut reading = recv(&mut sub);
		assert_eq!(read(&mut reading), Some(b"a".to_vec()));

		routes.park();
		let _staged = routes.stage(copy().consume());
		cut.handle().bound_back();
		cut.finish().unwrap();
		assert!(
			reading.read_frame().now_or_never().is_none(),
			"waits for the staged copy"
		);

		// The group ends where the next starts, a full budget behind the newest.
		for key in [1000, 3000] {
			let mut newer = a.create_empty(group::Info { start: key }).unwrap();
			newer.write_frame(Frame::new(ts(key), b"b".as_ref())).unwrap();
			newer.finish().unwrap();
		}
		assert!(matches!(
			reading.read_frame().now_or_never(),
			Some(Err(Error::Stream(StreamError::Old)))
		));
		assert_eq!(
			reading.expired_under(),
			Some(Duration::from_millis(named)),
			"a stale drop, ceiling {ceiling:?}"
		);
	}
}

/// A copy whose end settled aborts cleanly for its readers, but its session ending still
/// says its route failed: a group it closed short reads on from the route replacing it. A
/// subscription reset alone leaves the route serving, so the close stands. Mirrors the JS
/// `a short group after its settled copy aborts`.
#[test]
#[cfg(feature = "async")]
fn a_short_group_waits_for_a_replacement_after_its_settled_copy_fails() {
	let routes = Producer::new();
	let front = logical(&routes);
	let a = copy();
	routes.serve(a.consume());
	let mut sub = subscribe(&front, HOUR);
	let mut short = a.create_empty(group::Info { start: 0 }).unwrap();
	short.write_frame(Frame::new(ts(0), b"a".as_ref())).unwrap();
	let mut reading = recv(&mut sub);
	assert_eq!(read(&mut reading), Some(b"a".to_vec()));
	let finished = a.finish().unwrap();
	short.finish().unwrap();
	finished.abort(Error::Stream(crate::StreamError::Cancel)).unwrap();
	assert_eq!(
		read(&mut reading),
		None,
		"a subscription reset leaves the close standing"
	);

	let routes = Producer::new();
	let front = logical(&routes);
	let a = copy();
	routes.serve(a.consume());
	let mut sub = subscribe(&front, HOUR);
	let mut short = a.create_empty(group::Info { start: 0 }).unwrap();
	short.write_frame(Frame::new(ts(0), b"a".as_ref())).unwrap();
	let mut reading = recv(&mut sub);
	assert_eq!(read(&mut reading), Some(b"a".to_vec()));
	let finished = a.finish().unwrap();
	short.finish().unwrap();
	finished.abort(SessionError::Internal.into()).unwrap();
	assert!(
		reading.read_frame().now_or_never().is_none(),
		"waits for the route replacing it"
	);

	let b = copy();
	let mut whole = b.create_empty(group::Info { start: 0 }).unwrap();
	for (ms, frame) in [(0, b"a"), (1, b"b")] {
		whole.write_frame(Frame::new(ts(ms), frame.as_ref())).unwrap();
	}
	whole.finish_at(2).unwrap();
	routes.serve(b.consume());
	assert_eq!(read(&mut reading), Some(b"b".to_vec()));
	assert_eq!(read(&mut reading), None);
}

/// A group closed short on a copy whose session then fails waits for a route even while
/// none serves: the parked route may still be replaced.
#[test]
#[cfg(feature = "async")]
fn a_short_group_waits_for_a_route_after_its_parked_copy_fails() {
	let routes = Producer::new();
	let front = logical(&routes);
	let a = copy();
	routes.serve(a.consume());
	let mut sub = subscribe(&front, HOUR);
	let mut short = a.create_empty(group::Info { start: 0 }).unwrap();
	short.write_frame(Frame::new(ts(0), b"a".as_ref())).unwrap();
	let mut reading = recv(&mut sub);
	assert_eq!(read(&mut reading), Some(b"a".to_vec()));
	routes.park();
	let finished = a.finish().unwrap();
	short.finish().unwrap();
	finished.abort(SessionError::Internal.into()).unwrap();
	assert!(reading.read_frame().now_or_never().is_none(), "waits for a route");

	let b = copy();
	let mut whole = b.create_empty(group::Info { start: 0 }).unwrap();
	for (ms, frame) in [(0, b"a"), (1, b"b")] {
		whole.write_frame(Frame::new(ts(ms), frame.as_ref())).unwrap();
	}
	whole.finish_at(2).unwrap();
	routes.serve(b.consume());
	assert_eq!(read(&mut reading), Some(b"b".to_vec()));
	assert_eq!(read(&mut reading), None);
}

/// A replacement that holds none of a short group is asked for the rest, which continues
/// the group; a refusal leaves it to the replacement's subscription.
#[test]
#[cfg(feature = "async")]
fn a_short_group_the_replacement_lacks_is_fetched() {
	for answered in [true, false] {
		let routes = Producer::new();
		let front = logical(&routes);
		let a = copy();
		routes.serve(a.consume());
		let mut sub = subscribe(&front, HOUR);
		let mut short = a.create_empty(group::Info { start: 0 }).unwrap();
		short.write_frame(Frame::new(ts(0), b"a".as_ref())).unwrap();
		let mut reading = recv(&mut sub);
		assert_eq!(read(&mut reading), Some(b"a".to_vec()));
		short.finish().unwrap();

		let b = copy();
		let dynamic = b.requests();
		routes.serve(b.consume());
		assert!(reading.read_frame().now_or_never().is_none(), "answered={answered}");
		let request = dynamic.requested_fill_group().now_or_never().unwrap().unwrap();
		assert_eq!((request.key(), request.frame_start()), (0, 1), "answered={answered}");
		if answered {
			let mut rest = request.accept(None).unwrap().expect("a fresh group");
			rest.write_frame(Frame::new(ts(1), b"b".as_ref())).unwrap();
			rest.finish_at(2).unwrap();
			assert_eq!(read(&mut reading), Some(b"b".to_vec()));
			assert_eq!(read(&mut reading), None);
			assert_eq!(reading.end(), Some(2));
		} else {
			// A refusal leaves it to the subscription, which ends it where it closed.
			request.reject(Error::Stream(StreamError::NotFound));
			assert!(reading.read_frame().now_or_never().is_none(), "still waiting");
			let track::Received::Group(none) = b.create_group_at(group::Info { start: 0 }, 1, 0..0).unwrap() else {
				panic!("nothing else holds the group");
			};
			none.finish().unwrap();
			assert_eq!(read(&mut reading), None);
		}
	}
}

/// As [`a_short_group_the_replacement_lacks_is_fetched`], with the replacement a front of
/// its own: a refused fetch of the rest is no verdict while the group may still land
/// there, which reads it on once it does, or ends it where that copy closed it.
#[test]
#[cfg(feature = "async")]
fn a_short_group_a_nested_replacement_lacks_reads_on_once_it_lands() {
	for whole in [true, false] {
		let routes = Producer::new();
		let front = logical(&routes);
		let a = copy();
		routes.serve(a.consume());
		let mut sub = subscribe(&front, HOUR);
		let mut short = a.create_empty(group::Info { start: 0 }).unwrap();
		short.write_frame(Frame::new(ts(0), b"a".as_ref())).unwrap();
		let mut reading = recv(&mut sub);
		assert_eq!(read(&mut reading), Some(b"a".to_vec()));
		short.finish().unwrap();

		let inner_routes = Producer::new();
		let inner = logical(&inner_routes);
		let b = copy();
		let dynamic = b.requests();
		inner_routes.serve(b.consume());
		routes.serve(inner.consume());
		assert!(reading.read_frame().now_or_never().is_none(), "whole={whole}");
		let request = dynamic.requested_fill_group().now_or_never().unwrap().unwrap();
		assert_eq!(request.key(), 0, "whole={whole}");
		request.reject(Error::Stream(StreamError::NotFound));
		assert!(
			reading.read_frame().now_or_never().is_none(),
			"whole={whole}: still waiting"
		);

		let mut landed = b.create_empty(group::Info { start: 0 }).unwrap();
		landed.write_frame(Frame::new(ts(0), b"a".as_ref())).unwrap();
		if whole {
			landed.write_frame(Frame::new(ts(1), b"b".as_ref())).unwrap();
			landed.finish_at(2).unwrap();
			assert_eq!(read(&mut reading), Some(b"b".to_vec()));
		} else {
			landed.finish().unwrap();
		}
		assert_eq!(read(&mut reading), None, "whole={whole}");
	}
}

/// A reader of group 0 past its first frame on route `a`, which closed the group there without
/// declaring its end, as a bare FIN does, unless `closes` is false and it stalls open.
struct Handover {
	routes: Producer,
	reading: group::Consumer,
	sub: track::Subscriber,
	_keep: (track::RouteProducer, track::Producer, Option<group::Producer>),
}

fn handover(budget: Duration, closes: bool) -> Handover {
	let routes = Producer::new();
	let front = logical(&routes);
	let a = copy();
	routes.serve(a.consume());
	let mut sub = subscribe(&front, budget);
	let mut first = a.create_empty(group::Info { start: 0 }).unwrap();
	first.write_frame(Frame::new(ts(0), b"a".as_ref())).unwrap();
	let mut reading = recv(&mut sub);
	assert_eq!(read(&mut reading), Some(b"a".to_vec()));
	let open = match closes {
		true => first.finish().map(|_| None).unwrap(),
		false => Some(first),
	};
	Handover {
		routes,
		reading,
		sub,
		_keep: (front, a, open),
	}
}

impl Handover {
	/// Serve a copy holding the first `frames` frames of group 0, still open, and read on from it.
	fn adopt(&mut self, frames: usize) -> (track::Producer, group::Producer) {
		let next = copy();
		let mut group = next.create_empty(group::Info { start: 0 }).unwrap();
		for frame in [b"a", b"b"].into_iter().take(frames) {
			group.write_frame(Frame::new(ts(0), frame.as_ref())).unwrap();
		}
		self.routes.serve(next.consume());
		(next, group)
	}

	fn waits(&mut self) {
		assert!(self.reading.poll_read_frame(&fresh()).is_pending());
	}

	/// The group ended cleanly after its first frame, for every read and for a clone.
	fn ends(mut self) {
		let mut before = self.reading.clone();
		for reading in [&mut before, &mut self.reading] {
			for _ in 0..2 {
				assert_eq!(read(reading), None);
				assert!(matches!(reading.poll_finished(&fresh()), Poll::Ready(Ok(1))));
			}
			assert!(matches!(reading.poll_closed(&fresh()), Poll::Ready(Ok(()))));
			let mut batch = Vec::new();
			assert!(matches!(
				reading.poll_read_batch(&fresh(), &mut batch, 4),
				Poll::Ready(Ok(()))
			));
			assert!(batch.is_empty());
			assert!(matches!(reading.poll_next_frame(&fresh()), Poll::Ready(Ok(None))));
			assert_eq!(read(&mut reading.clone()), None);
			assert_eq!(reading.expired_under(), None, "no stale drop");
		}
		assert_eq!(self.sub.take_stale().groups, 0);
	}

	/// The group failed with `code`, for every read.
	fn fails(mut self, code: StreamError) {
		for _ in 0..2 {
			let Poll::Ready(Err(err)) = self.reading.poll_read_frame(&fresh()) else {
				panic!("the group fails");
			};
			assert_eq!(StreamError::from(&err), code, "{err:?}");
			assert!(matches!(self.reading.poll_finished(&fresh()), Poll::Ready(Err(_))));
		}
	}
}

/// A group a route closed cleanly, without declaring its end, ends there once the copy adopted
/// to look for more is reset showing none, whether a frame read or an end check meets it.
/// Mirrors the JS `a clean close stands once the copy adopted past it ...`.
#[test]
#[cfg(feature = "async")]
fn a_clean_close_stands_once_the_replacement_is_reset() {
	for end_check in [false, true] {
		let mut test = handover(HOUR, true);
		let (_b, group) = test.adopt(1);
		test.waits();
		group.handle().abort_received(Error::Stream(StreamError::Old)).unwrap();
		if end_check {
			assert!(matches!(test.reading.poll_finished(&fresh()), Poll::Ready(Ok(1))));
		}
		test.ends();
	}
}

/// As above, once the copy adopted closes the group below the first close instead.
#[test]
#[cfg(feature = "async")]
fn a_clean_close_stands_once_the_replacement_closes_below_it() {
	let mut test = handover(HOUR, true);
	let next = copy();
	let group = next.create_empty(group::Info { start: 0 }).unwrap();
	test.routes.serve(next.consume());
	let _ = test.reading.poll_read_frame(&fresh());
	group.finish().unwrap();
	test.ends();
}

/// As above, once the copy adopted stalls past the reader's budget.
#[kio::test]
async fn a_clean_close_stands_once_the_replacement_goes_stale() {
	let mut test = handover(Duration::from_secs(1), true);
	let (b, _group) = test.adopt(1);
	test.waits();
	for key in [1000, 3000] {
		append(&b, key);
	}
	test.ends();
}

/// Capping a reader at a close it looked past, then lifting the cap, keeps the close.
#[test]
#[cfg(feature = "async")]
fn a_clean_close_stands_past_a_cap_lifted_later() {
	let mut test = handover(HOUR, true);
	let (_b, group) = test.adopt(1);
	test.waits();
	test.reading.end_at(1);
	assert_eq!(read(&mut test.reading), None);
	test.reading.end_at(None);
	test.waits();
	group.handle().abort_received(Error::Stream(StreamError::Old)).unwrap();
	test.ends();
}

/// A copy that shows a frame at or past the close, delivered or not, whole or still arriving,
/// proves the close cut the group short, so its failure or expiry is the group's.
#[kio::test]
async fn a_replacement_showing_more_overrules_a_clean_close() {
	#[derive(Clone, Copy, Debug, PartialEq)]
	enum More {
		Delivered,
		Unread,
		Arriving,
	}
	for more in [More::Delivered, More::Unread, More::Arriving] {
		for expires in [false, true] {
			// A frame in hand is drained first, so only a reset loses one unread.
			if more == More::Unread && expires {
				continue;
			}
			let mut test = handover(Duration::from_secs(1), true);
			let (b, mut group) = test.adopt(1);
			test.waits();
			let mut arriving = None;
			match more {
				More::Arriving => {
					let info = crate::frame::Info {
						size: 4,
						timestamp: ts(0),
					};
					let handle = group.handle();
					let mut frame = group.create_frame(info).unwrap();
					frame.write(bytes::Bytes::from_static(b"b")).unwrap();
					arriving = Some(frame);
					if expires {
						for key in [1000, 3000] {
							append(&b, key);
						}
					} else {
						handle.abort_received(Error::Stream(StreamError::Old)).unwrap();
					}
				}
				_ => {
					group.write_frame(Frame::new(ts(0), b"b".as_ref())).unwrap();
					if more == More::Delivered {
						assert_eq!(read(&mut test.reading), Some(b"b".to_vec()));
					}
					if expires {
						for key in [1000, 3000] {
							append(&b, key);
						}
					} else {
						group.handle().abort_received(Error::Stream(StreamError::Old)).unwrap();
					}
				}
			}
			test.fails(StreamError::Old);
			drop(arriving);
		}
	}
}

/// A serving copy that starts past the close shows the group runs on, though the reader cannot
/// continue there: the group fails instead of passing off what it read as whole.
#[test]
#[cfg(feature = "async")]
fn a_replacement_starting_past_a_clean_close_fails_the_group() {
	for shed in [false, true] {
		let mut test = handover(HOUR, true);
		let next = copy();
		let requests = next.requests();
		let track::Received::Group(mut group) = next.create_group_at(group::Info { start: 0 }, 3, 0..0).unwrap() else {
			panic!("nothing else holds the group");
		};
		group.write_frame(Frame::new(ts(0), b"d".as_ref())).unwrap();
		test.routes.serve(next.consume());
		test.waits();
		if shed {
			group.handle().abort_received(Error::Stream(StreamError::Old)).unwrap();
		}
		let request = requests.requested_fill_group().now_or_never().unwrap().unwrap();
		assert_eq!(request.frame_start(), 1);
		request.reject(Error::Stream(StreamError::NotFound));
		let res = test.reading.read_frame().now_or_never();
		assert!(matches!(res, Some(Err(_))), "shed={shed}: {res:?}");
		assert!(matches!(test.reading.poll_finished(&fresh()), Poll::Ready(Err(_))));
	}
}

/// A group no copy closed fails as the copy adopted once it stalled does.
#[test]
#[cfg(feature = "async")]
fn a_stalled_group_fails_with_its_replacement() {
	let mut test = handover(HOUR, false);
	let (_b, group) = test.adopt(1);
	test.waits();
	group.handle().abort_received(Error::Stream(StreamError::Old)).unwrap();
	test.fails(StreamError::Old);
}

/// A close stands across every copy adopted since that shows nothing past it, and gives way to
/// one that does, whose end is then the group's.
#[test]
#[cfg(feature = "async")]
fn a_clean_close_stands_across_a_chain_of_replacements() {
	for more in [false, true] {
		let mut test = handover(HOUR, true);
		let (b, second) = test.adopt(1);
		test.waits();
		second.handle().abort(SessionError::Internal.into()).unwrap();
		b.abort(SessionError::Internal.into()).unwrap();
		test.waits();
		let (_c, mut third) = test.adopt(1);
		test.waits();
		if !more {
			third.handle().abort_received(Error::Stream(StreamError::Old)).unwrap();
			test.ends();
			continue;
		}
		third.write_frame(Frame::new(ts(0), b"b".as_ref())).unwrap();
		third.finish_at(1).unwrap();
		assert_eq!(read(&mut test.reading), Some(b"b".to_vec()));
		assert_eq!(read(&mut test.reading), None);
		assert_eq!(test.reading.end(), Some(1));
	}
	// What a copy showed outlives it.
	let mut test = handover(HOUR, true);
	let (b, second) = test.adopt(1);
	test.waits();
	let handle = second.handle();
	let arriving = second.create_frame(crate::frame::Info {
		size: 4,
		timestamp: ts(0),
	});
	handle.abort(SessionError::Internal.into()).unwrap();
	b.abort(SessionError::Internal.into()).unwrap();
	drop(arriving);
	test.waits();
	let (_c, third) = test.adopt(1);
	test.waits();
	third.handle().abort_received(Error::Stream(StreamError::Old)).unwrap();
	test.fails(StreamError::Old);
}

/// A reader waiting on an inner front's expiry must follow its first copy and
/// wake again when a different copy takes over.
#[test]
fn a_nested_front_wakes_a_stale_check_on_each_switch() {
	let routes = Producer::new();
	let front = logical(&routes);
	let track = front.consume();
	let wake = Arc::new(Wake::default());
	let waiter = kio::Waiter::new(wake.clone().into());
	let stale = || track.poll_stale(0, Duration::ZERO, None, &waiter);
	assert!(stale().is_pending());
	let a = copy();
	routes.serve(a.consume());
	assert!(wake.0.swap(false, std::sync::atomic::Ordering::Relaxed));
	assert!(stale().is_pending());
	let b = copy();
	write(&b, 0);
	write(&b, 1);
	routes.serve(b.consume());
	assert!(wake.0.load(std::sync::atomic::Ordering::Relaxed));
	assert!(stale().is_ready());
}

/// A recovered group alone keeps the nested front in demand and ages against the
/// copy that supplied its frames, even after the original subscriber has gone.
#[test]
fn a_recovered_group_follows_the_nested_replacement() {
	for (fetched, closed) in [(false, false), (true, false), (false, true), (true, true)] {
		let routes = Producer::new();
		let front = logical(&routes);
		let a = copy();
		routes.serve(a.consume());
		let mut first = a.create_empty(group::Info { start: 0 }).unwrap();
		first.write_frame(Frame::new(ts(0), b"a".as_ref())).unwrap();
		let mut sub = (!fetched).then(|| subscribe(&front, HOUR));
		let mut reading = match &mut sub {
			Some(sub) => recv(sub),
			None => front.consume().fetch_group(0, None).now_or_never().unwrap().unwrap(),
		};
		assert_eq!(read(&mut reading), Some(b"a".to_vec()));

		let inner_routes = Producer::new();
		let inner = logical(&inner_routes);
		let b = copy();
		let mut rest = b.create_empty(group::Info { start: 0 }).unwrap();
		for (ms, frame) in [(0, b"a"), (1, b"b")] {
			rest.write_frame(Frame::new(ts(ms), frame.as_ref())).unwrap();
		}
		inner_routes.serve(b.consume());
		let open = if closed {
			rest.finish_at(2).unwrap();
			write(&b, 2);
			drop(b.finish().unwrap());
			None
		} else {
			Some((b, rest))
		};
		routes.serve(inner.consume());
		assert_eq!(read(&mut reading), Some(b"b".to_vec()));
		drop(sub);
		assert!(inner.weak().is_wanted(), "replacement lost demand, fetched={fetched}");
		assert!(!a.demand().wanted(), "replaced copy still wanted, fetched={fetched}");

		let noop = kio::Waiter::noop();
		if let Some((b, _)) = &open {
			write(&a, 2);
			assert!(!reading.poll_aged(Duration::ZERO, &noop));
			write(b, 2);
		}
		assert!(reading.poll_aged(Duration::ZERO, &noop));
		if let Some((_, rest)) = open {
			rest.finish_at(2).unwrap();
		}
		assert_eq!(read(&mut reading), None);
		assert!(!inner.weak().is_wanted());
	}
}

/// A switch asks the new copy for the newest group handed out from past the frames the
/// copies hold of it, never again from its first: the rest of one still arriving, and
/// nothing of a finished one. The reader reads the group on from the part the new copy
/// gets, every frame once.
#[test]
#[cfg(feature = "async")]
fn a_switch_resumes_the_newest_group_past_the_frames_held() {
	let routes = Producer::new();
	let track = logical(&routes);
	let a = copy();
	routes.serve(a.consume());
	let mut sub = history(&track);

	let mut open = a.create_empty(group::Info { start: 0 }).unwrap();
	open.write_frame(Frame::new(ts(0), b"a".as_ref())).unwrap();
	open.write_frame(Frame::new(ts(1), b"b".as_ref())).unwrap();
	let mut reading = recv(&mut sub);
	assert_eq!(read(&mut reading), Some(b"a".to_vec()));

	let b = copy();
	routes.serve(b.consume());
	assert_eq!(read(&mut reading), Some(b"b".to_vec()));
	let asked = b.subscription().expect("subscribed");
	assert_eq!(asked.start(), Some(0));
	assert_eq!(asked.resume, Some(Position::new(0, 2)), "past the two frames held");

	// The new copy gets only the rest, and the reader reads on from it.
	let mut rest = b.create_empty(group::Info { start: 0 }).unwrap();
	rest.start_at(2).unwrap();
	rest.write_frame(Frame::new(ts(2), b"c".as_ref())).unwrap();
	rest.finish().unwrap();
	assert_eq!(read(&mut reading), Some(b"c".to_vec()));
	assert_eq!(read(&mut reading), None);
	assert!(sub.recv_group().now_or_never().is_none(), "handed out twice");

	// A finished group is resumed past its every frame, so none of it is sent again.
	write(&b, 1);
	assert_eq!(recv(&mut sub).start, 1);
	let c = copy();
	routes.serve(c.consume());
	assert_eq!(c.subscription().expect("subscribed").resume, Some(Position::new(1, 1)));

	// A reader yet to read the boundary group resumes past the frames held all the same:
	// the copy holding them is capped there, and lends them to the new one.
	let routes = Producer::new();
	let front = logical(&routes);
	let a = copy();
	routes.serve(a.consume());
	let mut first = subscribe(&front, HOUR);
	let mut second = subscribe(&front, HOUR);
	write(&a, 5);
	assert_eq!(recv(&mut first).start, 5);
	let demand = front.weak().subscription().unwrap().0;
	assert_eq!(routes.subscription(demand.clone(), 2).resume, Some(Position::new(5, 1)));
	assert_eq!(recv(&mut second).start, 5);
	assert_eq!(routes.subscription(demand, 2).resume, Some(Position::new(5, 1)));
}

/// A switch caps the copy it replaces at the frame the new one resumes the boundary group
/// at, so the old route stops sending it there, and the reader still reads each frame once:
/// one already in flight on the old route, then the rest from the new one.
#[test]
#[cfg(feature = "async")]
fn a_switch_caps_the_replaced_copy_at_the_frame_the_new_one_resumes() {
	let routes = Producer::new();
	let track = logical(&routes);
	let a = copy();
	routes.serve(a.consume());
	let mut sub = subscribe(&track, Duration::from_secs(10));

	let mut old = a.create_empty(group::Info { start: 0 }).unwrap();
	old.write_frame(Frame::new(ts(0), b"a".as_ref())).unwrap();
	old.write_frame(Frame::new(ts(1), b"b".as_ref())).unwrap();
	let mut reading = recv(&mut sub);
	assert_eq!(read(&mut reading), Some(b"a".to_vec()));
	assert_eq!(
		a.subscription().expect("subscribed").cap,
		None,
		"a serving copy is uncapped"
	);

	let b = copy();
	routes.serve(b.consume());
	assert_eq!(read(&mut reading), Some(b"b".to_vec()));
	assert_eq!(b.subscription().expect("subscribed").resume, Some(Position::new(0, 2)));
	let capped = a.subscription().expect("still subscribed");
	assert_eq!(
		capped.cap,
		Some(Position::new(0, 2)),
		"stopped where the new copy resumes"
	);
	assert!(
		capped.ranges.iter().all(|range| range.end == Some(0)),
		"{:?}",
		capped.ranges
	);

	// A frame already in flight on the old route lands there, and the rest on the new one.
	old.write_frame(Frame::new(ts(2), b"c".as_ref())).unwrap();
	let mut rest = b.create_empty(group::Info { start: 0 }).unwrap();
	rest.start_at(2).unwrap();
	rest.write_frame(Frame::new(ts(2), b"c".as_ref())).unwrap();
	rest.write_frame(Frame::new(ts(3), b"d".as_ref())).unwrap();
	rest.finish().unwrap();
	assert_eq!(read(&mut reading), Some(b"c".to_vec()));
	// The old route never finishes the group, which it stopped: the read moves on.
	assert_eq!(read(&mut reading), Some(b"d".to_vec()));
	assert_eq!(read(&mut reading), None);
	assert!(sub.recv_group().now_or_never().is_none(), "handed out twice");

	// A copy returning to serve drops its cap, and the one it replaces takes it.
	let routes = Producer::new();
	let track = logical(&routes);
	let a = copy();
	routes.serve(a.consume());
	let mut sub = subscribe(&track, HOUR);
	let mut old = a.create_empty(group::Info { start: 0 }).unwrap();
	old.write_frame(Frame::new(ts(0), b"a".as_ref())).unwrap();
	let mut reading = recv(&mut sub);
	let b = copy();
	routes.serve(b.consume());
	assert_eq!(a.subscription().unwrap().cap, Some(Position::new(0, 1)));
	routes.serve(a.consume());
	assert_eq!(a.subscription().unwrap().cap, None, "serving again");
	assert_eq!(b.subscription().unwrap().cap, None, "b holds none of the group's head");
	assert_eq!(read(&mut reading), Some(b"a".to_vec()));
}

/// A later switch at the same boundary only narrows a replaced copy's cap: a frame that
/// landed on it since leaves the cap where it was, and a head first held since stops a copy
/// asked for the group whole.
#[test]
#[cfg(feature = "async")]
fn a_later_switch_only_narrows_a_replaced_copys_cap() {
	let routes = Producer::new();
	let track = logical(&routes);
	let a = copy();
	routes.serve(a.consume());
	let mut sub = subscribe(&track, HOUR);
	let mut old = a.create_empty(group::Info { start: 0 }).unwrap();
	old.write_frame(Frame::new(ts(0), b"a".as_ref())).unwrap();
	old.write_frame(Frame::new(ts(1), b"b".as_ref())).unwrap();
	let mut reading = recv(&mut sub);
	assert_eq!(read(&mut reading), Some(b"a".to_vec()));
	let b = copy();
	routes.serve(b.consume());
	assert_eq!(a.subscription().unwrap().cap, Some(Position::new(0, 2)));
	// In flight on the old route, so the next copy resumes past it.
	old.write_frame(Frame::new(ts(2), b"c".as_ref())).unwrap();
	let c = copy();
	routes.serve(c.consume());
	assert_eq!(c.subscription().unwrap().resume, Some(Position::new(0, 3)));
	assert_eq!(b.subscription().unwrap().cap, Some(Position::new(0, 3)));
	assert_eq!(
		a.subscription().unwrap().cap,
		Some(Position::new(0, 2)),
		"never widened"
	);

	// The group lands on the first route without its head, so it is capped whole.
	let routes = Producer::new();
	let track = logical(&routes);
	let a = copy();
	routes.serve(a.consume());
	let mut sub = subscribe(&track, HOUR);
	let track::Received::Group(mut tail) = a.create_group_at(group::Info { start: 0 }, 1, 0..0).unwrap() else {
		panic!("nothing else holds the group");
	};
	tail.write_frame(Frame::new(ts(1), b"b".as_ref())).unwrap();
	let _reading = recv(&mut sub);
	let b = copy();
	routes.serve(b.consume());
	assert_eq!(b.subscription().unwrap().resume, None);
	assert_eq!(a.subscription().unwrap().cap, None, "the group whole");
	let mut whole = b.create_empty(group::Info { start: 0 }).unwrap();
	whole.write_frame(Frame::new(ts(0), b"a".as_ref())).unwrap();
	whole.write_frame(Frame::new(ts(1), b"b".as_ref())).unwrap();
	let c = copy();
	routes.serve(c.consume());
	assert_eq!(c.subscription().unwrap().resume, Some(Position::new(0, 2)));
	assert_eq!(
		a.subscription().unwrap().cap,
		Some(Position::new(0, 2)),
		"stopped where the next copy resumes"
	);
}

/// A copy asked past the frames a reader held of a group adopts them once the rest lands,
/// so a reader joining after the copy that held them is gone reads the group whole.
#[test]
#[cfg(feature = "async")]
fn a_resumed_copy_holds_the_group_whole_for_a_later_reader() {
	let routes = Producer::new();
	let track = logical(&routes);
	let a = copy();
	routes.serve(a.consume());
	let mut holder = subscribe(&track, HOUR);
	write(&a, 0);
	assert_eq!(recv(&mut holder).start, 0);

	let b = copy();
	routes.serve(b.consume());
	assert_eq!(b.subscription().unwrap().resume, Some(Position::new(0, 1)));
	// As a session receives it, partway through. The holder never polls again, so the
	// copy takes the head on arrival, not from the holder's reads.
	let track::Received::Group(rest) = b.create_group_at(group::Info { start: 0 }, 1, 0..0).unwrap() else {
		panic!("nothing else holds the group");
	};
	rest.finish().unwrap();
	drop(a);

	let mut late = subscribe(&track, HOUR);
	let mut group = recv(&mut late);
	assert_eq!(group.start, 0);
	assert_eq!(read(&mut group), Some(b"x".to_vec()));
	assert_eq!(read(&mut group), None);
}

/// The subscription an origin opens on a new copy before serving it, which it then holds
/// for the readers, lends the head it resumes past, as a reader's own does.
/// Otherwise a reader moving on before the switch lends the next group's head instead,
/// and the copy caches the group the query resumed without its head.
#[test]
#[cfg(feature = "async")]
fn a_query_resuming_a_new_copy_lends_it_the_head() {
	let routes = Producer::new();
	let track = logical(&routes);
	let a = copy();
	routes.serve(a.consume());
	let mut holder = subscribe(&track, HOUR);
	write(&a, 0);
	assert_eq!(recv(&mut holder).start, 0);

	let b = copy();
	let (demand, subscribers) = track.weak().subscription().unwrap();
	let _held = routes.subscribe(&b.consume(), demand, subscribers);
	assert_eq!(b.subscription().unwrap().resume, Some(Position::new(0, 1)));
	write(&a, 1);
	assert_eq!(recv(&mut holder).start, 1);
	routes.serve(b.consume());

	for key in [0, 1] {
		let track::Received::Group(rest) = b.create_group_at(group::Info { start: key }, 1, 0..0).unwrap() else {
			panic!("nothing else holds group {key}");
		};
		rest.finish().unwrap();
		let cached = b.consume().peek_group(key).expect("cached");
		assert_eq!(cached.first_frame(), 0, "group {key} is whole once visible");
	}
}

/// Routes that close without concluding read like a conclusion: a reader stalled
/// mid-group parks on the copy it is reading rather than polling the closed routes
/// forever, and finishes the group from that copy.
#[kio::test]
async fn a_stalled_group_parks_when_the_routes_close() {
	let routes = Producer::new();
	let logical = logical(&routes);
	let a = copy();
	routes.serve(a.consume());
	let mut sub = subscribe(&logical, Duration::from_secs(10));

	let mut open = a.create_empty(group::Info { start: 0 }).unwrap();
	open.write_frame(Frame::new(ts(0), b"a".as_ref())).unwrap();
	let mut reading = recv(&mut sub);
	assert_eq!(read(&mut reading), Some(b"a".to_vec()));

	drop(routes);
	assert!(reading.poll_read_frame(&kio::Waiter::noop()).is_pending());

	open.write_frame(Frame::new(ts(1), b"b".as_ref())).unwrap();
	assert_eq!(read(&mut reading), Some(b"b".to_vec()));
	open.finish().unwrap();
	assert_eq!(read(&mut reading), None);
}

/// A slice that inflates to other than its declared size fails a plain read of the
/// logical track, instead of resuming it from the copy that failed, forever.
#[test]
#[cfg(feature = "async")]
fn a_malformed_compressed_frame_fails_the_read() {
	let info = crate::track::Info::timed().with_compression(crate::track::Compression::Deflate);
	let routes = Producer::new();
	let logical =
		track::RouteRequest::new(Arc::new(broadcast::Info::default()), "video", routes.consume()).accept(info.clone());
	let a = track::Producer::new(Arc::new(broadcast::Info::default()), "video", info);
	routes.serve(a.consume());
	let mut sub = subscribe(&logical, Duration::from_secs(10));
	let frame = || bytes::Bytes::from("z".repeat(64));

	let mut group = a.create_empty(group::Info { start: 0 }).unwrap();
	group.write_frame(Frame::new(ts(0), frame())).unwrap();
	let slice = super::super::flate::Encoder::new().frame(&frame());
	let header = crate::model::frame::Header {
		info: crate::model::frame::Info {
			size: slice.len() as u64,
			timestamp: ts(1),
		},
		fields: None,
		inflated: Some(frame().len() as u64 + 1),
	};
	let mut corrupt = group.create_object(header).unwrap();
	corrupt.write(slice).unwrap();
	let group = corrupt.finish().unwrap();
	group.finish().unwrap();

	let mut reading = recv(&mut sub);
	assert_eq!(read(&mut reading), Some(frame().to_vec()));
	let res = reading.read_frame().now_or_never().expect("a result");
	assert!(matches!(res, Err(Error::WrongSize)), "{res:?}");
}

/// Once the failed route's compressed head is reclaimed, a replacement holding only the
/// rest cannot be inflated, so the plain read fails with the route's error.
#[test]
#[cfg(feature = "async")]
fn a_compressed_group_without_its_head_fails_the_read() {
	let pool = crate::cache::Pool::new(crate::cache::Config::default().with_capacity(1 << 40));
	let broadcast = Arc::new(broadcast::Info {
		pool: pool.clone(),
		..Default::default()
	});
	let info = crate::track::Info::timed().with_compression(crate::track::Compression::Deflate);
	let routes = Producer::new();
	let logical = track::RouteRequest::new(broadcast.clone(), "video", routes.consume()).accept(info.clone());
	let a = track::Producer::new(broadcast.clone(), "video", info.clone());
	routes.serve(a.consume());
	let mut sub = subscribe(&logical, Duration::from_secs(10));
	let frame = || bytes::Bytes::from("z".repeat(64));

	let mut open = a.create_empty(group::Info { start: 0 }).unwrap();
	open.write_frame(Frame::new(ts(0), frame())).unwrap();
	let mut reading = recv(&mut sub);
	assert_eq!(read(&mut reading), Some(frame().to_vec()));
	let handoff = open.consume().handoff();
	open.handle().abort(Error::Dropped).unwrap();
	drop(a);

	let b = track::Producer::new(broadcast.clone(), "video", info.clone());
	let dynamic = b.requests();
	routes.serve(b.consume());
	assert!(reading.read_frame().now_or_never().is_none());
	let request = dynamic.requested_fill_group().now_or_never().unwrap().unwrap();
	assert_eq!(request.frame_start(), 1);

	// Shrink the pool so the next write reclaims the held head.
	let other = track::Producer::new(broadcast, "other", crate::track::Info::timed());
	pool.resize(pool.used().saturating_sub(1));
	let mut filler = other.append_next().unwrap();
	filler.write_frame(Frame::new(ts(0), frame())).unwrap();
	filler.finish().unwrap();
	assert!(handoff.head().is_none(), "the shrink reclaimed the head");

	let mut rest = request.accept(None).unwrap().expect("a fresh group");
	rest.write_frame(Frame::new(ts(1), frame())).unwrap();
	rest.finish().unwrap();
	let res = reading.read_frame().now_or_never().expect("fails instead of spinning");
	assert!(matches!(res, Err(Error::Dropped)), "{res:?}");
}

/// A resumed group that the serving route gives up or aborts ends with that route's
/// error, even with no successor or later writes and its fetch still unanswered.
#[test]
#[cfg(feature = "async")]
fn a_resumed_group_ends_with_the_serving_routes_verdict() {
	for (fails, abort) in [(false, false), (true, false), (false, true), (true, true)] {
		let routes = Producer::new();
		let logical = logical(&routes);
		let a = copy();
		routes.serve(a.consume());
		let mut sub = subscribe(&logical, Duration::from_secs(10));

		let mut open = a.create_empty(group::Info { start: 0 }).unwrap();
		open.write_frame(Frame::new(ts(0), b"a".as_ref())).unwrap();
		let mut reading = recv(&mut sub);
		assert_eq!(read(&mut reading), Some(b"a".to_vec()));
		if fails {
			a.clone().abort(Error::Dropped).unwrap();
		}

		let b = copy();
		let dynamic = b.requests();
		routes.serve(b.consume());
		assert!(reading.read_frame().now_or_never().is_none(), "fails={fails}");
		let _pending = dynamic
			.requested_fill()
			.now_or_never()
			.unwrap()
			.unwrap()
			.expect("a live track");

		// A track keeps its abort's code; a group dropped is simply not found.
		let want = match abort {
			true => {
				b.abort(Error::Stream(StreamError::App(5))).unwrap();
				StreamError::App(5)
			}
			false => {
				b.drop_groups(0..1);
				StreamError::NotFound
			}
		};
		let res = reading.read_frame().now_or_never();
		assert!(
			matches!(&res, Some(Err(Error::Stream(err))) if *err == want),
			"fails={fails}, abort={abort}: {res:?}"
		);
	}
}

/// A fetch the serving route already answered continues the group, even when that route
/// aborts before the reader polls again. Asked of the route whose copy failed, the answer
/// arrives only through the fetch, not that copy's subscription.
#[test]
#[cfg(feature = "async")]
fn an_answered_fetch_outlives_the_serving_routes_abort() {
	let routes = Producer::new();
	let logical = logical(&routes);
	let a = copy();
	let dynamic = a.requests();
	routes.serve(a.consume());
	let mut sub = subscribe(&logical, Duration::from_secs(10));

	let mut open = a.create_empty(group::Info { start: 0 }).unwrap();
	open.write_frame(Frame::new(ts(0), b"a".as_ref())).unwrap();
	let mut reading = recv(&mut sub);
	assert_eq!(read(&mut reading), Some(b"a".to_vec()));
	open.handle().abort(Error::Dropped).unwrap();
	assert!(reading.read_frame().now_or_never().is_none());

	let request = dynamic.requested_fill_group().now_or_never().unwrap().unwrap();
	assert_eq!((request.key(), request.frame_start()), (0, 1));
	let mut rest = request.accept(None).unwrap().expect("a fresh group");
	rest.write_frame(Frame::new(ts(1), b"b".as_ref())).unwrap();
	rest.finish().unwrap();
	a.abort(Error::Stream(StreamError::App(5))).unwrap();

	assert_eq!(read(&mut reading), Some(b"b".to_vec()));
	assert_eq!(read(&mut reading), None);
}

/// A group whose copy fails after the front let go of it, with no route left to come, ends
/// with that failure.
#[test]
#[cfg(feature = "async")]
fn a_failed_group_ends_once_no_route_will_serve_it() {
	let routes = Producer::new();
	let logical = logical(&routes);
	let a = copy();
	routes.serve(a.consume());
	let mut sub = subscribe(&logical, Duration::from_secs(10));
	let mut open = a.create_empty(group::Info { start: 0 }).unwrap();
	open.write_frame(Frame::new(ts(0), b"a".as_ref())).unwrap();
	let mut reading = recv(&mut sub);
	assert_eq!(read(&mut reading), Some(b"a".to_vec()));
	routes.release();
	open.handle().abort(Error::Dropped).unwrap();
	let res = reading.read_frame().now_or_never().map(|res| res.err());
	assert!(matches!(res, Some(Some(Error::Dropped))), "{res:?}");
}

/// A failed group's own route refusing the rest ends it with that refusal, unless the
/// refusal is itself a route failure: then it waits for the next route.
#[test]
#[cfg(feature = "async")]
fn a_refused_fetch_of_the_rest_ends_a_failed_group_only_with_a_verdict() {
	for verdict in [true, false] {
		let routes = Producer::new();
		let logical = logical(&routes);
		let a = copy();
		let dynamic = a.requests();
		routes.serve(a.consume());
		let mut sub = subscribe(&logical, Duration::from_secs(10));
		let mut open = a.create_empty(group::Info { start: 0 }).unwrap();
		open.write_frame(Frame::new(ts(0), b"a".as_ref())).unwrap();
		let mut reading = recv(&mut sub);
		assert_eq!(read(&mut reading), Some(b"a".to_vec()));
		open.handle().abort(Error::Dropped).unwrap();
		assert!(reading.read_frame().now_or_never().is_none());
		let request = dynamic.requested_fill_group().now_or_never().unwrap().unwrap();
		request.reject(if verdict {
			Error::Stream(StreamError::NotFound)
		} else {
			Error::Dropped
		});
		let res = reading.read_frame().now_or_never().map(|res| res.err());
		if verdict {
			assert!(
				matches!(res, Some(Some(Error::Stream(StreamError::NotFound)))),
				"{res:?}"
			);
			continue;
		}
		assert!(res.is_none(), "{res:?}");
		assert!(reading.read_frame().now_or_never().is_none(), "still waiting");

		let b = copy();
		let mut whole = b.create_empty(group::Info { start: 0 }).unwrap();
		whole.write_frame(Frame::new(ts(0), b"a".as_ref())).unwrap();
		whole.write_frame(Frame::new(ts(1), b"b".as_ref())).unwrap();
		whole.finish().unwrap();
		routes.serve(b.consume());
		assert_eq!(read(&mut reading), Some(b"b".to_vec()));
	}
}

/// A read stalled on a replaced copy ends once the serving route finished the track and refused
/// the rest, but one that failed instead gives no verdict: a third route, staged meanwhile, still
/// continues the group (moq-dev/moq#14238).
#[test]
#[cfg(feature = "async")]
fn a_stalled_group_ends_with_its_finished_route_but_outlives_a_failed_one() {
	for finished in [true, false] {
		let routes = Producer::new();
		let logical = logical(&routes);
		let a = copy();
		routes.serve(a.consume());
		let mut sub = subscribe(&logical, Duration::from_secs(10));
		let mut open = a.create_empty(group::Info { start: 0 }).unwrap();
		open.write_frame(Frame::new(ts(0), b"a".as_ref())).unwrap();
		let mut reading = recv(&mut sub);
		assert_eq!(read(&mut reading), Some(b"a".to_vec()));

		let b = copy();
		let requests = b.requests();
		let reset = b.create_empty(group::Info { start: 0 }).unwrap();
		reset.handle().abort(Error::Stream(StreamError::Cancel)).unwrap();
		routes.serve(b.consume());
		assert!(reading.read_frame().now_or_never().is_none(), "asked for the rest");
		let request = requests.requested_fill_group().now_or_never().unwrap().unwrap();
		request.reject(Error::Stream(StreamError::NotFound));
		assert!(reading.read_frame().now_or_never().is_none(), "the track may go on");

		let c = copy();
		let staged = routes.stage(c.consume());
		if finished {
			let _finished = b.finish().unwrap();
			let res = reading.read_frame().now_or_never().map(|res| res.err());
			assert!(
				matches!(res, Some(Some(Error::Stream(StreamError::NotFound)))),
				"{res:?}"
			);
			continue;
		}
		drop((requests, b));
		let res = reading.read_frame().now_or_never();
		assert!(res.is_none(), "the staged route may hold the rest: {res:?}");

		let mut whole = c.create_empty(group::Info { start: 0 }).unwrap();
		whole.write_frame(Frame::new(ts(0), b"a".as_ref())).unwrap();
		whole.write_frame(Frame::new(ts(1), b"b".as_ref())).unwrap();
		whole.finish().unwrap();
		routes.splice(c.consume(), staged);
		assert_eq!(read(&mut reading), Some(b"b".to_vec()));
		assert_eq!(read(&mut reading), None);
	}
}

/// A group below where the route that took over starts is still the replaced copy's to finish: that
/// route finishing the track and refusing the group says nothing of what is in flight there.
#[test]
#[cfg(feature = "async")]
fn a_stalled_group_below_its_finished_route_reads_on_from_the_replaced_one() {
	let routes = Producer::new();
	let logical = logical(&routes);
	let a = copy();
	routes.serve(a.consume());
	let mut sub = subscribe(&logical, Duration::from_secs(10));
	let mut open = a.create_empty(group::Info { start: 0 }).unwrap();
	open.write_frame(Frame::new(ts(0), b"a".as_ref())).unwrap();
	let mut reading = recv(&mut sub);
	assert_eq!(read(&mut reading), Some(b"a".to_vec()));
	let _newer = a.create_empty(group::Info { start: 1 }).unwrap();

	let b = copy();
	let requests = b.requests();
	routes.serve(b.consume());
	assert!(reading.read_frame().now_or_never().is_none(), "asked for the rest");
	let request = requests.requested_fill_group().now_or_never().unwrap().unwrap();
	request.reject(Error::Stream(StreamError::NotFound));
	b.create_empty(group::Info { start: 1 }).unwrap().finish().unwrap();
	// Gone, as a publisher that leaves, so nothing more lands there.
	drop((b.finish().unwrap(), requests));
	let res = reading.read_frame().now_or_never();
	assert!(res.is_none(), "the replaced route still delivers it: {res:?}");

	open.write_frame(Frame::new(ts(0), b"b".as_ref())).unwrap();
	assert_eq!(read(&mut reading), Some(b"b".to_vec()));
	// Whole, as a copy received with its GROUP_END is.
	open.finish_at(1).unwrap();
	assert_eq!(read(&mut reading), None);
}

/// A copy whose route became unroutable waits for another route rather than asking its own
/// again, which could only replace the withdrawal's cause with a refusal. It keeps that
/// cause once no route will come.
#[test]
#[cfg(feature = "async")]
fn an_unroutable_group_waits_for_another_route() {
	for (fetched, concluded) in [(false, false), (true, false), (false, true), (true, true)] {
		let routes = Producer::new();
		let logical = logical(&routes);
		let a = copy();
		let dynamic = a.requests();
		routes.serve(a.consume());
		let mut sub = subscribe(&logical, Duration::from_secs(10));

		let mut open = a.create_empty(group::Info { start: 0 }).unwrap();
		open.write_frame(Frame::new(ts(0), b"a".as_ref())).unwrap();
		let mut reading = if fetched {
			logical.consume().fetch_group(0, None).now_or_never().unwrap().unwrap()
		} else {
			recv(&mut sub)
		};
		assert_eq!(read(&mut reading), Some(b"a".to_vec()));
		open.handle().abort(Error::Stream(StreamError::Unroutable)).unwrap();
		assert!(reading.read_frame().now_or_never().is_none(), "fetched={fetched}");

		// The route still serves the track but no longer holds the group: it would refuse.
		if let Some(request) = dynamic.requested_fill_group().now_or_never() {
			request.unwrap().reject(Error::Stream(StreamError::NotFound));
		}
		let res = reading.read_frame().now_or_never();
		assert!(res.is_none(), "fetched={fetched}: {res:?}");

		if concluded {
			drop(routes);
			let res = reading.read_frame().now_or_never();
			assert!(
				matches!(res, Some(Err(Error::Stream(StreamError::Unroutable)))),
				"fetched={fetched}: {res:?}"
			);
			continue;
		}

		// Another route holds it: the group continues there.
		let b = copy();
		let mut whole = b.create_empty(group::Info { start: 0 }).unwrap();
		whole.write_frame(Frame::new(ts(0), b"a".as_ref())).unwrap();
		whole.write_frame(Frame::new(ts(1), b"b".as_ref())).unwrap();
		whole.finish().unwrap();
		routes.serve(b.consume());
		assert_eq!(read(&mut reading), Some(b"b".to_vec()), "fetched={fetched}");
		assert_eq!(read(&mut reading), None, "fetched={fetched}");
	}
}

/// A subscribed group cut by one route after another continues from the third once that route
/// gets its content back: a refusal that may pass waits for news of the route, which neither
/// replaces the copy nor wakes anything else.
#[test]
#[cfg(feature = "async")]
fn a_group_cut_twice_asks_the_third_route_again_on_news() {
	for refusal in [Error::Stream(StreamError::Unroutable), Error::IdleTimeout] {
		let routes = Producer::new();
		let logical = logical(&routes);
		let a = copy();
		routes.serve(a.consume());
		let all = track::Range::ALL.with_order(track::Order::Ascending);
		let all = Subscription::default().with_ranges([all]);
		let sub = logical.consume().subscribe(all).now_or_never().unwrap().unwrap();
		let mut ordered = sub.ordered();
		let mut open = a.create_empty(group::Info { start: 0 }).unwrap();
		open.write_frame(Frame::new(ts(0), b"a".as_ref())).unwrap();
		let Poll::Ready(Ok(Some(track::Item::Group(mut reading)))) = ordered.poll_next_item(&kio::Waiter::noop())
		else {
			panic!("the group")
		};
		assert_eq!(read(&mut reading), Some(b"a".to_vec()));
		open.handle().abort(Error::Stream(StreamError::Unroutable)).unwrap();

		let b = copy();
		let mut rest = b.create_empty(group::Info { start: 0 }).unwrap();
		rest.start_at(1).unwrap();
		rest.write_frame(Frame::new(ts(1), b"b".as_ref())).unwrap();
		routes.serve(b.consume());
		assert_eq!(read(&mut reading), Some(b"b".to_vec()));
		rest.handle().abort(Error::Stream(StreamError::Unroutable)).unwrap();

		let c = copy();
		let requests = c.requests();
		routes.serve(c.consume());
		let wake = Arc::new(Wake::default());
		let waker = wake.clone().into();
		let mut cx = std::task::Context::from_waker(&waker);
		{
			let mut next = std::pin::pin!(reading.read_frame());
			assert!(next.as_mut().poll(&mut cx).is_pending());
			let request = requests.requested_fill_group().now_or_never().unwrap().unwrap();
			assert_eq!((request.key(), request.frame_start()), (0, 2));
			request.reject(refusal.clone());
			assert!(next.as_mut().poll(&mut cx).is_pending(), "{refusal:?}");
			assert!(requests.requested_fill_group().now_or_never().is_none(), "no news yet");

			wake.0.store(false, std::sync::atomic::Ordering::Relaxed);
			routes.news();
			assert!(wake.0.load(std::sync::atomic::Ordering::Relaxed), "{refusal:?}");
			assert!(next.as_mut().poll(&mut cx).is_pending());
			let request = requests
				.requested_fill_group()
				.now_or_never()
				.unwrap_or_else(|| panic!("{refusal:?}: asked again on news"))
				.unwrap();
			let mut rest = request.accept(None).unwrap().expect("a fresh group");
			rest.write_frame(Frame::new(ts(2), b"c".as_ref())).unwrap();
			rest.finish().unwrap();
			let Poll::Ready(frame) = next.as_mut().poll(&mut cx) else {
				panic!("{refusal:?}: the rest")
			};
			assert_eq!(&frame.unwrap().unwrap().payload[..], b"c");
		}
		assert_eq!(read(&mut reading), None);
	}
}

/// A group its route evicts while the subscription lives on is asked for again each time that
/// route has news, however often it was still between routes, which costs no attempt. News from
/// before the loss counts too: it may have overtaken the reset.
#[test]
#[cfg(feature = "async")]
fn an_evicted_group_asks_its_route_again_on_news() {
	for (fetched, reset, staged) in [
		(false, StreamError::TooFarBehind, false),
		(true, StreamError::TooFarBehind, false),
		(false, StreamError::Unroutable, false),
		// The news came while the copy's info was in flight, after the route was asked.
		(false, StreamError::Unroutable, true),
	] {
		let routes = Producer::new();
		let logical = logical(&routes);
		let a = copy();
		let requests = a.requests();
		if staged {
			let asked = routes.stage(a.consume());
			routes.news();
			routes.splice(a.consume(), asked);
		} else {
			routes.serve(a.consume());
		}
		let mut sub = history(&logical);
		let mut open = a.create_empty(group::Info { start: 0 }).unwrap();
		open.write_frame(Frame::new(ts(0), b"a".as_ref())).unwrap();
		if reset == StreamError::Unroutable && !staged {
			routes.news();
		}
		let mut reading = match fetched {
			true => logical.consume().fetch_group(0, None).now_or_never().unwrap().unwrap(),
			false => recv(&mut sub),
		};
		assert_eq!(read(&mut reading), Some(b"a".to_vec()));
		open.handle().abort(Error::Stream(reset.clone())).unwrap();
		assert!(reading.read_frame().now_or_never().is_none());
		let ask = |context: &str| {
			let request = requests.requested_fill_group().now_or_never();
			request
				.unwrap_or_else(|| panic!("fetched={fetched}, {reset:?}, staged={staged}: {context}"))
				.unwrap()
		};
		for _ in 0..4 {
			ask("asked").reject(Error::Stream(StreamError::Unroutable));
			let res = reading.read_frame().now_or_never();
			assert!(res.is_none(), "fetched={fetched}, {reset:?}, staged={staged}: {res:?}");
			assert!(requests.requested_fill_group().now_or_never().is_none(), "no news yet");
			routes.news();
			assert!(reading.read_frame().now_or_never().is_none());
		}
		let mut rest = ask("asked on the last news").accept(None).unwrap().expect("a group");
		rest.write_frame(Frame::new(ts(1), b"b".as_ref())).unwrap();
		rest.finish().unwrap();
		assert_eq!(read(&mut reading), Some(b"b".to_vec()));
		assert_eq!(read(&mut reading), None);
	}
}

/// A request that fails on a route still serving is no loss of that route, so no news follows:
/// it is asked once more at once, and failing again is the route's verdict.
#[test]
#[cfg(feature = "async")]
fn a_request_failing_on_a_serving_route_is_asked_once_more() {
	for (fetched, recovers) in [(false, false), (true, false), (false, true), (true, true)] {
		let routes = Producer::new();
		let logical = logical(&routes);
		let a = copy();
		let requests = a.requests();
		routes.serve(a.consume());
		let mut sub = history(&logical);
		let mut open = a.create_empty(group::Info { start: 0 }).unwrap();
		open.write_frame(Frame::new(ts(0), b"a".as_ref())).unwrap();
		let mut reading = match fetched {
			true => logical.consume().fetch_group(0, None).now_or_never().unwrap().unwrap(),
			false => recv(&mut sub),
		};
		assert_eq!(read(&mut reading), Some(b"a".to_vec()));
		open.handle().abort(Error::Stream(StreamError::TooFarBehind)).unwrap();
		assert!(reading.read_frame().now_or_never().is_none());
		let request = requests.requested_fill_group().now_or_never().unwrap().unwrap();
		request.reject(Error::Stream(StreamError::Internal));
		assert!(reading.read_frame().now_or_never().is_none(), "fetched={fetched}");
		let request = requests.requested_fill_group().now_or_never();
		let request = request.expect("asked once more").unwrap();
		if recovers {
			let mut rest = request.accept(None).unwrap().expect("a group");
			rest.write_frame(Frame::new(ts(1), b"b".as_ref())).unwrap();
			rest.finish().unwrap();
			assert_eq!(read(&mut reading), Some(b"b".to_vec()));
			assert_eq!(read(&mut reading), None);
			continue;
		}
		request.reject(Error::Stream(StreamError::Cancel));
		let res = reading.read_frame().now_or_never();
		assert!(
			matches!(res, Some(Err(Error::Stream(StreamError::Cancel)))),
			"fetched={fetched}: {res:?}"
		);
		assert!(
			requests.requested_fill_group().now_or_never().is_none(),
			"past the limit"
		);
	}
}

/// A failed group no front is left to move ends once the serving route refuses the rest
/// and its subscription will not deliver the group either, even when that refusal is a
/// delivery failure: no next route will come. It waits while the fetch is unanswered, or
/// while the subscription may still deliver the group.
#[test]
#[cfg(feature = "async")]
fn a_concluded_tracks_group_ends_once_the_serving_route_refuses_the_rest() {
	for dropped in [true, false] {
		let routes = Producer::new();
		let logical = logical(&routes);
		let a = copy();
		routes.serve(a.consume());
		let mut open = a.create_empty(group::Info { start: 0 }).unwrap();
		open.write_frame(Frame::new(ts(0), b"a".as_ref())).unwrap();
		let mut fetched = logical.consume().fetch_group(0, None).now_or_never().unwrap().unwrap();
		assert_eq!(read(&mut fetched), Some(b"a".to_vec()));

		let b = copy();
		let dynamic = b.requests();
		routes.serve(b.consume());
		if dropped {
			b.drop_groups(0..1);
		}
		routes.conclude();
		open.handle().abort(Error::Stream(StreamError::Cancel)).unwrap();
		if dropped {
			assert!(matches!(
				fetched.read_frame().now_or_never(),
				Some(Err(Error::Stream(StreamError::NotFound)))
			));
		} else {
			assert!(
				fetched.read_frame().now_or_never().is_none(),
				"dropped={dropped}: the fetch of the rest is unanswered"
			);
		}

		if !dropped {
			let request = dynamic.requested_fill_group().now_or_never().unwrap().unwrap();
			request.reject(Error::Stream(StreamError::Cancel));
			let res = fetched.read_frame().now_or_never();
			assert!(res.is_none(), "b's subscription may still deliver it: {res:?}");
		}
	}
}

/// A fetched group whose route dies after the front finished the track continues on the
/// copy the front serves next, and fails, rather than waiting, once the front concluded.
#[test]
#[cfg(feature = "async")]
fn a_finished_tracks_fetch_moves_off_a_dying_route() {
	for rerouted in [true, false] {
		let routes = Producer::new();
		let logical = logical(&routes);
		let a = copy();
		let dynamic = a.requests();
		routes.serve(a.consume());
		let mut open = a.create_empty(group::Info { start: 0 }).unwrap();
		open.write_frame(Frame::new(ts(0), b"a".as_ref())).unwrap();
		let _a = a.finish().unwrap();
		let mut fetched = logical.consume().fetch_group(0, None).now_or_never().unwrap().unwrap();
		assert_eq!(read(&mut fetched), Some(b"a".to_vec()));
		routes.end(Ok(()));

		// The route dies under the open group, and fails the fetch of the rest too.
		open.handle().abort(Error::Stream(StreamError::Cancel)).unwrap();
		assert!(fetched.read_frame().now_or_never().is_none(), "rerouted={rerouted}");
		let request = dynamic.requested_fill_group().now_or_never().unwrap().unwrap();
		request.reject(Error::IdleTimeout);
		assert!(fetched.read_frame().now_or_never().is_none(), "rerouted={rerouted}");

		if !rerouted {
			drop(routes);
			let res = fetched.read_frame().now_or_never();
			assert!(matches!(res, Some(Err(Error::Stream(StreamError::Cancel)))), "{res:?}");
			continue;
		}
		let b = copy();
		let mut whole = b.create_empty(group::Info { start: 0 }).unwrap();
		whole.write_frame(Frame::new(ts(0), b"a".as_ref())).unwrap();
		whole.write_frame(Frame::new(ts(1), b"b".as_ref())).unwrap();
		whole.finish().unwrap();
		routes.serve(b.consume());
		assert_eq!(read(&mut fetched), Some(b"b".to_vec()));
		assert_eq!(read(&mut fetched), None);
	}
}

/// A fetch limited to the first frames asks the next route for those left of them alone, and once
/// it has them, losing its route costs it nothing.
#[test]
#[cfg(feature = "async")]
fn a_limited_fetch_moves_routes_up_to_its_limit() {
	let routes = Producer::new();
	let logical = logical(&routes);
	let a = copy();
	routes.serve(a.consume());
	let mut open = a.create_empty(group::Info { start: 0 }).unwrap();
	open.write_frame(Frame::new(ts(0), b"a".as_ref())).unwrap();
	let limit = |limit| group::Fetch::default().with_frame_limit(std::num::NonZeroU64::new(limit));
	let fetch = |options| {
		logical
			.consume()
			.fetch_group(0, options)
			.now_or_never()
			.unwrap()
			.unwrap()
	};
	let mut one = fetch(limit(1));
	let mut two = fetch(limit(2));
	assert_eq!(read(&mut one), Some(b"a".to_vec()));
	assert_eq!(read(&mut two), Some(b"a".to_vec()));

	let b = copy();
	let requests = b.requests();
	routes.serve(b.consume());
	open.handle().abort(Error::Stream(StreamError::Cancel)).unwrap();
	assert_eq!(read(&mut one), None);
	assert!(two.read_frame().now_or_never().is_none());
	let request = requests.requested_fill_group().now_or_never().unwrap().unwrap();
	assert_eq!((request.frame_start(), request.frame_end()), (1, Some(2)));
	let mut rest = request.accept(None).unwrap().expect("a group");
	rest.write_frame(Frame::new(ts(1), b"b".as_ref())).unwrap();
	rest.finish().unwrap();
	assert_eq!(read(&mut two), Some(b"b".to_vec()));
	assert_eq!(read(&mut two), None);
	assert!(requests.requested_fill_group().now_or_never().is_none());
}

/// A fetch of a finished track goes to the copy it ended on, which caches what the
/// copy rerouted after the end does not, and to the rerouted copy only once that one
/// failed.
#[test]
#[cfg(feature = "async")]
fn a_finished_tracks_fetch_goes_to_its_last_copy_first() {
	let routes = Producer::new();
	let logical = logical(&routes);
	let a = copy();
	let dynamic = a.requests();
	routes.serve(a.consume());
	let mut group = a.create_empty(group::Info { start: 0 }).unwrap();
	group.write_frame(Frame::new(ts(0), b"a".as_ref())).unwrap();
	group.finish().unwrap();
	// Groups 1 and 2 are missing below the end: a fetch asks for them.
	a.create_empty(group::Info { start: 3 }).unwrap().finish().unwrap();
	let last = a.consume();
	let a = a.finish().unwrap();
	routes.end(Ok(()));

	let b = copy();
	let rerouted = b.requests();
	routes.serve(b.consume());
	assert!(routes.consume().serving().is_some_and(|copy| copy.same_channel(&last)));
	let mut fetched = logical.consume().fetch_group(0, None).now_or_never().unwrap().unwrap();
	assert_eq!(read(&mut fetched), Some(b"a".to_vec()));
	assert!(
		rerouted.requested_fill_group().now_or_never().is_none(),
		"the rerouted copy is not asked"
	);

	// The last copy failing a fetch, or failing outright, leaves it to the rerouted one,
	// even once no front is left to replace that.
	routes.conclude();
	let mut fetch = logical.consume().fetch_group(1, None);
	assert!((&mut fetch).now_or_never().is_none());
	let request = dynamic.requested_fill_group().now_or_never().unwrap().unwrap();
	request.reject(Error::Stream(StreamError::Cancel));
	assert!((&mut fetch).now_or_never().is_none());
	assert!(
		rerouted
			.requested_fill_group()
			.now_or_never()
			.is_some_and(|fill| fill.is_ok())
	);
	a.abort(Error::Stream(StreamError::Cancel)).unwrap();
	let mut fetch = logical.consume().fetch_group(2, None);
	assert!((&mut fetch).now_or_never().is_none());
	assert!(
		rerouted
			.requested_fill_group()
			.now_or_never()
			.is_some_and(|fill| fill.is_ok())
	);
}

/// A finished track answers from the copy it ended on until that copy loses its route,
/// and from the copy the front serves after the end from then on.
#[test]
fn a_finished_track_answers_from_its_last_copy_until_it_fails() {
	let routes = Producer::new();
	let a = copy();
	routes.serve(a.consume());
	routes.end(Ok(()));
	let b = copy();
	routes.serve(b.consume());
	let consumer = routes.consume();
	assert!(consumer.serving().is_some_and(|copy| copy.same_channel(&a.consume())));
	a.abort(Error::Stream(StreamError::Cancel)).unwrap();
	assert!(consumer.serving().is_some_and(|copy| copy.same_channel(&b.consume())));
}

/// A reader asked about the track's cache answers with what every copy of the identity
/// knows was skipped, a replaced copy's too, since no route will produce those groups; the
/// largest group is still the serving copy's.
#[test]
fn a_reader_answers_cache_queries_from_every_copy() {
	let routes = Producer::new();
	let a = copy();
	write(&a, 1);
	write(&a, 2);
	a.skip_groups(3..5);
	routes.serve(a.consume());
	let sub = routes.consume().subscribe(Subscription::default().into(), None);
	let b = copy();
	write(&b, 4);
	write(&b, 5);
	b.skip_groups(6..8);
	b.report_largest(Position::group(5), true);
	routes.serve(b.consume());
	assert_eq!(sub.reader().copies.len(), 2, "the read follows the route to b");

	assert_eq!(sub.skipped_below(5), 2, "the replaced copy knows 3 and 4 were skipped");
	assert!(sub.is_skipped(std::iter::once(6..=7)));
	assert!(
		sub.is_skipped(std::iter::once(3..=3)),
		"the replaced copy's skip of 3 counts"
	);
	assert!(!sub.is_skipped(std::iter::once(2..=3)), "group 2 exists");
	assert!(sub.largest_finished(Position::group(5)));
	assert!(!sub.largest_finished(Position::group(4)));
	let consumer = routes.consume();
	assert!(consumer.largest_finished(Position::group(5)));
	assert!(!consumer.largest_finished(Position::group(4)));
}

/// Every group handed out, then every skip the drop poll reports, lowest first.
fn drain_skips(sub: &mut track::Subscriber) -> Vec<std::ops::Range<u64>> {
	while let Poll::Ready(Ok(Some(_))) = sub.poll_recv_group(&kio::Waiter::noop()) {}
	let mut skips = Vec::new();
	while let Poll::Ready((run, hole)) = sub.poll_drop(&kio::Waiter::noop()) {
		if matches!(hole, track::Hole::Skip) {
			skips.push(run);
		}
	}
	skips.sort_by_key(|run| run.start);
	skips
}

/// A reader of every group the publisher kept, live from the oldest.
fn unlimited(logical: &track::RouteProducer) -> track::Subscriber {
	let subscription = Subscription::default().with_max(None);
	logical
		.consume()
		.subscribe(subscription)
		.now_or_never()
		.unwrap()
		.unwrap()
}

/// A route's copy received from a remote publisher, anchored to its wire.
fn wire_copy() -> track::Producer {
	let copy = received_copy();
	copy.anchored();
	copy
}

/// A reader that read a copy's groups around a skip that copy's publisher declared is told
/// of that skip after the front switched routes, as a reader of the copy alone is: a relay
/// serving it otherwise names those starts not found once the track ends.
#[test]
fn a_skip_on_a_replaced_copy_reaches_its_reader() {
	let routes = Producer::new();
	let logical = logical(&routes);
	let a = wire_copy();
	routes.serve(a.consume());
	let mut sub = unlimited(&logical);
	write(&a, 0);
	a.skip_groups(1..3);
	write(&a, 3);
	let mut b = wire_copy();
	write(&b, 3);
	b.skip_groups(4..6);
	write(&b, 6);
	routes.serve(b.consume());
	b.finish_at(Position::group(7)).unwrap();
	assert_eq!(drain_skips(&mut sub), [1..3, 4..6]);
}

#[test]
fn floor_skips_wake_the_remaining_reader() {
	let routes = Producer::new();
	let logical = logical(&routes);
	let a = wire_copy();
	routes.serve(a.consume());
	let mut first = unlimited(&logical);
	let mut other = unlimited(&logical);
	write(&a, 0);
	write(&a, 6);
	for reader in [&mut first, &mut other] {
		assert_eq!(drain(reader, false), [6, 0]);
	}
	let b = wire_copy();
	write(&b, 6);
	routes.serve(b.consume());
	b.skip_groups(1..3);
	for reader in [&mut first, &mut other] {
		assert!(matches!(reader.poll_drop(&fresh()), Poll::Ready((run, track::Hole::Skip)) if run == (1..3)));
	}
	drop(first);
	let wake = Arc::new(Wake::default());
	let waiter = kio::Waiter::new(wake.clone().into());
	assert!(other.poll_drop(&waiter).is_pending());
	wake.0.store(false, std::sync::atomic::Ordering::Relaxed);
	b.skip_groups(4..6);
	assert!(wake.0.load(std::sync::atomic::Ordering::Relaxed));
	assert!(matches!(other.poll_drop(&waiter), Poll::Ready((run, track::Hole::Skip)) if run == (4..6)));
}

#[test]
fn floor_skips_follow_the_larger_boundary() {
	let routes = Producer::new();
	let logical = logical(&routes);
	let a = wire_copy();
	routes.serve(a.consume());
	let mut high = unlimited(&logical);
	write(&a, 0);
	write(&a, 6);
	let held = recv(&mut high);
	let b = wire_copy();
	write(&b, 6);
	routes.serve(b.consume());
	let mut low = unlimited(&logical);
	drop(recv(&mut low));
	// Only the earlier reader still holds A, so the next switch splits at 10 and 6.
	write(&a, 10);
	let c = wire_copy();
	write(&c, 10);
	c.skip_groups(1..3);
	c.skip_groups(7..9);
	routes.serve(c.consume());
	assert!(matches!(low.poll_drop(&fresh()), Poll::Ready((run, track::Hole::Skip)) if run == (1..3)));
	assert!(matches!(high.poll_drop(&fresh()), Poll::Ready((run, track::Hole::Skip)) if run == (1..3)));
	assert!(matches!(high.poll_drop(&fresh()), Poll::Ready((run, track::Hole::Skip)) if run == (7..9)));
	drop(held);
}

#[test]
fn floor_skips_reach_a_promoted_fill() {
	let routes = Producer::new();
	let logical = logical(&routes);
	let a = wire_copy();
	routes.serve(a.consume());
	let mut sub = unlimited(&logical);
	write(&a, 0);
	write(&a, 6);
	assert_eq!(drain(&mut sub, false), [6, 0]);
	let b = wire_copy();
	write(&b, 6);
	routes.serve(b.consume());
	assert!(sub.poll_recv_group(&fresh()).is_pending());
	let c = wire_copy();
	write(&c, 7);
	routes.serve(c.consume());
	assert_eq!(drain(&mut sub, false), [7]);
	// B's serving copy drained. Its fill is still waiting for the gap below 6.
	routes.serve(b.consume());
	b.skip_groups(1..3);
	assert!(matches!(sub.poll_drop(&fresh()), Poll::Ready((run, track::Hole::Skip)) if run == (1..3)));
}

/// A skip the serving copy declared below the floor it was asked from reaches a reader still
/// owed those groups while it reads a group of the backfill under that floor: the copy's own
/// drop poll starts at its floor, and the backfill is let go of, keeping its skips, only
/// once that group is done.
#[test]
fn a_skip_below_the_serving_copys_floor_reaches_its_reader() {
	let routes = Producer::new();
	let logical = logical(&routes);
	let a = wire_copy();
	routes.serve(a.consume());
	let mut sub = unlimited(&logical);
	write(&a, 0);
	write(&a, 6);
	recv(&mut sub);
	let b = wire_copy();
	write(&b, 6);
	routes.serve(b.consume());
	b.skip_groups(1..3);
	write(&b, 3);
	b.skip_groups(4..6);
	let mut held = Vec::new();
	while let Poll::Ready(Ok(Some(group))) = sub.poll_recv_group(&kio::Waiter::noop()) {
		held.push(group);
	}
	assert!(
		held.iter().any(|group| group.start == 3),
		"the backfill's group is read"
	);
	let mut skips = Vec::new();
	while let Poll::Ready((run, hole)) = sub.poll_drop(&kio::Waiter::noop()) {
		if matches!(hole, track::Hole::Skip) {
			skips.push(run);
		}
	}
	skips.sort_by_key(|run| run.start);
	assert_eq!(skips, [1..3, 4..6]);

	// Releasing the backfill must not make every subsequent live skip consume the
	// logical track's skip budget. The serving subscription reports those directly.
	drop(held);
	write(&b, 0);
	drop(drain(&mut sub, false));
	b.skip_groups(7..9);
	assert!(matches!(sub.poll_drop(&fresh()), Poll::Ready((run, track::Hole::Skip)) if run == (7..9)));
	assert_eq!(routes.skips.hole_end(7), None);
}

/// As [`a_skip_below_the_serving_copys_floor_reaches_its_reader`], with the serving copy
/// another front's logical track: that front answers from its own serving copy.
#[test]
fn a_skip_below_a_nested_serving_fronts_floor_reaches_its_reader() {
	let routes = Producer::new();
	let logical = logical(&routes);
	let a = wire_copy();
	routes.serve(a.consume());
	let mut sub = unlimited(&logical);
	write(&a, 0);
	write(&a, 6);
	recv(&mut sub);
	let inner_routes = Producer::new();
	let inner = self::logical(&inner_routes);
	let b = wire_copy();
	inner_routes.serve(b.consume());
	write(&b, 6);
	routes.serve(inner.consume());
	b.skip_groups(1..3);
	write(&b, 3);
	b.skip_groups(4..6);
	let mut held = Vec::new();
	while let Poll::Ready(Ok(Some(group))) = sub.poll_recv_group(&kio::Waiter::noop()) {
		held.push(group);
	}
	assert!(
		held.iter().any(|group| group.start == 3),
		"the backfill's group is read"
	);
	let mut skips = Vec::new();
	while let Poll::Ready((run, hole)) = sub.poll_drop(&kio::Waiter::noop()) {
		if matches!(hole, track::Hole::Skip) {
			skips.push(run);
		}
	}
	skips.sort_by_key(|run| run.start);
	assert_eq!(skips, [1..3, 4..6]);
}

/// A replaced copy's skips count whole, not only under the cap the switch put on it, and
/// one it learns of after the switch counts once it is let go.
#[expect(clippy::single_range_in_vec_init, reason = "the skipped runs are a list, here one")]
#[test]
fn a_replaced_copys_skip_past_its_cap_reaches_its_reader() {
	let routes = Producer::new();
	let logical = logical(&routes);
	let a = wire_copy();
	routes.serve(a.consume());
	let mut sub = unlimited(&logical);
	write(&a, 0);
	let mut b = wire_copy();
	routes.serve(b.consume());
	a.skip_groups(1..4);
	write(&b, 4);
	b.finish_at(Position::group(5)).unwrap();
	assert_eq!(drain_skips(&mut sub), [1..4]);
}

/// A reader joining after a switch is told of the skips the copy before it declared, which
/// the copy it reads never heard of.
#[test]
fn a_reader_joining_after_a_switch_reports_the_replaced_copys_skips() {
	let routes = Producer::new();
	let logical = logical(&routes);
	let a = wire_copy();
	routes.serve(a.consume());
	let _first = unlimited(&logical);
	write(&a, 0);
	a.skip_groups(1..3);
	write(&a, 3);
	let mut b = wire_copy();
	write(&b, 3);
	write(&b, 4);
	routes.serve(b.consume());
	drop(a);
	let mut late = history(&logical);
	b.finish_at(Position::group(5)).unwrap();
	assert!(late.is_skipped(1..3));
	assert_eq!(late.skipped_below(3), 2);
	assert!(drain_skips(&mut late).contains(&(1..3)));
}

/// A copy that learned of a skip while parked keeps it once the front lets go of it, as a
/// source detaching does, so a reader returning on the next route is told of it.
#[test]
fn an_unparked_copy_keeps_its_skips() {
	let routes = Producer::new();
	let logical = logical(&routes);
	let a = wire_copy();
	routes.serve(a.consume());
	let first = unlimited(&logical);
	write(&a, 0);
	drop(first);
	routes.park();
	a.skip_groups(1..3);
	routes.unpark();
	drop(a);
	let mut b = wire_copy();
	write(&b, 3);
	routes.serve(b.consume());
	let mut late = history(&logical);
	b.finish_at(Position::group(4)).unwrap();
	assert!(late.is_skipped(1..3));
	assert!(drain_skips(&mut late).contains(&(1..3)));
}

/// A reader that leaves while still holding a replaced copy keeps the skips that copy
/// declared after the switch, as letting go of it would.
#[test]
fn a_reader_leaving_keeps_its_replaced_copys_skips() {
	let routes = Producer::new();
	let logical = logical(&routes);
	let a = wire_copy();
	routes.serve(a.consume());
	let first = unlimited(&logical);
	write(&a, 0);
	let mut b = wire_copy();
	write(&b, 4);
	routes.serve(b.consume());
	a.skip_groups(1..4);
	drop(first);
	drop(a);
	let mut late = history(&logical);
	b.finish_at(Position::group(5)).unwrap();
	assert!(late.is_skipped(1..4));
	assert!(drain_skips(&mut late).contains(&(1..4)));
}

/// A kept skip outside the reader's ranges is reported once the ranges grow over it.
#[test]
fn a_kept_skip_is_reported_once_the_ranges_take_it_in() {
	let routes = Producer::new();
	let logical = logical(&routes);
	let a = wire_copy();
	routes.serve(a.consume());
	let from = |start| {
		Subscription::default().with_max(None).with_ranges([track::Range {
			start: crate::track::Start::Time(start),
			end: None,
			..Default::default()
		}])
	};
	let mut sub = logical.consume().subscribe(from(3)).now_or_never().unwrap().unwrap();
	a.skip_groups(0..3);
	write(&a, 3);
	let mut b = wire_copy();
	write(&b, 3);
	write(&b, 4);
	routes.serve(b.consume());
	b.finish_at(Position::group(5)).unwrap();
	assert_eq!(drain_skips(&mut sub), [], "the ranges start past the skip");
	sub.update(from(0)).unwrap();
	assert!(
		drain_skips(&mut sub).contains(&(0..3)),
		"the widened ranges take the skip in"
	);
}

/// A front reading another front's logical track answers from the skips the inner front
/// kept, as its copy's own drop poll reports them.
#[expect(clippy::single_range_in_vec_init, reason = "the skipped runs are a list, here one")]
#[test]
fn a_nested_front_answers_from_the_inner_fronts_kept_skips() {
	let inner_routes = Producer::new();
	let inner = logical(&inner_routes);
	let a = wire_copy();
	inner_routes.serve(a.consume());
	let outer_routes = Producer::new();
	let outer = logical(&outer_routes);
	outer_routes.serve(inner.consume());
	let mut sub = unlimited(&outer);
	write(&a, 0);
	a.skip_groups(1..3);
	write(&a, 3);
	// Read, so the outer copy's reader of the inner front holds `a` when it is replaced.
	while let Poll::Ready(Ok(Some(_))) = sub.poll_recv_group(&kio::Waiter::noop()) {}
	let mut b = wire_copy();
	write(&b, 3);
	write(&b, 4);
	inner_routes.serve(b.consume());
	drop(a);
	b.finish_at(Position::group(5)).unwrap();
	assert!(sub.is_skipped(1..3));
	assert_eq!(sub.skipped_below(3), 2);
	assert_eq!(
		sub.skipped_in(0..5, &kio::Waiter::noop())
			.iter()
			.cloned()
			.collect::<Vec<_>>(),
		[1..3]
	);
	assert_eq!(sub.next_in_range(1), Some(3));
	assert!(drain_skips(&mut sub).contains(&(1..3)));
}

/// A shed skip is no verdict: a reader joining later asks the serving route for the run and
/// waits for its answer, rather than naming the run not found, and reads whatever the route
/// answers, whether it repeats the skip or drops the run.
#[test]
fn a_shed_skip_waits_for_the_serving_route() {
	for skip in [true, false] {
		let routes = Producer::new();
		let logical = logical(&routes);
		let a = wire_copy();
		routes.serve(a.consume());
		let _first = unlimited(&logical);
		write(&a, 0);
		a.skip_groups(1..3);
		write(&a, 3);
		let mut b = wire_copy();
		let requests = b.requests();
		write(&b, 3);
		write(&b, 4);
		routes.serve(b.consume());
		routes.skips.forget();
		let mut late = history(&logical).ordered();
		b.finish_at(Position::group(5)).unwrap();
		let mut items = drain_items(&mut late);
		assert_eq!(items, [] as [&str; 0], "waits for the route, naming nothing");
		let Poll::Ready(Ok(Some(fill))) = requests.poll_requested_fill(&kio::Waiter::noop()) else {
			panic!("the serving route is asked");
		};
		assert_eq!((fill.start().group, fill.end()), (0, 3), "asked for what it lacks");
		let mut group = fill.accept(0, None).unwrap().expect("a fresh group");
		group.write_frame(Frame::new(ts(0), b"x".as_ref())).unwrap();
		group.finish().unwrap();
		match skip {
			// The session records a SUBSCRIBE_SKIP answering the fill on the copy.
			true => {
				b.skip_groups(1..3);
				drop(fill);
			}
			false => fill.drop_groups(1..3),
		}
		items.extend(drain_items(&mut late));
		let expected: &[&str] = match skip {
			true => &["group 0", "group 3", "group 4", "end"],
			false => &["group 0", "gap 1..3 not found", "group 3", "group 4", "end"],
		};
		assert_eq!(items, expected, "skip {skip}");
	}
}

/// What an ordered reader returns now, described.
fn drain_items(sub: &mut track::Ordered) -> Vec<String> {
	let mut items = Vec::new();
	loop {
		match sub.poll_next_item(&kio::Waiter::noop()) {
			Poll::Ready(Ok(Some(track::Item::Group(group)))) => items.push(format!("group {}", group.start)),
			Poll::Ready(Ok(Some(track::Item::Gap { range, error, .. }))) => {
				items.push(format!("gap {}..{} {error}", range.start, range.end))
			}
			Poll::Ready(Ok(None)) => {
				items.push("end".to_string());
				return items;
			}
			Poll::Ready(Err(err)) => {
				items.push(format!("error {err}"));
				return items;
			}
			Poll::Pending => return items,
		}
	}
}

/// A copy the front serves after the clean end only continues group reads and fetches: a
/// reader still draining the copy the track ended on stays there, rather than losing what
/// only that copy holds (`reader_model`'s `CleanEndIsComplete`).
#[test]
fn a_reader_stays_on_the_copy_its_track_finished_on() {
	let routes = Producer::new();
	let logical = logical(&routes);
	let a = copy();
	routes.serve(a.consume());
	let mut sub = subscribe(&logical, HOUR);
	write(&a, 2);
	let _a = a.finish().unwrap();
	routes.end(Ok(()));

	let b = copy();
	write(&b, 0);
	routes.serve(b.consume());
	assert_eq!(drain(&mut sub, false), [2]);
	let end = sub.poll_recv_group(&kio::Waiter::noop());
	assert!(matches!(end, Poll::Ready(Ok(None))), "the track ends cleanly");
}

/// A reader through a front of the history a finished copy evicted learns that recovering it
/// failed, though the track ended cleanly: the copy's session died, or it refused the recovery and
/// serves on. It stays on that copy rather than chase another route.
#[test]
#[cfg(feature = "async")]
fn a_finished_tracks_failed_recovery_fails_its_reader() {
	let session = || Error::Stream(StreamError::Session(SessionError::Cancel));
	for (aborts, err) in [
		(true, session()),
		(false, Error::Stream(StreamError::Cancel)),
		(false, Error::Stream(StreamError::Internal)),
		(false, Error::Stream(StreamError::ControlTimeout)),
		(false, Error::Stream(StreamError::Unroutable)),
	] {
		for owed in [true, false] {
			let routes = Producer::new();
			let logical = logical(&routes);
			let mut a = received_copy();
			let fills = a.requests();
			a.start_resolved(2).unwrap();
			routes.serve(a.consume());
			write(&a, 2);
			a.finish_at(Position::group(3)).unwrap();
			routes.end(Ok(()));
			let range = track::Range::groups(if owed { 0 } else { 2 }..);
			let mut sub = logical
				.consume()
				.subscribe(Subscription::default().with_ranges([range]))
				.now_or_never()
				.unwrap()
				.unwrap();
			assert_eq!(drain(&mut sub, false), [2]);
			let fill = match fills.poll_requested_fill(&kio::Waiter::noop()) {
				Poll::Ready(Ok(Some(fill))) => Some(fill),
				_ => None,
			};
			assert_eq!(fill.is_some(), owed, "{err}");
			let b = copy();
			write(&b, 0);
			routes.serve(b.consume());
			match (&fill, aborts) {
				(_, true) => a.clone().abort(err.clone()).unwrap(),
				(Some(fill), false) => fill.refuse_groups(0..2, err.clone()),
				(None, false) => {}
			}
			drop(fill);
			let end = sub
				.poll_recv_group(&kio::Waiter::noop())
				.map(|res| res.map(|group| group.map(|group| group.start)));
			match owed {
				true => assert!(
					matches!(&end, Poll::Ready(Err(end)) if end.to_string() == err.to_string()),
					"{err}: {end:?}"
				),
				false => assert!(matches!(end, Poll::Ready(Ok(None))), "{err}: {end:?}"),
			}
		}
	}
}

/// A finished track its publisher still serves history of, but lacks some, as an archive whose
/// store can't read an object, fails its reader at once: no other route is coming to replace it.
#[test]
#[cfg(feature = "async")]
fn a_served_finished_tracks_lost_history_fails_its_reader() {
	for finished in [true, false] {
		let routes = Producer::new();
		let logical = logical(&routes);
		let mut source = copy();
		let fills = source.requests();
		routes.serve(source.consume());
		write(&source, 2);
		if finished {
			source.finish_at(Position::group(3)).unwrap();
		}
		let mut sub = history(&logical);
		assert_eq!(drain(&mut sub, false), [2]);
		let Poll::Ready(Ok(Some(fill))) = fills.poll_requested_fill(&kio::Waiter::noop()) else {
			panic!("the history is asked for");
		};
		fill.refuse_groups(0..2, Error::Stream(StreamError::Internal));
		let end = sub.poll_recv_group(&kio::Waiter::noop());
		match finished {
			true => assert!(matches!(end, Poll::Ready(Err(Error::Stream(StreamError::Internal))))),
			false => assert!(end.is_pending(), "a live track goes on, on this route or another"),
		}
	}
}

/// A reader whose first route died asks the next one for the history it still lacks, on a copy of
/// its own. That failing on a finished track fails the read too, bounded or not, unless the
/// reader moves off the history or its source says that it is gone.
#[test]
#[cfg(feature = "async")]
fn a_finished_tracks_failed_backfill_fails_its_reader() {
	#[derive(Clone, Copy, Debug)]
	enum Then {
		Reads,
		/// Its local floor passes the history.
		Raises,
		/// Its ranges leave the history.
		Leaves,
	}
	let failed = || Error::Stream(StreamError::Internal);
	let gone = || Error::Stream(StreamError::NotFound);
	for end in [None, Some(4)] {
		for (err, then) in [
			(failed(), Then::Reads),
			(failed(), Then::Raises),
			(failed(), Then::Leaves),
			(gone(), Then::Reads),
		] {
			let case = format!("{err}, {then:?}, end {end:?}");
			let range = |start: u64| {
				let range = track::Range::groups(start..);
				Subscription::default().with_ranges([match end {
					Some(end) => range.with_end(end),
					None => range,
				}])
			};
			let waiter = kio::Waiter::noop();
			let routes = Producer::new();
			let logical = logical(&routes);
			let a = received_copy();
			routes.serve(a.consume());
			let mut sub = logical.consume().subscribe(range(0)).now_or_never().unwrap().unwrap();
			write(&a, 2);
			assert_eq!(drain(&mut sub, false), [2], "{case}");
			let mut b = received_copy();
			let fills = b.requests();
			b.start_resolved(2).unwrap();
			write(&b, 2);
			write(&b, 3);
			routes.serve(b.consume());
			a.abort(Error::Stream(StreamError::Session(SessionError::Cancel)))
				.unwrap();
			assert_eq!(drain(&mut sub, false), [3], "{case}");
			let Poll::Ready(Ok(Some(fill))) = fills.poll_requested_fill(&waiter) else {
				panic!("{case}: the next route is asked for the history");
			};
			b.finish_at(Position::group(4)).unwrap();
			routes.end(Ok(()));
			assert!(sub.poll_recv_group(&waiter).is_pending(), "{case}: still asked");
			let clean = matches!(err, Error::Stream(StreamError::NotFound));
			fill.refuse_groups(0..2, err);
			let mut read = || {
				let read = sub.poll_recv_group(&waiter);
				read.map(|res| res.map(|group| group.map(|group| group.start)))
			};
			let end = read();
			if clean {
				assert!(matches!(end, Poll::Ready(Ok(None))), "{case}: {end:?}");
				continue;
			}
			assert!(
				matches!(end, Poll::Ready(Err(Error::Stream(StreamError::Internal)))),
				"{case}: {end:?}"
			);
			match then {
				Then::Reads => continue,
				Then::Raises => sub.set_range(2..),
				Then::Leaves => sub.update(range(2)).unwrap(),
			}
			let end = sub.poll_recv_group(&waiter).map(|res| res.map(|group| group.is_some()));
			assert!(matches!(end, Poll::Ready(Ok(false))), "{case}: {end:?}");
		}
	}
}

/// A route failing to recover a group that the route before it delivered costs the reader nothing.
#[test]
#[cfg(feature = "async")]
fn a_finished_copy_lacking_a_group_the_reader_has_ends_it_cleanly() {
	for ordered in [false, true] {
		let waiter = kio::Waiter::noop();
		let routes = Producer::new();
		let logical = logical(&routes);
		let a = received_copy();
		routes.serve(a.consume());
		let mut sub = history(&logical);
		for key in 0..3 {
			write(&a, key);
		}
		assert_eq!(drain(&mut sub, ordered).len(), 3);
		let mut b = received_copy();
		let fills = b.requests();
		b.start_resolved(3).unwrap();
		write(&b, 3);
		routes.serve(b.consume());
		a.abort(Error::Stream(StreamError::Session(SessionError::Cancel)))
			.unwrap();
		assert_eq!(drain(&mut sub, ordered), [3]);
		let fill = match fills.poll_requested_fill(&waiter) {
			Poll::Ready(Ok(Some(fill))) => Some(fill),
			_ => None,
		};
		// An ordered read asks for nothing at or below the last group it was handed.
		let asked = fill.as_ref().and_then(|fill| fill.next_run());
		assert_eq!(asked, (!ordered).then_some(2..3));
		b.finish_at(Position::group(4)).unwrap();
		routes.end(Ok(()));
		if let Some(fill) = fill {
			fill.refuse_groups(2..3, Error::Stream(StreamError::Internal));
		}
		let end = match ordered {
			true => sub.poll_next_group(&waiter),
			false => sub.poll_recv_group(&waiter),
		}
		.map(|res| res.map(|group| group.is_some()));
		assert!(matches!(end, Poll::Ready(Ok(false))), "ordered {ordered}: {end:?}");
	}
}

/// A front's reader whose ranges leave the history its serving copy failed to recover is owed
/// none of it, as one reading that copy directly is not.
#[test]
#[cfg(feature = "async")]
fn a_reader_that_left_a_finished_copys_failed_history_ends_cleanly() {
	for raises in [false, true] {
		let waiter = kio::Waiter::noop();
		let routes = Producer::new();
		let logical = logical(&routes);
		let mut a = received_copy();
		let fills = a.requests();
		a.start_resolved(2).unwrap();
		routes.serve(a.consume());
		write(&a, 2);
		a.finish_at(Position::group(3)).unwrap();
		routes.end(Ok(()));
		let from = |start: u64| Subscription::default().with_ranges([track::Range::groups(start..)]);
		let mut sub = logical.consume().subscribe(from(0)).now_or_never().unwrap().unwrap();
		assert_eq!(drain(&mut sub, false), [2]);
		let Poll::Ready(Ok(Some(fill))) = fills.poll_requested_fill(&waiter) else {
			panic!("the history is asked for");
		};
		fill.refuse_groups(0..2, Error::Stream(StreamError::Internal));
		assert!(matches!(sub.poll_recv_group(&waiter), Poll::Ready(Err(_))));
		match raises {
			true => sub.set_range(2..),
			false => sub.update(from(2)).unwrap(),
		}
		let end = sub.poll_recv_group(&waiter).map(|res| res.map(|group| group.is_some()));
		assert!(matches!(end, Poll::Ready(Ok(false))), "raises {raises}: {end:?}");
	}
}

/// A session's copy whose info is still in flight, and its fetch handler.
fn pending_copy() -> (track::Request, track::Requests) {
	let request = track::Request::new(Arc::new(broadcast::Info::default()), "video");
	let dynamic = request.requests();
	(request, dynamic)
}

/// The logical track `routes` serves, before any copy is spliced.
fn unaccepted(routes: &Producer) -> track::RouteRequest {
	track::RouteRequest::new(Arc::new(broadcast::Info::default()), "video", routes.consume())
}

/// A stage withdrawn with none after it takes no fetch, and withdrawing or splicing an
/// older stage leaves a newer one in place for the next fetch.
#[test]
#[cfg(feature = "async")]
fn a_fetch_goes_only_to_a_stage_still_in_place() {
	let routes = Producer::new();
	let logical = unaccepted(&routes);
	let (withdrawn, dynamic) = pending_copy();
	drop(routes.stage(withdrawn.consume()));
	let mut fetching = logical.consume().fetch_group(0, None);
	assert!((&mut fetching).now_or_never().is_none());
	assert!(
		dynamic.requested_fill().now_or_never().is_none(),
		"the withdrawn copy is not asked"
	);

	for splice in [false, true] {
		let routes = Producer::new();
		let logical = unaccepted(&routes);
		let (older, _older) = pending_copy();
		let staged = routes.stage(older.consume());
		let (newer, dynamic) = pending_copy();
		let _newer = routes.stage(newer.consume());
		match splice {
			false => drop(staged),
			true => {
				let older = older.accept(crate::track::Info::timed());
				routes.splice(older.consume(), staged);
				routes.park();
			}
		}
		let mut fetching = logical.consume().fetch_group(0, None);
		assert!((&mut fetching).now_or_never().is_none());
		assert!(
			dynamic.requested_fill().now_or_never().is_some(),
			"splice={splice}: the newer stage is asked"
		);
	}
}

/// A logical track that ends before any copy is spliced fails a fetch waiting on it with
/// the front's error.
#[test]
fn an_unserved_track_fails_its_fetch_with_the_fronts_error() {
	let routes = Producer::new();
	let logical = unaccepted(&routes);
	let (request, _dynamic) = pending_copy();
	let staged = routes.stage(request.consume());
	let mut fetching = logical.consume().fetch_group(0, None);
	assert!((&mut fetching).now_or_never().is_none());
	drop(staged);
	routes.end(Err(Error::Stream(StreamError::Unauthorized)));
	assert!(matches!(
		fetching.now_or_never(),
		Some(Err(Error::Stream(StreamError::Unauthorized)))
	));
}

/// Once the front concludes with no copy served, a fetch still at a staged copy ends: with
/// that copy's refusal if it refused, else as not found.
#[test]
#[cfg(feature = "async")]
fn a_concluded_track_ends_a_fetch_at_its_stage() {
	for refused in [true, false] {
		let routes = Producer::new();
		let logical = unaccepted(&routes);
		let (request, dynamic) = pending_copy();
		let _staged = routes.stage(request.consume());
		let mut fetching = logical.consume().fetch_group(0, None);
		let waiter = kio::Waiter::noop();
		assert!(kio::Task::poll(&mut *fetching, &waiter).is_pending());
		let fill = dynamic
			.requested_fill()
			.now_or_never()
			.unwrap()
			.unwrap()
			.expect("a live track");
		if refused {
			fill.refuse_groups(0..1, Error::Stream(StreamError::Unauthorized));
			assert!(
				kio::Task::poll(&mut *fetching, &waiter).is_pending(),
				"judged only once no copy may be spliced"
			);
		}
		drop(routes);
		let res = kio::Task::poll(&mut *fetching, &waiter).map(|res| res.err());
		let expected = if refused {
			Error::Stream(StreamError::Unauthorized)
		} else {
			Error::Stream(StreamError::NotFound)
		};
		assert!(
			matches!(&res, Poll::Ready(Some(err)) if err.to_string() == expected.to_string()),
			"refused={refused}: {res:?}"
		);
	}
}

/// A fetch the serving copy fails to deliver, while its route still serves, waits for the
/// next route rather than ending with that failure.
#[test]
#[cfg(feature = "async")]
fn a_fetch_the_serving_copy_fails_to_deliver_asks_the_next_route() {
	let routes = Producer::new();
	let a = copy();
	let dynamic = a.requests();
	routes.serve(a.consume());
	let logical = logical(&routes);
	let mut fetching = logical.consume().fetch_group(0, None);
	assert!((&mut fetching).now_or_never().is_none());
	let fill = dynamic
		.requested_fill()
		.now_or_never()
		.unwrap()
		.unwrap()
		.expect("a live track");
	fill.refuse_groups(0..1, Error::Dropped);
	assert!((&mut fetching).now_or_never().is_none(), "the next route is asked");

	let b = copy();
	write(&b, 0);
	routes.serve(b.consume());
	let mut fetched = fetching.now_or_never().expect("answered").unwrap();
	assert_eq!(read(&mut fetched), Some(b"x".to_vec()));
}

/// Every run the reader gives up right now.
fn dropped(sub: &mut track::Subscriber) -> Vec<(std::ops::Range<u64>, StreamError)> {
	let mut runs = Vec::new();
	while let Poll::Ready((run, hole)) = sub.poll_drop(&kio::Waiter::noop()) {
		runs.push((run, hole.error()));
	}
	runs
}

/// Only the backfill reads below the new route's resume point. Its answer must
/// reach the reader once, whether a group still holds the fill or it already ran out.
#[test]
fn a_backfills_drop_reaches_the_reader_across_handover() {
	for held in [false, true] {
		let routes = Producer::new();
		let logical = logical(&routes);
		let a = wire_copy();
		routes.serve(a.consume());
		let mut sub = unlimited(&logical);
		write(&a, 0);
		assert_eq!(recv(&mut sub).start, 0);
		write(&a, 5);
		assert_eq!(recv(&mut sub).start, 5);
		let b = wire_copy();
		write(&b, 5);
		routes.serve(b.consume());
		a.abort(Error::Stream(StreamError::Session(SessionError::Cancel)))
			.unwrap();
		write(&b, 3);
		b.skip_groups(4..5);
		let group = recv(&mut sub);
		assert_eq!(group.start, 3);
		if !held {
			drop(group);
		}
		b.drop_groups(1..3);
		assert!(sub.poll_recv_group(&fresh()).is_pending());
		let mut runs = dropped(&mut sub);
		runs.sort_by_key(|(run, _)| run.start);
		assert_eq!(runs, [(1..3, StreamError::NotFound), (4..5, StreamError::Skip)]);
		assert!(dropped(&mut sub).is_empty());
	}
}

#[test]
fn a_failed_backfill_cannot_give_up_the_next_routes_group() {
	let routes = Producer::new();
	let logical = logical(&routes);
	let a = wire_copy();
	routes.serve(a.consume());
	let mut sub = unlimited(&logical);
	write(&a, 0);
	assert_eq!(recv(&mut sub).start, 0);
	write(&a, 3);
	assert_eq!(recv(&mut sub).start, 3);
	let b = wire_copy();
	write(&b, 3);
	routes.serve(b.consume());
	assert!(sub.poll_recv_group(&fresh()).is_pending());
	b.drop_groups(1..3);
	b.abort(Error::Stream(StreamError::Session(SessionError::Cancel)))
		.unwrap();
	assert_eq!(dropped(&mut sub), []);
	let c = wire_copy();
	write(&c, 1);
	write(&c, 2);
	routes.serve(c.consume());
	assert_eq!(drain(&mut sub, false), [2, 1]);
	assert_eq!(dropped(&mut sub), []);
}

/// A switch caps the copy it replaces, which narrows that copy's ranges, so its record
/// retires the gaps left between the group it handed out and the drops it reported, past
/// one per run. Returning to the route hands out a group landing in one all the same.
#[test]
fn a_returning_route_hands_out_a_group_its_capped_copy_retired() {
	let routes = Producer::new();
	let logical = logical(&routes);
	let a = copy();
	routes.serve(a.consume());
	let mut sub = history(&logical);
	write(&a, 0);
	a.drop_groups(2..3);
	a.drop_groups(6..7);
	// Still read, so the copy it came from is kept once replaced.
	let held = recv(&mut sub);
	assert_eq!(held.start, 0);
	assert_eq!(
		dropped(&mut sub),
		[(2..3, StreamError::NotFound), (6..7, StreamError::NotFound)]
	);

	let b = copy();
	write(&b, 0);
	routes.serve(b.consume());
	assert!(drain(&mut sub, false).is_empty());
	routes.serve(a.consume());
	write(&a, 1);
	assert_eq!(drain(&mut sub, false), [1]);
	drop(held);
}

#[test]
fn a_returning_route_backfills_groups_between_its_cap_and_new_boundary() {
	let routes = Producer::new();
	let logical = logical(&routes);
	let a = copy();
	routes.serve(a.consume());
	let mut sub = subscribe(&logical, HOUR);
	write(&a, 0);
	assert_eq!(drain(&mut sub, false), [0]);
	write(&a, 1);

	let b = copy();
	write(&b, 1);
	routes.serve(b.consume());
	assert_eq!(drain(&mut sub, false), [1]);
	write(&a, 2);
	write(&b, 3);
	assert_eq!(drain(&mut sub, false), [3]);

	routes.serve(a.consume());
	assert_eq!(drain(&mut sub, false), [2]);
}

/// A reader takes the boundary group from the copy holding it, whatever the serving copy
/// says of it.
#[test]
fn a_reader_takes_the_boundary_group_the_serving_copy_dropped() {
	let routes = Producer::new();
	let logical = logical(&routes);
	let a = copy();
	routes.serve(a.consume());
	let mut sub = subscribe(&logical, HOUR);
	write(&a, 0);
	assert_eq!(drain(&mut sub, false), [0]);
	let mut open = a.create_empty(group::Info { start: 1 }).unwrap();
	open.write_frame(Frame::new(ts(1), b"x".as_ref())).unwrap();

	let b = copy();
	routes.serve(b.consume());
	b.drop_groups(1..2);
	assert_eq!(drain(&mut sub, false), [1]);
	assert_eq!(dropped(&mut sub), []);
}

/// A replaced copy holding only the header of the group at its cap, the newest it holds,
/// offers that group for the reader's budget after the serving copy passes the cap, and no
/// longer, even though the reader never parks: it always finds a newer group to take. Handed
/// out later, the read would continue from the serving copy's cached copy, past the budget.
#[kio::test]
async fn a_held_header_ages_out_while_the_reader_takes_newer_groups() {
	let routes = Producer::new();
	let logical = logical(&routes);
	let a = copy();
	routes.serve(a.consume());
	let budget = Duration::from_secs(2);
	let mut sub = subscribe_session(&logical, budget);
	write(&a, 0);
	assert_eq!(drain(&mut sub, false), [0]);
	// Only the header of group 1 arrives through `a`, which raises the switch's boundary to it.
	let _header = a.create_empty(group::Info { start: 1 }).unwrap();

	let b = copy();
	routes.serve(b.consume());
	write(&b, 1);
	// Newest first, the reader takes each newer group as it lands, and group 1 never goes first.
	for key in 2..5 {
		write(&b, key);
		assert_eq!(recv(&mut sub).start, key);
		kio::clock::sleep(Duration::from_secs(1)).await;
	}
	// Group 2 landed on the serving copy three seconds ago, past the budget.
	assert_eq!(
		drain(&mut sub, false),
		Vec::<u64>::new(),
		"a held header outlived the budget"
	);
}

/// A replaced copy holding only the header of the group at its cap offers that group no longer
/// than the reader's budget after its successor landed on the serving copy, however long the
/// reader went without looking.
#[kio::test]
async fn a_held_header_ages_out_while_the_reader_pauses() {
	let routes = Producer::new();
	let logical = logical(&routes);
	let a = copy();
	routes.serve(a.consume());
	let mut sub = subscribe_session(&logical, Duration::from_secs(2));
	write(&a, 0);
	assert_eq!(drain(&mut sub, false), [0]);
	let _header = a.create_empty(group::Info { start: 1 }).unwrap();

	let b = copy();
	routes.serve(b.consume());
	write(&b, 1);
	write(&b, 2);
	kio::clock::sleep(Duration::from_secs(3)).await;
	assert_eq!(drain(&mut sub, false), [2], "a held header outlived the budget");
}

/// A fetched group raises the switch boundary but never joins the live arrivals.
#[kio::test]
#[cfg(feature = "async")]
async fn a_held_header_ages_out_past_a_fetched_group() {
	let routes = Producer::new();
	let logical = logical(&routes);
	let a = received_copy();
	let dynamic = a.requests();
	routes.serve(a.consume());
	let mut sub = subscribe(&logical, Duration::from_secs(2));
	write(&a, 0);
	assert_eq!(drain(&mut sub, false), [0]);
	let _header = a.create_empty(group::Info { start: 1 }).unwrap();
	let fetching = a.consume().fetch_group(2, None);
	let request = dynamic.requested_fill_group().now_or_never().unwrap().unwrap();
	request.accept(None).unwrap().unwrap().finish().unwrap();
	let _fetched = fetching.now_or_never().unwrap().unwrap();

	let b = copy();
	routes.serve(b.consume());
	write(&b, 3);
	kio::clock::sleep(Duration::from_secs(3)).await;
	assert_eq!(drain(&mut sub, false), [3]);
}

/// A group the serving copy holds whole takes no waiting, however old the header of it a
/// replaced copy stopped at.
#[kio::test]
async fn a_group_the_serving_copy_holds_outlives_the_budget() {
	let routes = Producer::new();
	let logical = logical(&routes);
	let a = copy();
	routes.serve(a.consume());
	let mut sub = subscribe(&logical, Duration::from_secs(2));
	write(&a, 0);
	assert_eq!(drain(&mut sub, false), [0]);
	let _header = a.create_empty(group::Info { start: 1 }).unwrap();

	let b = copy();
	routes.serve(b.consume());
	write(&b, 1);
	write(&b, 2);
	kio::clock::sleep(Duration::from_secs(3)).await;
	assert_eq!(drain(&mut sub, false), [2, 1]);
}

/// Groups buffered on a copy a switch replaced are delivered after it, however long the reader
/// pauses and whether or not the serving copy ran out meanwhile.
#[kio::test]
async fn a_replaced_copys_buffered_groups_outlive_the_budget() {
	for (ends, held) in [(false, 1), (true, 1), (false, 3), (true, 3)] {
		for ordered in [false, true] {
			let routes = Producer::new();
			let logical = logical(&routes);
			let a = copy();
			routes.serve(a.consume());
			let mut sub = subscribe(&logical, Duration::ZERO);
			write(&a, 0);
			assert_eq!(drain(&mut sub, ordered), [0]);
			for key in 1..=held {
				write(&a, key);
			}
			let b = copy();
			routes.serve(b.consume());
			assert!(sub.poll_drop(&fresh()).is_pending());
			write(&b, 4);
			let _finished = ends.then(|| b.finish().unwrap());
			// A reader may watch what it lost while it pauses its reads.
			for _ in 0..3 {
				kio::clock::sleep(Duration::from_secs(1)).await;
				let _ = sub.poll_drop(&fresh());
			}
			let mut want: Vec<u64> = (1..=held).chain([4]).collect();
			if !ordered {
				want.reverse();
			}
			assert_eq!(
				drain(&mut sub, ordered),
				want,
				"ends {ends}, held {held}, ordered {ordered}"
			);
		}
	}
}

/// A replaced copy holds a paused reader's last group for as long as the publisher keeps it, and is
/// then let go though the group was never read. Mirrors JS
/// `a replaced copy's last group is let go past the max age`.
#[kio::test]
async fn a_replaced_copys_last_group_is_let_go_past_the_max_age() {
	let routes = Producer::new();
	let info = crate::track::Info::timed().with_max_age(Some(Duration::from_secs(2)));
	let logical =
		track::RouteRequest::new(Arc::new(broadcast::Info::default()), "video", routes.consume()).accept(info.clone());
	let copy = || track::Producer::new(Arc::new(broadcast::Info::default()), "video", info.clone());
	let a = copy();
	routes.serve(a.consume());
	let mut sub = subscribe(&logical, Duration::ZERO);
	write(&a, 0);
	assert_eq!(drain(&mut sub, false), [0]);
	write(&a, 1);
	let b = copy();
	routes.serve(b.consume());
	assert!(sub.poll_drop(&fresh()).is_pending());
	write(&b, 4);
	kio::clock::sleep(Duration::from_secs(1)).await;
	let _ = sub.poll_drop(&fresh());
	assert!(a.subscription().is_some(), "1 is still to be read");
	kio::clock::sleep(Duration::from_secs(2)).await;
	let _ = sub.poll_drop(&fresh());
	assert!(a.subscription().is_none(), "the publisher keeps 1 no longer");
	assert_eq!(drain(&mut sub, false), [4]);
}

/// The successor's arrival is on the serving track behind the inner front.
#[kio::test]
async fn a_held_header_ages_out_behind_a_nested_front() {
	let routes = Producer::new();
	let outer = logical(&routes);
	let a = copy();
	routes.serve(a.consume());
	let mut sub = subscribe(&outer, Duration::from_secs(2));
	write(&a, 0);
	assert_eq!(drain(&mut sub, false), [0]);
	let _header = a.create_empty(group::Info { start: 1 }).unwrap();

	let inner_routes = Producer::new();
	let inner = logical(&inner_routes);
	let b = copy();
	inner_routes.serve(b.consume());
	routes.serve(inner.consume());
	write(&b, 2);
	assert_eq!(recv(&mut sub).start, 2);
	kio::clock::sleep(Duration::from_secs(3)).await;
	assert!(sub.poll_recv_group(&kio::Waiter::noop()).is_pending());
}

/// A backlog delivered at once can still age out the header by presentation time.
#[test]
fn a_held_header_ages_out_by_presentation_time() {
	let routes = Producer::new();
	let logical = logical(&routes);
	let a = copy();
	routes.serve(a.consume());
	let mut sub = subscribe_session(&logical, Duration::from_secs(2));
	write(&a, 0);
	assert_eq!(drain(&mut sub, false), [0]);
	let _header = a.create_empty(group::Info { start: 1 }).unwrap();

	let b = copy();
	routes.serve(b.consume());
	// Group `key` presents at `key` seconds: the newest is three seconds past where group 1 ends.
	for key in 1..6 {
		let mut group = b.create_empty(group::Info { start: key }).unwrap();
		group.write_frame(Frame::new(ts(key * 1000), b"x".as_ref())).unwrap();
		group.finish().unwrap();
	}
	let read = drain(&mut sub, false);
	assert!(!read.contains(&1), "a held header outlived the budget: {read:?}");
}

/// A replaced copy's group under the reader's local cap is judged only by the serving copy's
/// groups under that cap: newer groups it holds past the cap for other readers supersede nothing
/// of this reader's, even under no budget at all.
#[test]
fn a_capped_reader_takes_a_held_group_the_serving_copy_passed_past_its_cap() {
	let routes = Producer::new();
	let logical = logical(&routes);
	let a = copy();
	routes.serve(a.consume());
	let mut sub = subscribe(&logical, Duration::ZERO);
	sub.set_range(..2);
	write(&a, 0);
	assert_eq!(drain(&mut sub, false), [0]);
	write(&a, 1);

	let b = copy();
	for key in 2..5 {
		write(&b, key);
	}
	routes.serve(b.consume());
	assert_eq!(drain(&mut sub, false), [1], "a fresh group under the cap was lost");
}

/// A received stale run the reader held back is unknown again once a new upstream
/// subscription supersedes it on the serving copy, which may deliver it, so it is not
/// reported meanwhile.
#[kio::test]
async fn a_held_back_stale_run_new_terms_supersede_is_not_reported() {
	let routes = Producer::new();
	let logical = logical(&routes);
	let a = copy();
	routes.serve(a.consume());
	let budget = Duration::from_secs(1);
	let mut sub = subscribe(&logical, budget);
	write(&a, 0);
	assert_eq!(drain(&mut sub, false), [0]);
	let mut open = a.create_empty(group::Info { start: 1 }).unwrap();
	open.write_frame(Frame::new(ts(1), b"x".as_ref())).unwrap();

	let b = copy();
	routes.serve(b.consume());
	// The new route's upstream judged the boundary group stale; the old route still holds it.
	b.give_up(1..2, track::Hole::stale(budget));
	assert_eq!(dropped(&mut sub), []);
	write(&b, 2);
	assert_eq!(dropped(&mut sub), []);

	// The route resubscribes before the old copy is past the budget.
	b.supersede_stale();
	kio::clock::sleep(budget).await;
	assert_eq!(dropped(&mut sub), [], "no verdict under the new subscription");
}

/// Every drop of `run` that settles `sub`, looked up one at a time as a lowered start walks them.
#[cfg(feature = "async")]
fn settled_drops(sub: &track::Subscriber, mut run: std::ops::Range<u64>) -> Vec<(std::ops::Range<u64>, track::Hole)> {
	let mut settled = Vec::new();
	while let Poll::Ready(Some((open, hole))) = sub.next_settled_drop(run.clone(), &kio::Waiter::noop()) {
		run.start = open.end;
		settled.push((open, hole));
	}
	settled
}

/// A lowered start owes a front's reader none of the serving copy's route failures: as the
/// drop poll judges them, another route may still deliver those groups.
#[test]
#[cfg(feature = "async")]
fn a_lowered_start_owes_no_route_failure() {
	let routes = Producer::new();
	let logical = logical(&routes);
	let a = copy();
	routes.serve(a.consume());
	let mut sub = subscribe(&logical, HOUR);
	write(&a, 0);
	assert_eq!(drain(&mut sub, false), [0]);
	a.drop_groups(1..2);
	a.drop_received(2..3, Vec::new());
	let settled: Vec<_> = (settled_drops(&sub, 1..3).into_iter())
		.map(|(run, hole)| (run, hole.error()))
		.collect();
	assert_eq!(settled, [(1..2, StreamError::NotFound)]);
}

/// A lowered start owes a front's reader no drop the serving copy recorded once its route
/// failed: as the drop poll judges it, another route may still deliver those groups.
#[test]
#[cfg(feature = "async")]
fn a_lowered_start_owes_no_drop_from_a_failed_route() {
	let routes = Producer::new();
	let logical = logical(&routes);
	let a = copy();
	routes.serve(a.consume());
	let mut sub = subscribe(&logical, HOUR);
	write(&a, 0);
	assert_eq!(drain(&mut sub, false), [0]);
	a.drop_groups(1..2);
	a.abort(Error::Stream(StreamError::Session(SessionError::Cancel)))
		.unwrap();
	assert!(settled_drops(&sub, 1..2).is_empty());
}

/// A lowered start owes a front's reader the skips it kept from a copy it let go, which the
/// serving copy never learned, as its skip poll would report them.
#[expect(clippy::single_range_in_vec_init, reason = "the skipped runs are a list, here one")]
#[test]
#[cfg(feature = "async")]
fn a_lowered_start_owes_a_let_go_copys_skips() {
	let routes = Producer::new();
	let logical = logical(&routes);
	let a = wire_copy();
	routes.serve(a.consume());
	let mut sub = unlimited(&logical);
	a.skip_groups(0..3);
	let b = wire_copy();
	routes.serve(b.consume());
	write(&b, 3);
	assert_eq!(drain(&mut sub, false), [3]);
	let skipped: Vec<_> = (settled_drops(&sub, 0..3).into_iter())
		.filter(|(_, hole)| matches!(hole, track::Hole::Skip))
		.map(|(run, _)| run)
		.collect();
	assert_eq!(skipped, [0..3]);
}

/// A lowered start owes a front's reader a skip it kept that lies inside the serving copy's
/// route failure: the failure is no verdict, so passing it never steps over the skip.
#[expect(clippy::single_range_in_vec_init, reason = "the skipped runs are a list, here one")]
#[test]
#[cfg(feature = "async")]
fn a_lowered_start_owes_a_kept_skip_inside_a_route_failure() {
	let routes = Producer::new();
	let logical = logical(&routes);
	let a = wire_copy();
	routes.serve(a.consume());
	let mut sub = unlimited(&logical);
	a.skip_groups(2..3);
	let b = wire_copy();
	routes.serve(b.consume());
	write(&b, 5);
	assert_eq!(drain(&mut sub, false), [5]);
	b.drop_received(1..5, Vec::new());
	let skipped: Vec<_> = (settled_drops(&sub, 0..5).into_iter())
		.filter(|(_, hole)| matches!(hole, track::Hole::Skip))
		.map(|(run, _)| run)
		.collect();
	assert_eq!(skipped, [2..3]);
}

/// A lowered start owes a front's reader a skip it kept whole, one run, though the serving
/// copy's route failures lie inside it: what the skip settles covers their keys too.
#[expect(clippy::single_range_in_vec_init, reason = "the skipped runs are a list, here one")]
#[test]
#[cfg(feature = "async")]
fn a_lowered_start_owes_a_kept_skip_whole_across_route_failures() {
	let routes = Producer::new();
	let logical = logical(&routes);
	let a = wire_copy();
	routes.serve(a.consume());
	let mut sub = unlimited(&logical);
	a.skip_groups(0..10);
	let b = wire_copy();
	routes.serve(b.consume());
	write(&b, 10);
	assert_eq!(drain(&mut sub, false), [10]);
	b.drop_received(2..3, Vec::new());
	b.drop_received(5..6, Vec::new());
	let settled: Vec<_> = (settled_drops(&sub, 0..10).into_iter()).map(|(run, _)| run).collect();
	assert_eq!(settled, [0..10]);
}

/// A lowered start waits on a route yet to answer rather than taking its silence as no drop:
/// the stretch is named once the route answers.
#[test]
#[cfg(feature = "async")]
fn a_lowered_start_waits_on_a_route_yet_to_answer() {
	let routes = Producer::new();
	let logical = logical(&routes);
	let request = track::Request::new(Arc::new(broadcast::Info::default()), "video");
	routes.serve(request.consume());
	let sub = subscribe(&logical, HOUR);
	assert!(sub.next_settled_drop(1..2, &kio::Waiter::noop()).is_pending());
	let b = request.accept(crate::track::Info::timed());
	b.drop_groups(1..2);
	let settled: Vec<_> = (settled_drops(&sub, 1..2).into_iter())
		.map(|(run, hole)| (run, hole.error()))
		.collect();
	assert_eq!(settled, [(1..2, StreamError::NotFound)]);
}

/// A lowered start walks as many kept skips as a track holds, interleaved with the serving
/// copy's stale verdicts that do not settle the reader, scanning those verdicts only up to each
/// next skip.
#[test]
#[cfg(feature = "async")]
fn a_lowered_start_walks_kept_skips_among_unsettled_verdicts() {
	let routes = Producer::new();
	let logical = logical(&routes);
	let a = wire_copy();
	routes.serve(a.consume());
	let mut sub = unlimited(&logical);
	const SKIPS: u64 = track::MAX_FINAL_RUNS as u64;
	for key in (0..2 * SKIPS).step_by(2) {
		a.skip_groups(key..key + 1);
	}
	let b = wire_copy();
	routes.serve(b.consume());
	write(&b, 2 * SKIPS);
	assert_eq!(drain(&mut sub, false), [2 * SKIPS]);
	for key in (1..2 * SKIPS).step_by(2) {
		b.give_up(key..key + 1, track::Hole::stale(Duration::from_millis(1)));
	}
	assert_eq!(settled_drops(&sub, 0..2 * SKIPS).len() as u64, SKIPS);
}

/// A front's delivery starts at a group it holds below the first one out when any copy can
/// serve it from its head: a newer route's copy that joined partway into the group never
/// hides the whole one an older copy holds.
#[test]
#[cfg(feature = "async")]
fn a_fronts_delivery_starts_at_a_group_any_copy_serves_whole() {
	let routes = Producer::new();
	let logical = logical(&routes);
	let a = copy();
	routes.serve(a.consume());
	let newest_first = Subscription::default().with_ranges([track::Range::ALL.with_order(track::Order::Descending)]);
	let mut sub = logical
		.consume()
		.subscribe(newest_first)
		.now_or_never()
		.unwrap()
		.unwrap();
	let mut open = a.create_empty(group::Info { start: 3 }).unwrap();
	open.write_frame(Frame::new(ts(3), b"x".as_ref())).unwrap();
	// Capped below group 3, so the polls that let each copy answer hand nothing out.
	sub.set_range(..3);
	assert_eq!(drain(&mut sub, false), Vec::<u64>::new());
	let b = copy();
	routes.serve(b.consume());
	assert_eq!(drain(&mut sub, false), Vec::<u64>::new());
	open.write_frame(Frame::new(ts(4), b"y".as_ref())).unwrap();
	open.finish().unwrap();
	let mut rest = b.create_empty(group::Info { start: 3 }).unwrap();
	rest.start_at(1).unwrap();
	rest.write_frame(Frame::new(ts(4), b"y".as_ref())).unwrap();
	rest.finish().unwrap();
	write(&b, 5);
	sub.set_range(..);
	assert_eq!(recv(&mut sub).start, 5);
	let start = sub.delivery_start(track::Opening {
		first: 5,
		source: None,
		given_up: &rangemap::RangeMap::<u64, track::Hole>::new(),
		serves: &|group| group.fetches_from(0),
	});
	assert_eq!(start, 3);
}

/// A run reported and then taken back as never told goes out again once delivery widens
/// below it, on a front through the copy that gave it up: nothing new landed, so only a
/// rescan finds it.
#[test]
#[cfg(feature = "async")]
fn an_untold_run_is_reported_again_after_a_rescan() {
	for routed in [false, true] {
		let routes = Producer::new();
		let logical = logical(&routes);
		let a = copy();
		routes.serve(a.consume());
		let mut sub = subscribe_to(if routed { logical.consume() } else { a.consume() }, HOUR);
		write(&a, 0);
		assert_eq!(drain(&mut sub, false), [0]);
		a.drop_groups(2..4);
		assert_eq!(dropped(&mut sub), [(2..4, StreamError::NotFound)], "routed={routed}");
		sub.untell(2..4);
		assert_eq!(dropped(&mut sub), [], "routed={routed}: nothing changed");
		sub.rescan_drops();
		assert_eq!(dropped(&mut sub), [(2..4, StreamError::NotFound)], "routed={routed}");
	}
}

/// A reader floored at the last sequence holds back nothing for a copy the front parked
/// either: nothing it may deliver is in range.
#[test]
fn a_parked_copy_holds_back_nothing_past_the_last_sequence() {
	let routes = Producer::new();
	let logical = logical(&routes);
	let a = copy();
	routes.serve(a.consume());
	let mut sub = subscribe(&logical, HOUR);
	write(&a, 0);
	assert_eq!(drain(&mut sub, false), [0]);
	let b = copy();
	routes.serve(b.consume());
	routes.park();
	let mut sub = sub.with_range(u64::MAX..);
	assert_eq!(dropped(&mut sub), []);
}

/// A route returning to serve resumes the boundary group past the frames another copy now
/// holds from its first, though it was asked for none of them before.
#[test]
#[cfg(feature = "async")]
fn a_returning_route_resumes_past_the_head_held_since() {
	let routes = Producer::new();
	let track = logical(&routes);
	let a = copy();
	routes.serve(a.consume());
	let mut sub = subscribe(&track, HOUR);
	// Lands on the first route without its head, so no copy holds the group from its first.
	let track::Received::Group(mut tail) = a.create_group_at(group::Info { start: 0 }, 1, 0..0).unwrap() else {
		panic!("nothing else holds the group");
	};
	tail.write_frame(Frame::new(ts(1), b"b".as_ref())).unwrap();
	let _reading = recv(&mut sub);
	let b = copy();
	routes.serve(b.consume());
	assert_eq!(a.subscription().unwrap().resume, None);
	let mut whole = b.create_empty(group::Info { start: 0 }).unwrap();
	whole.write_frame(Frame::new(ts(0), b"a".as_ref())).unwrap();
	whole.write_frame(Frame::new(ts(1), b"b".as_ref())).unwrap();
	routes.serve(a.consume());
	assert_eq!(a.subscription().unwrap().resume, Some(Position::new(0, 2)));
}

/// Read a fetched group from frame 0, which must already be cached.
#[cfg(feature = "async")]
fn read_cached(track: &track::Consumer, key: u64) -> Vec<Vec<u8>> {
	let mut group = track
		.fetch_group(key, None)
		.now_or_never()
		.expect("the whole group is cached")
		.unwrap();
	std::iter::from_fn(|| read(&mut group)).collect()
}

/// The replacement adopts the head the failed route received, so its cache holds the
/// whole group, as on a relay that never saw the route change.
#[test]
#[cfg(feature = "async")]
fn a_failed_route_hands_its_head_to_the_replacement() {
	let routes = Producer::new();
	let logical = logical(&routes);
	let a = copy();
	routes.serve(a.consume());
	let mut sub = subscribe(&logical, Duration::from_secs(10));

	let mut open = a.create_empty(group::Info { start: 0 }).unwrap();
	open.write_frame(Frame::new(ts(0), b"a".as_ref())).unwrap();
	open.write_frame(Frame::new(ts(1), b"b".as_ref())).unwrap();
	let mut reading = recv(&mut sub);
	assert_eq!(read(&mut reading), Some(b"a".to_vec()));
	let mut plain = open.consume();
	open.handle().abort(Error::Dropped).unwrap();
	assert!(
		matches!(plain.read_frame().now_or_never(), Some(Err(Error::Dropped))),
		"a plain consumer reads the abort, not the head"
	);

	let b = copy();
	let dynamic = b.requests();
	routes.serve(b.consume());
	assert_eq!(read(&mut reading), Some(b"b".to_vec()));
	assert!(reading.read_frame().now_or_never().is_none());
	let request = dynamic.requested_fill_group().now_or_never().unwrap().unwrap();
	assert_eq!((request.key(), request.frame_start()), (0, 2));
	let mut rest = request.accept(None).unwrap().expect("a fresh group");
	rest.write_frame(Frame::new(ts(2), b"c".as_ref())).unwrap();
	rest.finish().unwrap();
	assert_eq!(read(&mut reading), Some(b"c".to_vec()));
	assert_eq!(read(&mut reading), None);

	let whole = [b"a".to_vec(), b"b".to_vec(), b"c".to_vec()];
	assert_eq!(read_cached(&b.consume(), 0), whole);
	assert_eq!(read_cached(&logical.consume(), 0), whole);
	assert!(
		dynamic.requested_fill_group().now_or_never().is_none(),
		"no second fetch"
	);
}

/// A fetched reader whose copy shed the frame it reads next gets `Evicted`, rather than
/// recovering onto the same copy again.
#[test]
#[cfg(feature = "async")]
fn a_fetched_reader_past_a_shed_front_gets_evicted() {
	let routes = Producer::new();
	let a = copy();
	routes.serve(a.consume());
	let mut open = a.create_empty(group::Info { start: 0 }).unwrap();
	open.write_frame(Frame::new(ts(0), b"a".as_ref())).unwrap();
	let mut fetched = logical(&routes)
		.consume()
		.fetch_group(0, None)
		.now_or_never()
		.unwrap()
		.unwrap();
	assert_eq!(read(&mut fetched), Some(b"a".to_vec()));
	for _ in 0..40 {
		open.write_frame(Frame::new(ts(0), vec![0u8; 1 << 20])).unwrap();
	}
	let res = fetched.read_frame().now_or_never().expect("not parked");
	assert!(matches!(res, Err(Error::Stream(StreamError::Evicted))), "{res:?}");
}

/// A group first read while only one copy existed is still backed by a later copy that
/// holds it, so a failure continues from that copy instead of waiting out the budget.
#[test]
#[cfg(feature = "async")]
fn a_group_read_from_a_single_route_keeps_its_backup() {
	let routes = Producer::new();
	let logical = logical(&routes);
	let a = copy();
	routes.serve(a.consume());
	let mut sub = subscribe(&logical, Duration::from_secs(10));

	let mut open = a.create_empty(group::Info { start: 0 }).unwrap();
	open.write_frame(Frame::new(ts(0), b"a".as_ref())).unwrap();
	let mut reading = recv(&mut sub);
	assert_eq!(read(&mut reading), Some(b"a".to_vec()));

	// B holds the whole group, then its route fails, keeping it.
	let b = copy();
	let mut whole = b.create_empty(group::Info { start: 0 }).unwrap();
	whole.write_frame(Frame::new(ts(0), b"a".as_ref())).unwrap();
	whole.write_frame(Frame::new(ts(1), b"b".as_ref())).unwrap();
	whole.finish_at(2).unwrap();
	routes.serve(b.consume());
	assert!(
		sub.poll_recv_group(&kio::Waiter::noop()).is_pending(),
		"B replays only group 0"
	);
	b.abort(Error::Stream(StreamError::Session(SessionError::Cancel)))
		.unwrap();

	// C lacks the group; reading later ones from it lets go of what nothing needs, however
	// many it hands out meanwhile.
	let c = copy();
	for key in 1..9 {
		write(&c, key);
	}
	routes.serve(c.consume());
	assert_eq!(drain(&mut sub, false), (1..9).rev().collect::<Vec<_>>());

	open.handle()
		.abort(Error::Stream(StreamError::Session(SessionError::Cancel)))
		.unwrap();
	a.abort(Error::Stream(StreamError::Session(SessionError::Cancel)))
		.unwrap();
	assert_eq!(read(&mut reading), Some(b"b".to_vec()));
	assert_eq!(read(&mut reading), None);
}

/// A front's reader reports the serving copy's largest only within its cap.
#[test]
#[cfg(feature = "async")]
fn largest_honours_the_cap_on_the_serving_copy() {
	let routes = Producer::new();
	let logical = logical(&routes);
	let a = copy();
	routes.serve(a.consume());
	let mut sub = subscribe(&logical, HOUR);
	for key in 0..5 {
		write(&a, key);
	}
	sub.set_range(..3);
	assert!(sub.largest().now_or_never().is_none(), "the largest is past the cap");
	sub.set_range(..);
	assert_eq!(sub.largest().now_or_never(), Some(Some(Position::group(4))));
}

/// A front's reader whose start time is past the serving copy's edge starts at the group
/// containing it, so it reports that copy's largest, as a plain reader of the copy does.
#[test]
#[cfg(feature = "async")]
fn largest_honours_the_subscription_start_on_the_serving_copy() {
	let routes = Producer::new();
	let logical = logical(&routes);
	let a = copy();
	routes.serve(a.consume());
	let subscription = Subscription::default().with_max(HOUR).with_range(8..);
	let mut sub = logical
		.consume()
		.subscribe(subscription.clone())
		.now_or_never()
		.unwrap()
		.unwrap();
	for key in 0..5 {
		write(&a, key);
	}
	let mut plain = a.consume().subscribe(subscription).now_or_never().unwrap().unwrap();
	assert_eq!(plain.largest().now_or_never(), Some(Some(Position::group(4))));
	assert_eq!(sub.largest().now_or_never(), Some(Some(Position::group(4))));
	write(&a, 8);
	assert_eq!(sub.largest().now_or_never(), Some(Some(Position::group(8))));
}

/// A track reader waiting before any route serves is woken by the first one's frame.
/// The front ending the track ends the stream, though the copy's producer stays open.
#[test]
fn largest_ends_with_the_route() {
	let routes = Producer::new();
	let mut consumer = logical(&routes).consume();
	let a = copy();
	routes.serve(a.consume());
	write(&a, 5);
	let noop = kio::Waiter::noop();
	assert_eq!(consumer.poll_largest(&noop), Poll::Ready(Some(Position::group(5))));
	assert!(consumer.poll_largest(&noop).is_pending(), "the copy is still open");

	routes.end(Ok(()));
	assert_eq!(consumer.poll_largest(&noop), Poll::Ready(None));
	drop(a);
}

/// The track holds a group once its serving copy does, whichever copy that is.
#[test]
fn grouped_waits_for_the_serving_copy_to_hold_a_group() {
	let routes = Producer::new();
	let consumer = routes.consume();
	let noop = kio::Waiter::noop();
	assert!(consumer.poll_past(None, &noop).is_pending(), "no copy serves");
	let a = copy();
	routes.serve(a.consume());
	assert!(consumer.poll_past(None, &noop).is_pending(), "the copy holds no group");
	write(&a, 0);
	assert!(consumer.poll_past(None, &noop).is_ready());
}

/// Once the front concluded, the largest follows the last copy and ends with it, or at
/// once when no copy is left.
#[test]
fn largest_ends_with_the_last_copy_once_the_front_concluded() {
	let routes = Producer::new();
	let mut consumer = logical(&routes).consume();
	let a = copy();
	routes.serve(a.consume());
	write(&a, 5);
	let noop = kio::Waiter::noop();
	assert_eq!(consumer.poll_largest(&noop), Poll::Ready(Some(Position::group(5))));
	routes.conclude();
	assert!(consumer.poll_largest(&noop).is_pending(), "the last copy is still open");
	drop(a);
	assert_eq!(consumer.poll_largest(&noop), Poll::Ready(None));

	let routes = Producer::new();
	let mut consumer = logical(&routes).consume();
	drop(routes);
	assert_eq!(consumer.poll_largest(&noop), Poll::Ready(None));
}

#[test]
fn largest_waits_for_a_serving_copy() {
	use std::sync::atomic::{AtomicBool, Ordering};

	struct Flag(AtomicBool);
	impl futures_util::task::ArcWake for Flag {
		fn wake_by_ref(flag: &Arc<Self>) {
			flag.0.store(true, Ordering::SeqCst);
		}
	}

	let routes = Producer::new();
	let mut consumer = logical(&routes).consume();
	let flag = Arc::new(Flag(AtomicBool::new(false)));
	let waiter = kio::Waiter::new(futures_util::task::waker(flag.clone()));
	assert!(consumer.poll_largest(&waiter).is_pending());

	let a = copy();
	routes.serve(a.consume());
	assert!(flag.0.load(Ordering::SeqCst), "the serving copy woke the reader");
	assert!(consumer.poll_largest(&waiter).is_pending(), "it has no group yet");
	write(&a, 5);
	assert_eq!(
		consumer.poll_largest(&kio::Waiter::noop()),
		Poll::Ready(Some(Position::group(5)))
	);

	// Waiting on the serving copy, the reader still wakes for a replacement.
	assert!(consumer.poll_largest(&waiter).is_pending());
	flag.0.store(false, Ordering::SeqCst);
	let b = copy();
	write(&b, 7);
	routes.serve(b.consume());
	assert!(flag.0.load(Ordering::SeqCst), "the replacement woke the reader");
	assert_eq!(
		consumer.poll_largest(&kio::Waiter::noop()),
		Poll::Ready(Some(Position::group(7)))
	);
}

/// Where the live feed starts waits for a serving copy, and wakes when one is served. With
/// none left to come, it is unknown.
#[test]
#[cfg(feature = "async")]
fn the_live_start_waits_for_a_serving_copy() {
	for served in [true, false] {
		let routes = Producer::new();
		let logical = logical(&routes);
		let mut sub = subscribe(&logical, HOUR);
		let wake = Arc::new(Wake::default());
		let waiter = kio::Waiter::new(wake.clone().into());
		assert!(sub.poll_start(&waiter).is_pending(), "served={served}");
		if !served {
			drop(routes);
			assert_eq!(sub.poll_start(&fresh()), Poll::Ready(None));
			continue;
		}
		let a = copy();
		routes.serve(a.consume());
		assert!(
			wake.0.load(std::sync::atomic::Ordering::Relaxed),
			"the new copy wakes the read"
		);
		assert!(sub.poll_start(&fresh()).is_ready());
	}
}

/// A budget that never writes off a group in these tests.
const HOUR: Duration = Duration::from_secs(3600);

/// Write a finished one-frame group, presented at its key in milliseconds.
fn write(track: &track::Producer, key: u64) {
	let mut group = track.create_empty(group::Info { start: key }).unwrap();
	group.write_frame(Frame::new(ts(key), b"x".as_ref())).unwrap();
	group.finish().unwrap();
}

/// As a plain read does, one through a front that refused every group behind the one waiting for a
/// stream wakes for a better one landing on its route.
#[test]
#[cfg(feature = "async")]
fn a_refused_front_read_wakes_for_a_group_that_outranks_the_waiting_one() {
	let routes = Producer::new();
	let logical = logical(&routes);
	let a = copy();
	routes.serve(a.consume());
	let mut sub = subscribe(&logical, Duration::from_secs(1));
	for key in 0..4 {
		write(&a, key);
	}
	for newest in [3, 2] {
		let Poll::Ready(Ok(Some(group))) = sub.poll_recv_group_above(None, &kio::Waiter::noop()) else {
			panic!("a group")
		};
		assert_eq!(group.start, newest);
	}
	let wake = Arc::new(Wake::default());
	let waiter = kio::Waiter::new(wake.clone().into());
	assert!(
		sub.poll_recv_group_above(Some(2), &waiter).is_pending(),
		"group 1 ranks lower"
	);
	wake.0.store(false, std::sync::atomic::Ordering::Relaxed);
	write(&a, 4);
	assert!(
		wake.0.load(std::sync::atomic::Ordering::Relaxed),
		"nothing woke the read"
	);
	let Poll::Ready(Ok(Some(group))) = sub.poll_recv_group_above(Some(2), &waiter) else {
		panic!("the newest outranks the waiting one")
	};
	assert_eq!(group.start, 4);
}

/// Append group `key`, which says every key below it never produced is skipped.
fn append(track: &track::Producer, key: u64) {
	let mut group = track.append_empty(ts(key)).unwrap();
	group.write_frame(Frame::new(ts(key), b"x".as_ref())).unwrap();
	group.finish().unwrap();
}

/// Move `track`'s wall clock on by `duration`.
fn elapse(track: &track::Producer, duration: Duration) {
	track.broadcast().pool.step(duration);
}

/// A budget the tests pass with [`elapse`], so a key never produced is given up.
const SHORT: Duration = Duration::from_millis(50);

/// The group a peek reserves, to take later.
fn peek(sub: &mut track::Subscriber, ordered: bool) -> track::Reserved {
	let Poll::Ready(Ok(Some(reserved))) = sub.poll_peek_group(&mut track::Scan::next(ordered), &kio::Waiter::noop())
	else {
		panic!("a group to reserve")
	};
	reserved
}

/// Every group the reader hands out right now.
fn drain(sub: &mut track::Subscriber, ordered: bool) -> Vec<u64> {
	let mut keys = Vec::new();
	loop {
		let res = match ordered {
			true => sub.poll_next_group(&kio::Waiter::noop()),
			false => sub.poll_recv_group(&kio::Waiter::noop()),
		};
		let Poll::Ready(Ok(Some(group))) = res else {
			return keys;
		};
		keys.push(group.start);
	}
}

/// A gap the serving copy reported and the ordered read holds behind a lower group still
/// owed stands across a switch: the replaced copy still delivers that group, and the gap
/// follows it. The reader's window spans every copy, not just the serving one, which starts
/// at the switch's boundary.
#[test]
#[cfg(feature = "async")]
fn a_replaced_copys_stale_gap_stands_once_the_read_widens() {
	for (switched, widened) in [(true, true), (true, false), (false, false)] {
		let case = format!("switched={switched} widened={widened}");
		let routes = Producer::new();
		let logical = logical(&routes);
		let a = received_copy();
		a.anchored();
		let dynamic = a.requests();
		routes.serve(a.consume());
		write(&a, 998);
		write(&a, 2000);
		a.give_up(1000..1500, track::Hole::stale(Duration::from_secs(10)));
		let mut ordered = logical
			.consume()
			.subscribe(Subscription::default().with_max(Duration::from_secs(1)))
			.now_or_never()
			.unwrap()
			.unwrap()
			.with_range(998..1500)
			.ordered();
		let read = |ordered: &mut track::Ordered| -> Vec<String> {
			let mut items = Vec::new();
			while let Poll::Ready(Ok(Some(item))) = ordered.poll_next_item(&kio::Waiter::noop()) {
				items.push(match item {
					track::Item::Group(group) => format!("group {}", group.start),
					track::Item::Gap { range, .. } => format!("gap {range:?}"),
				});
			}
			items
		};
		assert_eq!(read(&mut ordered), ["group 998"], "{case}");
		let fill = dynamic
			.requested_fill()
			.now_or_never()
			.expect("asked")
			.unwrap()
			.expect("a live track");
		assert_eq!(fill.start().group..fill.end(), 1000..1500, "{case}");
		fill.refuse_groups(1000..1500, Error::Stream(StreamError::Old));
		assert_eq!(
			read(&mut ordered),
			Vec::<String>::new(),
			"{case}: the gap waits behind 999"
		);

		if switched {
			// A newer route gives the run up for good, held back while the old one may deliver 999.
			let b = received_copy();
			routes.serve(b.consume());
			b.drop_groups(1000..1500);
			assert_eq!(read(&mut ordered), Vec::<String>::new(), "{case}");
		}
		if widened {
			ordered.update(ordered.subscription().with_max(None)).unwrap();
			assert_eq!(read(&mut ordered), Vec::<String>::new(), "{case}");
		}
		write(&a, 999);
		assert_eq!(read(&mut ordered), ["group 999", "gap 1000..1500"], "{case}");
	}
}

/// A front folds past a group its upstream gave up as stale, on the copy still serving or one it
/// replaced, and asks for it again once the reader widens past the budget that gave it up. An
/// ordered read never goes back.
#[test]
#[cfg(feature = "async")]
fn a_front_asks_again_for_a_stale_group_it_folded_past() {
	let budget = Duration::from_secs(5);
	for ordered in [false, true] {
		for switched in [false, true] {
			// A verdict under a narrower budget than the reader's leaves its own standing.
			for (named, max, reopens) in [
				(budget, None, true),
				(budget, Some(budget * 4), true),
				(budget, Some(budget), false),
				(budget, Some(budget / 2), false),
				(budget / 2, None, true),
				(budget / 2, Some(budget), false),
			] {
				let case = format!("ordered={ordered} switched={switched} named={named:?} max={max:?}");
				let routes = Producer::new();
				let logical = logical(&routes);
				let a = received_copy();
				let mut serving = a.requests();
				routes.serve(a.consume());
				let all = track::Range::ALL.with_order(track::Order::Ascending);
				let live = Subscription::default().with_ranges([all]);
				let mut sub = subscribe_to(logical.consume(), budget);
				sub.update(live.clone().with_max(budget)).unwrap();
				a.give_up(0..2000, track::Hole::stale(named));
				write(&a, 2000);
				a.skip_groups(2001..7000);
				write(&a, 7000);
				assert_eq!(drain(&mut sub, ordered), [2000, 7000], "{case}");
				let b = received_copy();
				if switched {
					serving = b.requests();
					routes.serve(b.consume());
					b.give_up(0..2000, track::Hole::stale(named));
				}
				// Past the budget of both, so handing them out folds what lies below 2000. A copy that
				// lacks 7000 proves it by the later one alone.
				for (after, key) in [(7001, 14_000), (14_001, 20_000)] {
					let serving = if switched { &b } else { &a };
					serving.skip_groups(after..key);
					write(serving, key);
					assert_eq!(drain(&mut sub, ordered), [key], "{case}");
				}
				assert!(sub.record().delivered.covers(0..2001), "{case}: folded");
				let asked = || {
					std::iter::from_fn(|| match serving.poll_requested_fill(&kio::Waiter::noop()) {
						Poll::Ready(Ok(Some(fill))) => Some(fill.start().group..fill.end()),
						_ => None,
					})
					.any(|asked| asked.contains(&1000))
				};
				assert_eq!(drain(&mut sub, ordered), Vec::<u64>::new(), "{case}");
				assert!(!asked(), "{case}: asked before");
				assert!(sub.record().delivered.covers(0..2001), "{case}: stays folded");
				sub.update(live.with_max(max)).unwrap();
				assert_eq!(drain(&mut sub, ordered), Vec::<u64>::new(), "{case}");
				assert_eq!(asked(), reopens && !ordered, "{case}: asked");
			}
		}
	}
}

/// A front brings back what a finite budget skipped below a resumed copy's floor once its reader
/// widens to an unlimited one, though the track's max age clamps both alike.
#[test]
#[cfg(feature = "async")]
fn a_front_widened_to_unlimited_gets_what_the_floor_skipped() {
	for ordered in [false, true] {
		for finite in [20, 30, 60] {
			let case = format!("ordered={ordered} finite={finite}");
			let info = crate::track::Info::timed().with_max_age(Duration::from_secs(30));
			let routes = Producer::new();
			let logical = track::RouteRequest::new(Arc::new(broadcast::Info::default()), "video", routes.consume())
				.accept(info.clone());
			let mut a = track::Producer::new(Arc::new(broadcast::Info::default()), "video", info);
			a.received();
			for key in 0..4 {
				write(&a, key);
			}
			a.set_idle();
			a.start_at(8).unwrap();
			a.set_live(Some(crate::track::Position::group(8)), Some(false), None)
				.unwrap();
			write(&a, 8);
			routes.serve(a.consume());
			let join = Subscription::default().with_ranges([track::Range::ALL.with_end(2)]);
			let subscribing = logical
				.consume()
				.subscribe(join.clone().with_max(Duration::from_secs(finite)));
			let mut sub = subscribing.now_or_never().unwrap().unwrap();
			assert_eq!(drain(&mut sub, ordered), Vec::<u64>::new(), "{case}");
			sub.update(join.clone().with_max(Duration::from_secs(finite * 2)))
				.unwrap();
			assert_eq!(drain(&mut sub, ordered), Vec::<u64>::new(), "{case}: wider");
			sub.update(join.with_max(None)).unwrap();
			let mut got = drain(&mut sub, ordered);
			got.sort_unstable();
			let want = if ordered { vec![] } else { vec![0, 1, 2] };
			assert_eq!(got, want, "{case}: unlimited");
		}
	}
}

/// The floor is its copy's alone: a front that folded past what it skipped reads those groups from
/// a later route without one, once its reader widens past the budget it skipped them under.
#[test]
#[cfg(feature = "async")]
fn a_front_widened_after_a_switch_gets_what_the_floor_skipped() {
	for (max, below) in [(5, vec![]), (60, vec![0, 1000, 2000])] {
		let routes = Producer::new();
		let logical = logical(&routes);
		let mut resumed = received_copy();
		for key in [0, 1000, 2000] {
			write(&resumed, key);
		}
		resumed.set_idle();
		resumed.start_at(8000).unwrap();
		(resumed.set_live(Some(track::Position::group(8000)), Some(false), None)).unwrap();
		write(&resumed, 8000);
		routes.serve(resumed.consume());
		let live = |max| {
			let all = track::Range::ALL.with_order(track::Order::Ascending);
			Subscription::default()
				.with_ranges([all])
				.with_max(Duration::from_secs(max))
		};
		let mut sub = subscribe_to(logical.consume(), Duration::from_secs(5));
		sub.update(live(5)).unwrap();
		assert_eq!(drain(&mut sub, false), [8000]);
		for (after, key) in [(8001, 20_000), (20_001, 26_000)] {
			resumed.skip_groups(after..key);
			write(&resumed, key);
			assert_eq!(drain(&mut sub, false), [key]);
		}
		assert!(sub.record().delivered.covers(0..8001), "folded");
		let whole = received_copy();
		for key in [0, 1000, 2000, 8000, 20_000, 26_000] {
			write(&whole, key);
		}
		routes.serve(whole.consume());
		assert_eq!(drain(&mut sub, false), Vec::<u64>::new());
		sub.update(live(max)).unwrap();
		let mut got = drain(&mut sub, false);
		got.sort_unstable();
		assert_eq!(got, below, "max={max}");
	}
}

/// While the copy whose floor skipped a group serves on, a wider finite budget reopens nothing its
/// front folded past. A later copy with a lower floor gives back only what lies at or above that
/// one, and an unlimited budget the rest.
#[test]
#[cfg(feature = "async")]
fn a_front_widened_on_a_floored_copy_waits_for_one_with_a_lower_floor() {
	// A copy resumed at 8000 past a gap after `cached`, its last group before that.
	let resumed_past = |cached: &[u64]| {
		let mut copy = received_copy();
		for key in cached {
			write(&copy, *key);
		}
		copy.set_idle();
		copy.start_at(8000).unwrap();
		(copy.set_live(Some(track::Position::group(8000)), Some(false), None)).unwrap();
		write(&copy, 8000);
		copy
	};
	let routes = Producer::new();
	let logical = logical(&routes);
	let high = resumed_past(&[0, 1000, 2000]);
	assert_eq!(high.consume().live_floor(), 2001);
	let requests = high.requests();
	routes.serve(high.consume());
	let live = |max| {
		let all = track::Range::ALL.with_order(track::Order::Ascending);
		Subscription::default().with_ranges([all]).with_max(max)
	};
	let mut sub = subscribe_to(logical.consume(), Duration::from_secs(5));
	sub.update(live(Some(Duration::from_secs(5)))).unwrap();
	assert_eq!(drain(&mut sub, false), [8000]);
	for (after, key) in [(8001, 20_000), (20_001, 26_000)] {
		high.skip_groups(after..key);
		write(&high, key);
		assert_eq!(drain(&mut sub, false), [key]);
	}
	assert!(sub.record().delivered.covers(0..8001), "folded");
	sub.update(live(Some(Duration::from_secs(60)))).unwrap();
	assert_eq!(drain(&mut sub, false), Vec::<u64>::new());
	assert!(sub.record().delivered.covers(0..8001), "stays folded");
	assert!(
		requests.poll_requested_fill(&kio::Waiter::noop()).is_pending(),
		"nothing is asked for again"
	);

	let low = resumed_past(&[0]);
	for key in [1000, 2000, 20_000, 26_000] {
		write(&low, key);
	}
	assert_eq!(low.consume().live_floor(), 1);
	routes.serve(low.consume());
	let mut got = drain(&mut sub, false);
	got.sort_unstable();
	assert_eq!(got, [1000, 2000], "above the lower floor");
	sub.update(live(None)).unwrap();
	assert_eq!(drain(&mut sub, false), [0], "unlimited");
}

/// A front's ordered read holding a group behind a gap waits while an update's time start
/// may still place at it, then hands it out if the start lands at it, else passes it.
/// Mirrors the plain `a_held_group_waits_for_a_time_start_that_may_place_at_it`.
#[test]
fn a_fronts_held_group_waits_for_a_time_start_that_may_place_at_it() {
	for placed in [2, 4] {
		let routes = Producer::new();
		let logical = logical(&routes);
		let a = received_copy();
		a.anchored();
		routes.serve(a.consume());
		let mut ordered = logical
			.consume()
			.subscribe(Subscription::default().with_max(None))
			.now_or_never()
			.unwrap()
			.unwrap()
			.ordered();
		// Up to `most` items now.
		let take = |ordered: &mut track::Ordered, most: usize| -> Vec<String> {
			let mut items = Vec::new();
			while items.len() < most
				&& let Poll::Ready(Ok(Some(item))) = ordered.poll_next_item(&kio::Waiter::noop())
			{
				items.push(match item {
					track::Item::Group(group) => format!("group {}", group.start),
					track::Item::Gap { range, .. } => format!("gap {range:?}"),
				});
			}
			items
		};
		let read = |ordered: &mut track::Ordered| take(ordered, usize::MAX);
		write(&a, 0);
		a.drop_groups(1..2);
		write(&a, 2);
		// Group 2 is held behind the gap.
		assert_eq!(take(&mut ordered, 2), ["group 0", "gap 1..2"], "placed at {placed}");
		let start = crate::track::Range {
			start: crate::track::Start::Time(5),
			end: None,
			..Default::default()
		};
		ordered
			.update(Subscription::default().with_ranges([start]).with_max(None))
			.unwrap();
		assert_eq!(
			read(&mut ordered),
			Vec::<String>::new(),
			"placed at {placed}: group 2 may contain time 5"
		);
		a.time_starts([(5, Some(placed))]);
		if placed == 2 {
			assert_eq!(read(&mut ordered), ["group 2"]);
		} else {
			a.skip_groups(3..4);
			write(&a, 4);
			assert_eq!(read(&mut ordered), ["group 4"]);
		}
	}
}

/// A front's key-order reader reports a run its copy gave up before the group above it,
/// even when both land before the next read, exactly as a reader of the copy itself does.
/// On a copy whose wire reports where each range starts, the upstream places the time start
/// first. A received stale verdict that does not settle the reader is unknown to it, and with
/// no fill to ask, the reader gives the run up itself. Mirrored by the JS "a front's ordered
/// read reports a drop landing with the group above it", which reads an anchored copy.
#[test]
fn a_fronts_ordered_reader_reports_a_drop_landing_with_the_group_above_it() {
	// Every item a key-order reader hands out right now.
	fn read(ordered: &mut track::Ordered) -> Vec<String> {
		let mut items = Vec::new();
		while let Poll::Ready(Ok(Some(item))) = ordered.poll_next_item(&kio::Waiter::noop()) {
			items.push(match item {
				track::Item::Group(group) => format!("group {}", group.start),
				track::Item::Gap { range, .. } => format!("gap {range:?}"),
			});
		}
		items
	}
	let holes = [
		track::Hole::Drop,
		track::Hole::stale(HOUR),
		// A stale verdict wider than this reader remains unresolved until the upstream places it.
		track::Hole::stale(HOUR + HOUR),
		track::Hole::superseded(),
	];
	for anchored in [false, true] {
		// The copy's own lowest group, if any, and where the read starts.
		for (below, from) in [(None, 0), (None, 1), (Some(0), 1)] {
			for hole in &holes {
				for answered in [false, true] {
					if (!anchored || below.is_none()) && !answered {
						continue;
					}
					let case = format!("anchored {anchored}, {hole:?}, {below:?} from {from}, answered {answered}");
					let routes = Producer::new();
					let logical = logical(&routes);
					let a = received_copy();
					if anchored {
						a.anchored();
					}
					if let Some(key) = below {
						write(&a, key);
					}
					routes.serve(a.consume());
					let range = if anchored {
						track::Range {
							start: track::Start::Time(from),
							..Default::default()
						}
					} else {
						track::Range::groups(from..)
					};
					let subscription = Subscription::default().with_ranges([range]).with_max(HOUR);
					let front = logical.consume().subscribe(subscription.clone());
					let mut front = front.now_or_never().unwrap().unwrap().ordered();
					let plain = a.consume().subscribe(subscription);
					let mut plain = plain.now_or_never().unwrap().unwrap().ordered();
					// The upstream places time `from` at the group below it, else at `from` itself. A
					// copy resolving starts against what it holds places it there itself.
					if anchored && answered {
						assert_eq!(read(&mut front), Vec::<String>::new(), "front: {case}");
						assert_eq!(read(&mut plain), Vec::<String>::new(), "plain: {case}");
						a.time_starts([(from, Some(below.unwrap_or(from)))]);
					}
					let first: Vec<String> = if answered {
						below.iter().map(|key| format!("group {key}")).collect()
					} else {
						Vec::new()
					};
					assert_eq!(read(&mut front), first, "front: {case}");
					assert_eq!(read(&mut plain), first, "plain: {case}");
					a.give_up(from..4, hole.clone());
					write(&a, 4);
					if !answered {
						assert_eq!(read(&mut front), Vec::<String>::new(), "front: {case}");
						assert_eq!(read(&mut plain), Vec::<String>::new(), "plain: {case}");
						a.time_starts([(from, Some(below.unwrap()))]);
					}
					let expected = if answered {
						vec![format!("gap {:?}", from..4), "group 4".to_string()]
					} else {
						vec![
							format!("group {}", below.unwrap()),
							format!("gap {:?}", from..4),
							"group 4".to_string(),
						]
					};
					let (front, plain) = (read(&mut front), read(&mut plain));
					assert_eq!(front, plain, "front vs plain: {case}");
					assert_eq!(front, expected, "front: {case}");
				}
			}
		}
	}
}

/// A copy whose wire reports where each range starts, holding nothing below a time start,
/// places it only where its upstream answers: a later drop and group leave the read waiting,
/// since the upstream may place the start below them. Mirrored by the JS "a sparse received
/// copy waits for its upstream to place a time start".
#[test]
fn a_sparse_anchored_copy_waits_for_its_upstream_to_place_a_time_start() {
	let a = received_copy();
	a.anchored();
	let subscription = Subscription::default()
		.with_ranges([track::Range::groups(1..)])
		.with_max(HOUR);
	let ordered = a.consume().subscribe(subscription);
	let mut ordered = ordered.now_or_never().unwrap().unwrap().ordered();
	a.drop_groups(1..4);
	write(&a, 4);
	assert!(ordered.poll_next_item(&kio::Waiter::noop()).is_pending());
	a.time_starts([(1, Some(1))]);
	let Poll::Ready(Ok(Some(track::Item::Gap { range, .. }))) = ordered.poll_next_item(&kio::Waiter::noop()) else {
		panic!("expected a gap");
	};
	assert_eq!(range, 1..4);
	let Poll::Ready(Ok(Some(track::Item::Group(group)))) = ordered.poll_next_item(&kio::Waiter::noop()) else {
		panic!("expected group 4");
	};
	assert_eq!(group.start, 4);
}

/// A front's held group with no end of its own is bounded by the next key its copies hold,
/// so a time start past that key holds back none of the groups another range covers.
/// Mirrors the plain `a_held_groups_successor_rules_out_a_time_start_past_it`.
#[test]
fn a_fronts_held_groups_successor_rules_out_a_time_start_past_it() {
	let routes = Producer::new();
	let logical = logical(&routes);
	let a = received_copy();
	a.anchored();
	routes.serve(a.consume());
	let mut ordered = logical
		.consume()
		.subscribe(Subscription::default().with_max(None))
		.now_or_never()
		.unwrap()
		.unwrap()
		.ordered();
	let read = |ordered: &mut track::Ordered, most: usize| -> Vec<String> {
		let mut items = Vec::new();
		while items.len() < most
			&& let Poll::Ready(Ok(Some(item))) = ordered.poll_next_item(&kio::Waiter::noop())
		{
			items.push(match item {
				track::Item::Group(group) => format!("group {}", group.start),
				track::Item::Gap { range, .. } => format!("gap {range:?}"),
			});
		}
		items
	};
	write(&a, 0);
	a.drop_groups(1..2);
	write(&a, 2);
	a.skip_groups(3..4);
	write(&a, 4);
	// Group 2 is held behind the gap.
	assert_eq!(read(&mut ordered, 2), ["group 0", "gap 1..2"]);
	let both = Subscription::default()
		.with_ranges([4, 5].map(|time| crate::track::Range {
			start: crate::track::Start::Time(time),
			end: None,
			..Default::default()
		}))
		.with_max(None);
	ordered.update(both).unwrap();
	// Time 5 lies in group 4 or later, never in group 2.
	assert_eq!(read(&mut ordered, usize::MAX), ["group 4"]);
}

/// A front's held group with no end of its own is bounded by the next key its copies hold,
/// not that group's first timestamp: a time start between the two may still place at the
/// held group.
#[test]
fn a_fronts_held_groups_successor_bounds_it_by_key() {
	let routes = Producer::new();
	let logical = logical(&routes);
	let a = received_copy();
	a.anchored();
	routes.serve(a.consume());
	let mut ordered = logical
		.consume()
		.subscribe(Subscription::default().with_max(None))
		.now_or_never()
		.unwrap()
		.unwrap()
		.ordered();
	let read = |ordered: &mut track::Ordered, most: usize| -> Vec<String> {
		let mut items = Vec::new();
		while items.len() < most
			&& let Poll::Ready(Ok(Some(item))) = ordered.poll_next_item(&kio::Waiter::noop())
		{
			items.push(match item {
				track::Item::Group(group) => format!("group {}", group.start),
				track::Item::Gap { range, .. } => format!("gap {range:?}"),
			});
		}
		items
	};
	write(&a, 0);
	a.drop_groups(1..2);
	write(&a, 2);
	let mut ten = a.create_empty(group::Info { start: 10 }).unwrap();
	ten.write_frame(Frame::new(ts(4), b"x".as_ref())).unwrap();
	ten.finish().unwrap();
	// Group 2 is held behind the gap.
	assert_eq!(read(&mut ordered, 2), ["group 0", "gap 1..2"]);
	let both = Subscription::default()
		.with_ranges([5, 10].map(|time| crate::track::Range {
			start: crate::track::Start::Time(time),
			end: None,
			..Default::default()
		}))
		.with_max(None);
	ordered.update(both).unwrap();
	a.time_starts([(10, Some(10))]);
	// Time 10 places at group 10, but group 2 goes first if time 5 lies in it.
	assert_eq!(
		read(&mut ordered, usize::MAX),
		Vec::<String>::new(),
		"time 5 may lie in group 2"
	);
	a.time_starts([(5, Some(2))]);
	assert_eq!(read(&mut ordered, usize::MAX), ["group 2"]);
}

/// A front's ordered read holding a group runs its cursor and meets the serving copy's fatal
/// abort, but hands out the group first when the ranges cover it, then fails: whether it
/// held the group for a gap alone, or for a time start the abort then places at it.
#[test]
fn a_fronts_held_group_goes_out_before_its_copys_fatal_abort() {
	for update in [false, true] {
		let routes = Producer::new();
		let logical = logical(&routes);
		let a = received_copy();
		a.anchored();
		routes.serve(a.consume());
		let since = |time| {
			Subscription::default()
				.with_ranges([crate::track::Range {
					start: crate::track::Start::Time(time),
					end: None,
					..Default::default()
				}])
				.with_max(None)
		};
		let mut ordered = logical
			.consume()
			.subscribe(since(0))
			.now_or_never()
			.unwrap()
			.unwrap()
			.ordered();
		let noop = kio::Waiter::noop();
		let next = |ordered: &mut track::Ordered| match ordered.poll_next_item(&noop) {
			Poll::Ready(Ok(Some(track::Item::Group(group)))) => format!("group {}", group.start),
			Poll::Ready(Ok(Some(track::Item::Gap { range, .. }))) => format!("gap {range:?}"),
			Poll::Ready(Err(err)) => format!("error {err:?}"),
			Poll::Ready(Ok(None)) => "end".into(),
			Poll::Pending => "pending".into(),
		};
		write(&a, 0);
		a.drop_groups(1..2);
		let mut open = a.create_empty(group::Info { start: 2 }).unwrap();
		open.write_frame(Frame::new(ts(2), b"x".as_ref())).unwrap();
		open.finish().unwrap();
		assert_eq!(next(&mut ordered), "group 0");
		// Group 2 is held behind the gap.
		assert_eq!(next(&mut ordered), "gap 1..2");
		if update {
			ordered.update(since(5)).unwrap();
			assert_eq!(next(&mut ordered), "pending", "group 2 may hold time 5");
		}
		a.abort(Error::Stream(StreamError::FrameTooLarge)).unwrap();
		assert_eq!(next(&mut ordered), "group 2", "update={update}");
		assert_eq!(next(&mut ordered), "error Stream(FrameTooLarge)", "update={update}");
	}
}

/// A front's queued gap waits for an update's time start to place before it goes out:
/// placed past the gap, the ranges no longer name it. Mirrors the JS
/// `a front's queued gap waits for an update's time start to place`.
#[test]
fn a_fronts_queued_gap_waits_for_an_updates_time_start_to_place() {
	let routes = Producer::new();
	let logical = logical(&routes);
	let a = received_copy();
	a.anchored();
	routes.serve(a.consume());
	let since = |time| {
		Subscription::default()
			.with_ranges([crate::track::Range {
				start: crate::track::Start::Time(time),
				end: None,
				..Default::default()
			}])
			.with_max(None)
	};
	let mut ordered = logical
		.consume()
		.subscribe(since(0))
		.now_or_never()
		.unwrap()
		.unwrap()
		.ordered();
	let noop = kio::Waiter::noop();
	let next = |ordered: &mut track::Ordered| match ordered.poll_next_item(&noop) {
		Poll::Ready(Ok(Some(track::Item::Group(group)))) => format!("group {}", group.start),
		Poll::Ready(Ok(Some(track::Item::Gap { range, .. }))) => format!("gap {range:?}"),
		Poll::Ready(Err(err)) => format!("error {err:?}"),
		Poll::Ready(Ok(None)) => "end".into(),
		Poll::Pending => "pending".into(),
	};
	write(&a, 0);
	a.drop_groups(1..2);
	assert!(matches!(
		ordered.poll_next_group(&noop),
		Poll::Ready(Ok(Some(group))) if group.start == 0
	));
	ordered.update(since(5)).unwrap();
	assert_eq!(next(&mut ordered), "pending");
	a.time_starts([(5, Some(5))]);
	write(&a, 5);
	assert_eq!(next(&mut ordered), "group 5");
}

/// A front served by another front reports the inner front's copy refusing a range before
/// a held group another range covers, keeping the group, as a direct read does.
#[test]
fn a_nested_fronts_held_group_waits_behind_its_copys_refusal() {
	let inner_routes = Producer::new();
	let inner = logical(&inner_routes);
	let a = received_copy();
	a.anchored();
	inner_routes.serve(a.consume());
	let routes = Producer::new();
	let outer = logical(&routes);
	routes.serve(inner.consume());
	let since = |times: &[u64]| {
		Subscription::default()
			.with_ranges(times.iter().map(|&time| crate::track::Range {
				start: crate::track::Start::Time(time),
				end: None,
				..Default::default()
			}))
			.with_max(None)
	};
	let mut ordered = outer
		.consume()
		.subscribe(since(&[0]))
		.now_or_never()
		.unwrap()
		.unwrap()
		.ordered();
	let noop = kio::Waiter::noop();
	write(&a, 0);
	a.drop_groups(1..2);
	write(&a, 2);
	assert!(matches!(
		ordered.poll_next_item(&noop),
		Poll::Ready(Ok(Some(track::Item::Group(group)))) if group.start == 0
	));
	// Group 2 is held behind the gap.
	assert!(matches!(
		ordered.poll_next_item(&noop),
		Poll::Ready(Ok(Some(track::Item::Gap { .. })))
	));
	ordered.update(since(&[0, 5])).unwrap();
	a.refuse_time(5, Error::Stream(StreamError::NotFound));
	assert!(matches!(
		ordered.poll_next_item(&noop),
		Poll::Ready(Err(Error::Stream(StreamError::NotFound)))
	));
	ordered.update(since(&[0])).unwrap();
	assert!(matches!(
		ordered.poll_next_item(&noop),
		Poll::Ready(Ok(Some(track::Item::Group(group)))) if group.start == 2
	));
	// The refusal was no end: the copy still serves the next group.
	write(&a, 3);
	assert!(matches!(
		ordered.poll_next_item(&noop),
		Poll::Ready(Ok(Some(track::Item::Group(group)))) if group.start == 3
	));
}

/// Like a direct read, a front reports the hole once when the budget expires, even if a
/// group inside it lands later.
#[test]
fn a_front_reports_a_late_arrival_as_a_gap() {
	let routes = Producer::new();
	let logical = logical(&routes);
	let a = copy();
	// Held, so the publisher may still create a key below its newest group.
	let _requests = a.requests();
	routes.serve(a.consume());
	let mut sub = subscribe(&logical, SHORT).ordered();
	let mut direct = subscribe_to(a.consume(), SHORT).ordered();
	let mut read = || {
		let items = drain_items(&mut sub);
		assert_eq!(items, drain_items(&mut direct), "a front reads as its copy does");
		items
	};
	write(&a, 0);
	write(&a, 5);
	assert_eq!(read(), ["group 0"], "1 may still be created");
	elapse(&a, 2 * SHORT);
	assert_eq!(read(), ["gap 1..5 old", "group 5"]);
	write(&a, 3);
	assert!(read().is_empty(), "3 was already reported in the gap");
	write(&a, 6);
	assert_eq!(read(), ["group 6"]);
}

/// A wider budget withdraws a stale gap buffered behind the one already returned.
#[test]
fn a_front_withdraws_a_buffered_old_gap_on_widening() {
	let routes = Producer::new();
	let logical = logical(&routes);
	let a = received_copy();
	routes.serve(a.consume());
	write(&a, 0);
	let narrow = Duration::from_millis(100);
	let mut sub = subscribe(&logical, narrow).ordered();
	let waiter = kio::Waiter::noop();
	assert!(matches!(sub.poll_next_item(&waiter), Poll::Ready(Ok(Some(track::Item::Group(g)))) if g.start == 0));
	a.give_up(1..2, track::Hole::stale(narrow));
	a.skip_groups(2..3);
	a.give_up(3..4, track::Hole::stale(narrow));
	write(&a, 4);
	assert!(
		matches!(sub.poll_next_item(&waiter), Poll::Ready(Ok(Some(track::Item::Gap { range, .. }))) if range == (1..2))
	);
	sub.update(Subscription::default().with_max(HOUR)).unwrap();
	match sub.poll_next_item(&waiter) {
		Poll::Ready(Ok(Some(track::Item::Group(g)))) => assert_eq!(g.start, 4),
		Poll::Ready(Ok(Some(track::Item::Gap { range, error, .. }))) => panic!("unexpected gap {range:?}: {error}"),
		_ => panic!("expected group"),
	}
}

/// A front's ordered read reports an `OLD` verdict its copy received under the copy's own
/// max age bound, below a reader's wider budget: the copy asks upstream no wider, so the
/// verdict answers that reader too.
#[test]
#[expect(deprecated, reason = "Preserve the legacy cache duration ceiling until removal")]
fn a_front_reports_an_old_verdict_its_copys_bound_decided() {
	let routes = Producer::new();
	let logical = logical(&routes);
	let broadcast = broadcast::Info {
		cache_duration: Some(Duration::from_secs(2)),
		..Default::default()
	};
	let info = crate::track::Info {
		max_age: Some(HOUR),
		..crate::track::Info::timed()
	};
	let a = track::Producer::new(Arc::new(broadcast), "video", info);
	a.received();
	routes.serve(a.consume());
	write(&a, 0);
	let mut sub = subscribe(&logical, Duration::from_secs(5)).ordered();
	let waiter = kio::Waiter::noop();
	let mut read = || -> Vec<String> {
		let mut items = Vec::new();
		while let Poll::Ready(Ok(Some(item))) = sub.poll_next_item(&waiter) {
			items.push(match item {
				track::Item::Group(group) => format!("group {}", group.start),
				track::Item::Gap { range, error, .. } => format!("gap {range:?} ({error})"),
			});
		}
		items
	};
	assert_eq!(read(), ["group 0"]);
	a.give_up(1..3000, track::Hole::stale(Duration::from_secs(2)));
	write(&a, 3000);
	assert_eq!(read(), ["gap 1..3000 (old)", "group 3000"]);
}

/// A front's ordered read that ends past a group its copy gave up, as one missing its head
/// with no fill to ask, returns that gap before the end.
#[test]
#[cfg(feature = "async")]
fn a_front_returns_the_gap_its_copy_gave_up_before_ending() {
	let routes = Producer::new();
	let logical = logical(&routes);
	let a = copy();
	let track::Received::Group(mut rest) = a.create_group_at(group::Info { start: 0 }, 1, 0..0).unwrap() else {
		panic!("nothing else holds the group");
	};
	rest.write_frame(Frame::new(ts(0), b"x".as_ref())).unwrap();
	rest.finish().unwrap();
	write(&a, 2);
	a.skip_groups(1..2);
	routes.serve(a.consume());
	let mut sub = logical
		.consume()
		.subscribe(
			Subscription::default()
				.with_ranges([track::Range::groups(0..2)])
				.with_max(HOUR),
		)
		.now_or_never()
		.unwrap()
		.unwrap()
		.ordered();
	let waiter = kio::Waiter::noop();
	let mut items = Vec::new();
	let end = loop {
		match sub.poll_next_item(&waiter) {
			Poll::Ready(Ok(Some(track::Item::Group(group)))) => items.push(format!("group {}", group.start)),
			Poll::Ready(Ok(Some(track::Item::Gap { range, .. }))) => items.push(format!("gap {range:?}")),
			end => break end,
		}
	};
	assert_eq!(items, ["gap 0..1"]);
	assert!(matches!(end, Poll::Ready(Ok(None))), "the read ends");
}

/// Lowering a front reader's local floor offers the cached groups below the old one it
/// passed over, as a plain reader does.
#[test]
fn a_lowered_range_reoffers_the_unread_cached_groups() {
	let routes = Producer::new();
	let logical = logical(&routes);
	let a = copy();
	routes.serve(a.consume());
	let mut sub = subscribe(&logical, HOUR).with_range(4..);
	for key in 0..6 {
		write(&a, key);
	}
	assert_eq!(drain(&mut sub, false), vec![5, 4]);

	let mut sub = sub.with_range(1..);
	assert_eq!(drain(&mut sub, false), vec![3, 2, 1], "passed below the floor");
	let mut sub = sub.with_range(..);
	assert_eq!(drain(&mut sub, false), vec![0]);
	assert_eq!(drain(&mut sub, false), Vec::<u64>::new(), "nothing goes out twice");
}

/// A history range an edit adds under the serving copy's resume point, beside an unbounded
/// one, keeps its backfill until the route answers it. That route's feed starts at the
/// resume point, so nothing below it lands live: only the backfill's answer says what the
/// added range, already placed below the resume point, holds.
#[test]
#[cfg(feature = "async")]
fn a_history_range_added_beside_an_unbounded_one_keeps_its_backfill() {
	const K: u64 = 1_000_000;
	let routes = Producer::new();
	let logical = logical(&routes);
	let a = received_copy();
	routes.serve(a.consume());
	let join = Subscription::default().with_ranges([track::Range {
		start: crate::track::Start::LATEST,
		end: None,
		order: track::Order::Ascending,
		..Default::default()
	}]);
	let mut sub = logical.consume().subscribe(join).now_or_never().unwrap().unwrap();
	write(&a, K);
	assert_eq!(drain(&mut sub, false), [K]);
	let mut b = received_copy();
	routes.serve(b.consume());
	write(&b, K + 1);
	assert_eq!(drain(&mut sub, false), [K + 1]);
	assert!(!asked_for(&b, K - 1), "{:?}", b.subscription());
	b.start_at(K).unwrap();
	sub.edit(track::Edit {
		placed: Default::default(),
		retire: vec![0],
		add: vec![
			(
				1,
				track::Range {
					order: track::Order::Ascending,
					..track::Range::ALL
				},
			),
			(
				2,
				track::Range {
					start: crate::track::Start::Time(0),
					end: Some(K - 1),
					order: track::Order::Ascending,
					..Default::default()
				},
			),
		],
		feed: false,
	})
	.unwrap();
	for _ in 0..3 {
		assert!(sub.poll_recv_group(&fresh()).is_pending());
		assert!(asked_for(&b, 0), "{:?}", b.subscription());
	}
	// The route's answer accounts for the range, and the backfill goes.
	b.skip_groups(0..K);
	assert!(sub.poll_recv_group(&fresh()).is_pending());
	assert!(!asked_for(&b, 0), "{:?}", b.subscription());
}

/// A range an edit adds asks the serving route only from its own start: a gap an older range
/// still has under the resume point was judged when the route changed, and its answer
/// stands.
#[test]
fn an_added_range_asks_no_gap_below_its_start() {
	let routes = Producer::new();
	let logical = logical(&routes);
	let a = copy();
	write(&a, 0);
	a.drop_groups(1..2);
	for key in [2, 3, 5] {
		write(&a, key);
	}
	routes.serve(a.consume());
	let ranges = Subscription::default().with_ranges([
		track::Range {
			start: crate::track::Start::Time(0),
			end: Some(2),
			..Default::default()
		},
		track::Range {
			start: crate::track::Start::Time(5),
			end: None,
			..Default::default()
		},
	]);
	let mut sub = logical.consume().subscribe(ranges).now_or_never().unwrap().unwrap();
	assert_eq!(drain(&mut sub, false), [5, 2, 0]);
	let b = received_copy();
	routes.serve(b.consume());
	write(&b, 6);
	assert_eq!(drain(&mut sub, false), [6]);
	assert!(asked_for(&b, 1), "{:?}", b.subscription());
	b.skip_groups(1..2);
	assert!(sub.poll_recv_group(&fresh()).is_pending());
	assert!(!asked_for(&b, 1), "{:?}", b.subscription());

	sub.edit(track::Edit {
		placed: Default::default(),
		retire: Vec::new(),
		add: vec![(
			2,
			track::Range {
				start: crate::track::Start::Time(3),
				end: Some(3),
				..Default::default()
			},
		)],
		feed: false,
	})
	.unwrap();
	assert!(sub.poll_recv_group(&fresh()).is_pending());
	assert!(asked_for(&b, 3), "{:?}", b.subscription());
	assert!(!asked_for(&b, 1), "{:?}", b.subscription());
	write(&b, 3);
	assert_eq!(drain(&mut sub, false), [3]);
}

/// A parked route is asked for nothing more: a group landing late on its copy under that
/// copy's resume point waits for the next route, which a switch asks for it.
#[test]
fn a_late_group_on_a_parked_route_asks_it_nothing() {
	let routes = Producer::new();
	let logical = logical(&routes);
	let a = received_copy();
	routes.serve(a.consume());
	let mut sub = history(&logical);
	write(&a, 0);
	assert_eq!(drain(&mut sub, false), [0]);
	write(&a, 2);
	let b = received_copy();
	routes.serve(b.consume());
	assert_eq!(drain(&mut sub, false), [2]);
	write(&b, 3);
	assert_eq!(drain(&mut sub, false), [3]);
	assert!(asked_for(&b, 1), "{:?}", b.subscription());
	b.finish_shared().unwrap();
	assert!(sub.poll_recv_group(&fresh()).is_pending());
	routes.park();
	assert!(sub.poll_recv_group(&fresh()).is_pending());
	write(&b, 1);
	assert!(sub.poll_recv_group(&fresh()).is_pending());
	assert!(!asked_for(&b, 1), "{:?}", b.subscription());

	let c = received_copy();
	write(&c, 1);
	routes.serve(c.consume());
	assert_eq!(drain(&mut sub, false), [1]);
}

/// The fold counted every key below the resume point, but no range judged the time
/// the edit adds. Only the replacement can place it at the containing group.
#[test]
#[cfg(feature = "async")]
fn an_added_time_start_over_folded_history_below_the_resume_point_reads_it() {
	let routes = Producer::new();
	let logical = logical(&routes);
	let a = copy();
	routes.serve(a.consume());
	let latest = Subscription::default().with_ranges([track::Range::from(crate::track::Start::LATEST)]);
	let mut sub = logical.consume().subscribe(latest).now_or_never().unwrap().unwrap();
	write(&a, 10);
	assert_eq!(drain(&mut sub, false), [10]);
	write(&a, 11);
	assert_eq!(drain(&mut sub, false), [11]);
	assert!(sub.record().delivered.is_unjudged(5));
	let b = track::Request::new(Arc::new(broadcast::Info::default()), "video");
	routes.serve(b.consume());
	assert!(drain(&mut sub, false).is_empty());
	a.abort(Error::Stream(StreamError::Cancel)).unwrap();

	sub.edit(track::Edit {
		placed: Default::default(),
		retire: Vec::new(),
		add: vec![(
			1,
			track::Range {
				start: crate::track::Start::Time(5),
				end: Some(9),
				..Default::default()
			},
		)],
		feed: false,
	})
	.unwrap();
	assert!(drain(&mut sub, false).is_empty());
	assert!(sub.resolved_range(1).is_none());
	let mut b = b.accept(crate::track::Info::timed());
	b.received();
	b.anchored();
	b.start_at(11).unwrap();
	// The live feed cannot answer the history request. Keep asking until it is placed.
	assert!(sub.poll_recv_group(&fresh()).is_pending());
	assert!(asked_for(&b, 5), "{:?}", b.subscription());
	for key in [4, 7, 11, 13] {
		write(&b, key);
	}
	b.skip_groups(5..7);
	let mut read = drain(&mut sub, false);
	read.sort_unstable();
	assert_eq!(sub.resolved_range(1).map(|r| r.start), Some(4));
	assert_eq!(read, [4, 7, 13]);
}

/// A bounded read through a nested front ends once its window is handed out, and not
/// before.
#[test]
fn a_bounded_nested_read_ends_once_its_window_is_handed_out() {
	for ordered in [false, true] {
		let inner_routes = Producer::new();
		let inner = logical(&inner_routes);
		let outer_routes = Producer::new();
		let outer = logical(&outer_routes);
		outer_routes.serve(inner.consume());
		let a = copy();
		inner_routes.serve(a.consume());
		let subscription = Subscription::default().with_max(HOUR).with_range(0..3);
		let mut sub = outer.consume().subscribe(subscription).now_or_never().unwrap().unwrap();
		let poll = |sub: &mut track::Subscriber| match ordered {
			true => sub.poll_next_group(&kio::Waiter::noop()),
			false => sub.poll_recv_group(&kio::Waiter::noop()),
		};
		write(&a, 0);
		write(&a, 1);
		let held: &[u64] = if ordered { &[0, 1] } else { &[1, 0] };
		assert_eq!(drain(&mut sub, ordered), held, "ordered={ordered}");
		assert!(
			poll(&mut sub).is_pending(),
			"ordered={ordered}: group 2 is still to come"
		);
		write(&a, 2);
		assert_eq!(drain(&mut sub, ordered), [2], "ordered={ordered}");
		assert!(
			matches!(poll(&mut sub), Poll::Ready(Ok(None))),
			"ordered={ordered}: the window was handed out"
		);
	}
}

/// A key-order read holding a copy's cursor on a group outside its window, for a group the
/// window still owes below it, wakes when that group lands on the copy.
#[test]
#[cfg(feature = "async")]
fn a_key_order_read_holding_a_copy_wakes_when_the_owed_group_lands() {
	let routes = Producer::new();
	let logical = logical(&routes);
	let a = received_copy();
	write(&a, 10);
	routes.serve(a.consume());
	let from_ten = track::Range {
		start: crate::track::Start::Time(10),
		end: None,
		..Default::default()
	};
	let subscription = Subscription::default()
		.with_ranges([track::Range::groups(0..1), from_ten])
		.with_max(HOUR);
	let mut sub = logical
		.consume()
		.subscribe(subscription)
		.now_or_never()
		.unwrap()
		.unwrap();
	// a places the window at 0 and from 10; the cap holds 10 back.
	sub.set_range(..10);
	assert!(drain(&mut sub, true).is_empty());

	// b holds 5 but not 10, so it places the second range at 5, and 0 is owed below it.
	let b = received_copy();
	write(&b, 5);
	routes.serve(b.consume());
	let wake = Arc::new(Wake::default());
	let waiter = kio::Waiter::new(wake.clone().into());
	assert!(sub.poll_next_group(&waiter).is_pending());
	wake.0.store(false, std::sync::atomic::Ordering::Relaxed);
	write(&b, 0);
	assert!(wake.0.load(std::sync::atomic::Ordering::Relaxed));
	// The same task's read hands it out, not the idle answer it parked with.
	let Poll::Ready(Ok(Some(group))) = sub.poll_next_group(&waiter) else {
		panic!("the owed group is handed out")
	};
	assert_eq!(group.start, 0);
}

/// A bounded read whose whole window was handed out has nothing to judge it by while no
/// route serves: it ends once one serves again.
#[test]
#[cfg(feature = "async")]
fn a_read_range_waits_for_a_route_to_end() {
	let routes = Producer::new();
	let logical = logical(&routes);
	let a = copy();
	routes.serve(a.consume());
	let subscription = Subscription::default().with_max(HOUR).with_range(0..2);
	let mut sub = logical
		.consume()
		.subscribe(subscription)
		.now_or_never()
		.unwrap()
		.unwrap();
	write(&a, 0);
	write(&a, 1);
	assert_eq!(recv(&mut sub).start, 1);
	assert_eq!(recv(&mut sub).start, 0);
	routes.park();
	assert!(sub.poll_recv_group(&kio::Waiter::noop()).is_pending());
	routes.serve(a.consume());
	assert!(matches!(
		sub.poll_recv_group(&kio::Waiter::noop()),
		Poll::Ready(Ok(None))
	));
}

#[test]
fn ordered_after_arrival_reads() {
	for arrivals in [[1, 2], [2, 0]] {
		let routes = Producer::new();
		let logical = logical(&routes);
		let producer = copy();
		routes.serve(producer.consume());
		let mut sub = subscribe(&logical, HOUR);
		for key in arrivals {
			write(&producer, key);
			assert_eq!(drain(&mut sub, false), [key]);
		}
		let mut ordered = sub.ordered();
		if !arrivals.contains(&1) {
			write(&producer, 1);
		}
		producer.drop_groups(3..4);
		write(&producer, 4);
		assert_eq!(drain_items(&mut ordered), ["gap 3..4 not found", "group 4"]);
	}
}

/// An ordered read after arrival reads passes a group the new copy replays that an arrival
/// read already handed out, and takes the next.
#[test]
fn an_ordered_read_passes_a_replayed_group_an_arrival_read_handed_out() {
	let routes = Producer::new();
	let logical = logical(&routes);
	let a = copy();
	routes.serve(a.consume());
	let mut sub = subscribe(&logical, HOUR);
	write(&a, 0);
	write(&a, 2);
	a.skip_groups(1..2);
	assert_eq!(drain(&mut sub, false), [2, 0]);
	let b = copy();
	append(&b, 2);
	write(&b, 3);
	routes.serve(b.consume());
	assert_eq!(drain(&mut sub, true), [3]);
}

/// A route that returns to the reserving copy after another served moves that copy's
/// bounds, even past the reserved group when it arrived late, but taking still hands it
/// out: whichever reader's route returns, the containing one's or a nested copy's.
#[test]
fn a_reserved_group_survives_its_route_returning() {
	for ordered in [false, true] {
		for late in [false, true].into_iter().filter(|late| !(ordered && *late)) {
			for (nested, outer_flips) in [(false, false), (true, false), (true, true)] {
				let case = format!("ordered={ordered}, late={late}, nested={nested}, outer_flips={outer_flips}");
				let routes = Producer::new();
				let inner = logical(&routes);
				let outer_routes = Producer::new();
				let outer = logical(&outer_routes);
				outer_routes.serve(inner.consume());
				let a = copy();
				routes.serve(a.consume());
				let mut sub = subscribe(if nested { &outer } else { &inner }, HOUR);
				write(&a, 0);
				a.skip_groups(1..2);
				if late {
					write(&a, 3);
				} else {
					a.skip_groups(3..4);
				}
				drain(&mut sub, ordered);
				let mut two = a.create_empty(group::Info { start: 2 }).unwrap();
				two.write_frame(Frame::new(ts(2), b"x".as_ref())).unwrap();
				let two = two.finish().unwrap();
				let reserved = peek(&mut sub, ordered);
				assert_eq!(reserved.key(), 2, "{case}");
				two.handle().abort(Error::Stream(StreamError::Evicted)).unwrap();
				match outer_flips {
					true => {
						outer_routes.serve(copy().consume());
						outer_routes.serve(inner.consume());
					}
					false => {
						routes.serve(copy().consume());
						routes.serve(a.consume());
					}
				}
				assert_eq!(sub.take(reserved).unwrap().start, 2, "{case}");
				write(&a, 4);
				assert_eq!(drain(&mut sub, ordered), [4], "{case}");
			}
		}
	}
}

/// A switch caps the replaced copy at the largest group any copy holds, at once: a group
/// the old route gets after the switch is the new route's, which is asked from there.
#[test]
fn a_switch_caps_the_replaced_copy_at_the_largest_group_held() {
	for ordered in [false, true] {
		let routes = Producer::new();
		let logical = logical(&routes);
		let a = copy();
		routes.serve(a.consume());
		let mut sub = history(&logical);
		write(&a, 0);
		assert_eq!(drain(&mut sub, ordered), [0]);
		// Held, though not yet handed out.
		write(&a, 1);

		let b = copy();
		routes.serve(b.consume());
		let asked = b.subscription().expect("subscribed");
		assert_eq!(asked.start(), Some(1));
		assert_eq!(asked.resume, Some(Position::new(1, 1)), "past the frames held");
		// The old route finishes the boundary group and sends nothing newer.
		let old = a.subscription().expect("still subscribed");
		assert_eq!(old.ranges[0].end, Some(1), "capped on the wire");
		assert_eq!(drain(&mut sub, ordered), [1]);
		write(&a, 2);
		assert_eq!(drain(&mut sub, ordered), Vec::<u64>::new());
		write(&b, 2);
		assert_eq!(drain(&mut sub, ordered), [2]);
	}
}

/// A switch before any copy holds a group has nothing to split: the replaced copy goes at
/// once, and the new route serves everything from the reader's own start. Mirrors the
/// `@moq/net` "a switch before any group drops the replaced copy once the new route delivers",
/// where the front switches before the new copy delivers.
#[test]
fn a_switch_before_any_group_drops_the_replaced_copy() {
	let routes = Producer::new();
	let logical = logical(&routes);
	let a = copy();
	routes.serve(a.consume());
	let mut sub = subscribe(&logical, HOUR);
	assert_eq!(copies(&routes), 1);

	let b = copy();
	routes.serve(b.consume());
	assert_eq!(copies(&routes), 1, "only the new route's copy");
	assert!(a.subscription().is_none(), "the old route is unsubscribed");
	assert_eq!(
		b.subscription().expect("subscribed").start(),
		None,
		"asked as the reader was"
	);
	write(&a, 0);
	write(&b, 1);
	assert_eq!(drain(&mut sub, false), [1]);
}

/// How many copies the logical track's only reader holds.
fn copies(routes: &Producer) -> usize {
	let readers = routes.readers.lock().unwrap();
	let reader = readers.iter().find_map(Weak::upgrade).unwrap();
	reader.lock().unwrap().copies.len()
}

/// A group a replaced copy was left to drain and loses is asked of the serving route from its
/// own key, though a time start sits at that route's resume point and its cache holds the
/// group under where the route's backfill was asked from.
#[test]
#[cfg(feature = "async")]
fn a_lost_drain_under_a_backfill_is_asked_with_a_time_start_at_the_resume_point() {
	let routes = Producer::new();
	let logical = logical(&routes);
	let a = received_copy();
	routes.serve(a.consume());
	let ranges = Subscription::default().with_ranges([
		track::Range {
			start: crate::track::Start::Time(0),
			end: None,
			..Default::default()
		},
		track::Range {
			start: crate::track::Start::Time(3),
			end: None,
			..Default::default()
		},
	]);
	let mut sub = logical.consume().subscribe(ranges).now_or_never().unwrap().unwrap();
	write(&a, 0);
	write(&a, 3);
	assert_eq!(drain(&mut sub, false), [3, 0]);
	// Group 1 lands late on the copy the switch replaces, which holds no group 2: the switch
	// leaves it group 1 and asks the serving route from 2, whose cache already holds group 1.
	write(&a, 1);
	let b = received_copy();
	for key in [0, 1, 3, 4] {
		write(&b, key);
	}
	routes.serve(b.consume());
	assert_eq!(peek(&mut sub, false).key(), 4);
	assert!(!asked_for(&b, 1), "{:?}", b.subscription());
	a.evict_expired_group(1);
	assert_eq!(drain(&mut sub, false), [4, 1]);
	assert!(asked_for(&b, 1), "{:?}", b.subscription());
}

/// A group the switch left to a replaced copy to drain, which that copy's cache then loses,
/// is asked of the serving route after all: what the reader gets never depends on what a
/// copy happens to hold.
#[test]
#[cfg(feature = "async")]
fn a_group_a_draining_copy_loses_is_backfilled() {
	for debt in [false, true] {
		let routes = Producer::new();
		let logical = logical(&routes);
		let a = copy();
		routes.serve(a.consume());
		let mut sub = subscribe(&logical, HOUR);
		write(&a, 0);
		assert_eq!(drain(&mut sub, false), [0]);
		write(&a, 1);
		write(&a, 2);
		write(&a, 3);
		let b = copy();
		routes.serve(b.consume());
		// The switch leaves groups 1 and 2 to the replaced copy, so it asks the serving route
		// for neither.
		assert_eq!(peek(&mut sub, false).key(), 3);
		match debt {
			true => a.evict(2),
			false => a.evict_expired_group(2),
		}
		assert_eq!(drain(&mut sub, false), [3, 1], "debt {debt}");
		// Parked with group 2 lost to a reader that already waits on the rest.
		let wake = Arc::new(Wake::default());
		let waiter = kio::Waiter::new(wake.clone().into());
		assert!(sub.poll_recv_group(&waiter).is_pending());
		write(&b, 2);
		assert!(wake.0.load(std::sync::atomic::Ordering::Relaxed), "debt {debt}");
		assert_eq!(drain(&mut sub, false), [2], "debt {debt}");
	}
}

/// An ordered read passes every key below a group it hands out, so a group a replaced copy was
/// left to drain and lost is asked of the serving route before one above it goes out, and read
/// first when that route's cache holds it.
#[test]
#[cfg(feature = "async")]
fn an_ordered_read_asks_for_a_lost_drain_before_passing_it() {
	let routes = Producer::new();
	let logical = logical(&routes);
	let a = copy();
	routes.serve(a.consume());
	let mut sub = subscribe(&logical, HOUR);
	write(&a, 0);
	assert_eq!(drain(&mut sub, true), [0]);
	write(&a, 1);
	write(&a, 2);
	write(&a, 3);
	let b = copy();
	routes.serve(b.consume());
	let Poll::Ready(Ok(Some(group))) = sub.poll_next_group(&kio::Waiter::noop()) else {
		panic!("the replaced copy's group 1");
	};
	assert_eq!(group.start, 1);
	assert!(!asked_for(&b, 2), "{:?}", b.subscription());
	write(&b, 2);
	a.evict_expired_group(2);
	assert_eq!(drain(&mut sub, true), [2, 3]);
}

/// A group a replaced copy lost, before or after the switch left it that group to drain, is
/// waited for on the serving route before an ordered read hands out the group above, as a
/// plain ordered cursor on that route waits for it: from a fill, when its live feed starts at
/// the resume point, or from that feed, once asked from below it. Its fill giving the group
/// up passes it.
#[test]
#[cfg(feature = "async")]
fn an_ordered_read_waits_for_a_lost_group_the_serving_route_answers_late() {
	// Whether the replaced copy lost 2 before the switch, and how the serving route answers.
	#[derive(Debug, Clone, Copy)]
	enum Answer {
		Fill,
		Drop,
		Feed,
	}
	let cases = [
		(false, Answer::Fill),
		(true, Answer::Fill),
		(false, Answer::Drop),
		(true, Answer::Feed),
	];
	for ((before, answer), nested) in cases.into_iter().flat_map(|case| [(case, false), (case, true)]) {
		let case = format!("before {before} {answer:?} nested {nested}");
		let routes = Producer::new();
		let logical = logical(&routes);
		let a = received_copy();
		routes.serve(a.consume());
		let mut sub = subscribe(&logical, HOUR);
		write(&a, 0);
		assert_eq!(drain(&mut sub, true), [0]);
		write(&a, 1);
		write(&a, 2);
		write(&a, 3);
		if before {
			a.evict_expired_group(2);
		}
		let mut b = received_copy();
		let fills = b.requests();
		match answer {
			// Its live feed starts at the resume point, so 2 comes only as a fill.
			Answer::Fill | Answer::Drop => b.start_at(3).unwrap(),
			// Its session asked the feed from 2, as a lowered demand does.
			Answer::Feed => b.request_start(Some(2)).unwrap(),
		}
		write(&b, 3);
		// Served through another front's logical track, whose ordered read waits as its copy's.
		let inner = Producer::new();
		let _front = nested.then(|| {
			let front = self::logical(&inner);
			inner.serve(b.consume());
			routes.serve(front.consume());
			front
		});
		if !nested {
			routes.serve(b.consume());
		}
		let Poll::Ready(Ok(Some(group))) = sub.poll_next_group(&kio::Waiter::noop()) else {
			panic!("the replaced copy's group 1, {case}");
		};
		assert_eq!(group.start, 1);
		if !before {
			a.evict_expired_group(2);
		}
		assert_eq!(drain(&mut sub, true), [0u64; 0], "{case}");
		assert!(asked_for(&b, 2), "{case}: {:?}", b.subscription());
		match answer {
			Answer::Fill | Answer::Drop => {
				let Poll::Ready(Ok(Some(fill))) = fills.poll_requested_fill(&fresh()) else {
					panic!("2 is asked of the serving route's fills, {case}");
				};
				assert_eq!(fill.start().group, 2, "{case}");
				match answer {
					Answer::Fill => {
						let mut group = fill.accept(2, None).unwrap().expect("a fresh group");
						group.write_frame(Frame::new(ts(2), b"x".as_ref())).unwrap();
						group.finish().unwrap();
					}
					_ => fill.drop_groups(2..3),
				}
			}
			Answer::Feed => write(&b, 2),
		}
		let read: &[u64] = match answer {
			Answer::Drop => &[3],
			_ => &[2, 3],
		};
		assert_eq!(drain(&mut sub, true), read, "{case}");
	}
}

/// A lost group the serving route's feed delivers without its head is waited for while a
/// bounded read asks for its head, before an ordered read hands out the group above: the
/// feed already counts it as arrived.
#[test]
#[cfg(feature = "async")]
fn an_ordered_bounded_read_waits_for_a_lost_groups_head() {
	let routes = Producer::new();
	let logical = logical(&routes);
	let a = received_copy();
	routes.serve(a.consume());
	let bounded = Subscription::default()
		.with_ranges([track::Range::groups(0..5)])
		.with_max(HOUR);
	let mut sub = logical.consume().subscribe(bounded).now_or_never().unwrap().unwrap();
	write(&a, 0);
	assert_eq!(drain(&mut sub, true), [0]);
	for key in 1..4 {
		write(&a, key);
	}
	let mut b = received_copy();
	let fills = b.requests();
	// Its session asked the feed from 2, as a lowered demand does.
	b.request_start(Some(2)).unwrap();
	write(&b, 3);
	routes.serve(b.consume());
	let Poll::Ready(Ok(Some(group))) = sub.poll_next_group(&kio::Waiter::noop()) else {
		panic!("the replaced copy's group 1");
	};
	assert_eq!(group.start, 1);
	a.evict_expired_group(2);
	assert_eq!(drain(&mut sub, true), [0u64; 0]);
	let track::Received::Group(mut tail) = b.create_group_at(group::Info { start: 2 }, 1, 0..0).unwrap() else {
		panic!("nothing else holds group 2");
	};
	tail.write_frame(Frame::new(ts(2), b"x".as_ref())).unwrap();
	tail.finish().unwrap();
	assert_eq!(drain(&mut sub, true), [0u64; 0], "its head is still asked for");
	let request = fills.requested_fill_group().now_or_never().unwrap().unwrap();
	assert_eq!((request.key(), request.frame_start()), (2, 0));
	let mut head = request.accept(None).unwrap().expect("a fresh group");
	head.write_frame(Frame::new(ts(2), b"x".as_ref())).unwrap();
	head.write_frame(Frame::new(ts(2), b"x".as_ref())).unwrap();
	head.finish().unwrap();
	assert_eq!(drain(&mut sub, true), [2, 3]);
}

/// A group a replaced copy lost is waited for before an ordered read passes it while the
/// serving route has yet to answer the subscription asking for it.
#[test]
#[cfg(feature = "async")]
fn an_ordered_read_waits_for_a_lost_group_while_the_serving_route_is_unanswered() {
	for nested in [false, true] {
		let routes = Producer::new();
		let logical = logical(&routes);
		let a = received_copy();
		routes.serve(a.consume());
		let mut sub = subscribe(&logical, HOUR);
		write(&a, 0);
		assert_eq!(drain(&mut sub, true), [0]);
		for key in 1..4 {
			write(&a, key);
		}
		a.evict_expired_group(2);
		let request = track::Request::new(Arc::new(broadcast::Info::default()), "video");
		let inner = Producer::new();
		let _front = nested.then(|| {
			let front = self::logical(&inner);
			inner.serve(request.consume());
			routes.serve(front.consume());
			front
		});
		if !nested {
			routes.serve(request.consume());
		}
		assert_eq!(drain(&mut sub, true), [1]);
		let b = request.accept(crate::track::Info::timed());
		b.received();
		write(&b, 2);
		write(&b, 3);
		assert_eq!(drain(&mut sub, true), [2, 3]);
	}
}

/// Split the ordered check at the point between the fill parking and the outer
/// reader deciding whether it may hand out 3. The feed already counts 2 as arrived.
#[test]
#[cfg(feature = "async")]
fn a_group_landing_during_the_backfill_check_reopens_the_read() {
	for nested in [false, true] {
		let inner = Producer::new();
		let front = logical(&inner);
		let mut b = received_copy();
		b.request_start(Some(2)).unwrap();
		inner.serve(b.consume());
		let mut fill = subscribe_to(if nested { front.consume() } else { b.consume() }, HOUR).with_range(2..3);
		let waiter = fresh();
		assert!(fill.poll_peek_group(&mut track::Scan::next(true), &waiter).is_pending());
		write(&b, 2);
		assert!(!fill.owes(2..3, &waiter));
		assert!(
			fill.reopen_cached(&RangeSet::from_iter(std::iter::once(2..3))),
			"nested {nested}"
		);
		assert_eq!(drain(&mut fill, true), [2]);
	}
}

/// A front's ordered read parked before handing out 3, since a fill still owes 2, holds 3 back:
/// an outer front that knows 2 was skipped counts 3 as owed rather than pass it.
#[test]
#[cfg(feature = "async")]
fn a_front_owes_a_group_it_holds_behind_a_fill() {
	let routes = Producer::new();
	let logical = logical(&routes);
	let a = received_copy();
	routes.serve(a.consume());
	let mut sub = subscribe(&logical, HOUR);
	write(&a, 0);
	assert_eq!(drain(&mut sub, true), [0]);
	for key in 1..4 {
		write(&a, key);
	}
	a.evict_expired_group(2);
	let mut b = received_copy();
	let fills = b.requests();
	b.start_at(3).unwrap();
	write(&b, 3);
	routes.serve(b.consume());
	assert_eq!(drain(&mut sub, true), [1]);
	assert!(sub.owes(3..4, &fresh()));
	fills
		.poll_requested_fill(&fresh())
		.map(|fill| fill.unwrap().unwrap().drop_groups(2..3))
		.is_ready()
		.then_some(())
		.expect("2 is asked");
	assert_eq!(drain(&mut sub, true), [3]);
	assert!(!sub.owes(3..4, &fresh()));
}

#[test]
#[cfg(feature = "async")]
fn an_ordered_read_rechecks_a_drain_lost_to_a_route_failure() {
	for nested in [false, true] {
		let routes = Producer::new();
		let logical = logical(&routes);
		let a = received_copy();
		routes.serve(a.consume());
		let mut sub = subscribe(&logical, HOUR);
		write(&a, 0);
		assert_eq!(drain(&mut sub, true), [0]);
		for key in 1..=3 {
			write(&a, key);
		}
		let b = received_copy();
		let inner = Producer::new();
		let _front = nested.then(|| {
			let front = self::logical(&inner);
			inner.serve(b.consume());
			routes.serve(front.consume());
			front
		});
		if !nested {
			routes.serve(b.consume());
		}
		assert_eq!(
			sub.poll_next_group(&fresh()).map(|g| g.unwrap().unwrap().start),
			Poll::Ready(1)
		);
		assert!(!asked_for(&b, 2));
		a.evict_expired_group(2);
		a.evict_expired_group(3);
		a.abort(Error::Stream(StreamError::Session(SessionError::Cancel)))
			.unwrap();
		write(&b, 2);
		write(&b, 3);
		assert_eq!(drain(&mut sub, true), [2, 3], "nested {nested}");
	}
}

#[test]
fn a_replaced_copy_let_go_open_has_a_group_it_gave_up_asked_again() {
	for bounded in [false, true] {
		let routes = Producer::new();
		let logical = logical(&routes);
		let a = received_copy();
		routes.serve(a.consume());
		let mut sub = if bounded {
			subscribe_until(&logical, 6)
		} else {
			subscribe(&logical, HOUR)
		};
		for key in [0, 1, 4] {
			write(&a, key);
		}
		let mut got = drain(&mut sub, false);
		got.sort_unstable();
		assert_eq!(got, [0, 1, 4]);
		let mut b = received_copy();
		routes.serve(b.consume());
		b.start_at(4).unwrap();
		write(&b, 5);
		assert_eq!(drain(&mut sub, false), [5]);
		a.drop_groups(2..3);
		assert!(sub.poll_recv_group(&fresh()).is_pending());
		a.skip_groups(3..4);
		assert!(sub.poll_recv_group(&fresh()).is_pending());
		assert!(asked_for(&b, 2), "bounded {bounded}: {:?}", b.subscription());
		write(&b, 2);
		assert_eq!(drain(&mut sub, false), [2]);
	}
}

/// A group a replaced copy was left to drain, which it lost and got again without its head, goes
/// out before an ordered read hands out the group above: the reserved group is handed out as it
/// is, where the JS take gives it up and asks the serving route instead.
#[test]
#[cfg(feature = "async")]
fn an_ordered_read_reads_a_drain_its_copy_got_again_without_its_head() {
	let routes = Producer::new();
	let logical = logical(&routes);
	let a = copy();
	routes.serve(a.consume());
	let mut sub = subscribe(&logical, HOUR);
	write(&a, 0);
	assert_eq!(drain(&mut sub, true), [0]);
	write(&a, 1);
	write(&a, 2);
	write(&a, 3);
	let b = copy();
	routes.serve(b.consume());
	let Poll::Ready(Ok(Some(group))) = sub.poll_next_group(&kio::Waiter::noop()) else {
		panic!("the replaced copy's group 1");
	};
	assert_eq!(group.start, 1);
	a.evict_expired_group(2);
	let track::Received::Group(mut tail) = a.create_group_at(group::Info { start: 2 }, 1, 0..0).unwrap() else {
		panic!("nothing else holds group 2");
	};
	tail.write_frame(Frame::new(ts(2), b"x".as_ref())).unwrap();
	tail.finish().unwrap();
	write(&b, 2);
	assert_eq!(drain(&mut sub, true), [2, 3]);
}

/// A group the switch left to a replaced copy to drain is asked of the serving route once that
/// copy no longer offers it, whether its read gave the group up or its cache lost it, and
/// whether the copy is let go (even by a poll of the read's drops, before any group poll) or a
/// read of another of its groups keeps it.
#[kio::test]
#[cfg(feature = "async")]
async fn a_group_a_draining_copy_gives_up_is_backfilled() {
	let cases = [
		(false, false, false),
		(true, false, false),
		(false, true, false),
		(false, false, true),
	];
	for (evicted, leased, drops) in cases {
		let routes = Producer::new();
		let logical = logical(&routes);
		let a = copy();
		routes.serve(a.consume());
		let mut sub = subscribe(&logical, Duration::from_secs(1));
		write(&a, 0);
		assert_eq!(drain(&mut sub, false), [0]);
		write(&a, 1);
		write(&a, 2);
		let b = received_copy();
		write(&b, 1);
		routes.serve(b.consume());
		write(&b, 3);
		// The switch leaves group 1 to the replaced copy, which hands out only group 2 for now.
		assert_eq!(recv(&mut sub).start, 3);
		let reading = recv(&mut sub);
		assert_eq!(reading.start, 2);
		if !leased {
			drop(reading);
		}
		// Judging the replaced copy starts its drain budget, so the poll of drops after it lets
		// the copy go before any group poll looks at what it was left.
		if drops {
			assert_eq!(dropped(&mut sub), []);
		}
		// A budget later, the replaced copy no longer offers group 1, while the serving route
		// still does.
		kio::clock::sleep(Duration::from_millis(1200)).await;
		if evicted {
			a.evict_expired_group(1);
		}
		if drops {
			assert_eq!(dropped(&mut sub), []);
		}
		let mut read = Vec::new();
		while let Poll::Ready(Ok(Some(group))) = sub.poll_recv_group(&fresh()) {
			read.push(group.start);
		}
		assert_eq!(read, [1], "evicted {evicted}, leased {leased}, drops {drops}");
	}
}

/// A replaced copy holding a group without its head gives it up under a bounded window, so
/// the switch asks the serving route for that group rather than leave it to the copy.
#[test]
#[cfg(feature = "async")]
fn a_switch_backfills_a_group_the_replaced_copy_holds_without_its_head() {
	let routes = Producer::new();
	let logical = logical(&routes);
	let a = copy();
	routes.serve(a.consume());
	let mut sub = logical
		.consume()
		.subscribe(
			Subscription::default()
				.with_ranges([track::Range::groups(0..4)])
				.with_max(HOUR),
		)
		.now_or_never()
		.unwrap()
		.unwrap()
		.ordered();
	let waiter = kio::Waiter::noop();
	assert!(sub.poll_next_item(&waiter).is_pending());
	let track::Received::Group(mut rest) = a.create_group_at(group::Info { start: 0 }, 1, 0..0).unwrap() else {
		panic!("nothing else holds the group");
	};
	rest.write_frame(Frame::new(ts(0), b"x".as_ref())).unwrap();
	rest.finish().unwrap();
	for key in 1..4 {
		write(&a, key);
	}

	let b = copy();
	for key in 0..4 {
		write(&b, key);
	}
	routes.serve(b.consume());
	let mut items = Vec::new();
	let end = loop {
		match sub.poll_next_item(&waiter) {
			Poll::Ready(Ok(Some(track::Item::Group(group)))) => items.push(format!("group {}", group.start)),
			Poll::Ready(Ok(Some(track::Item::Gap { range, .. }))) => items.push(format!("gap {range:?}")),
			end => break end,
		}
	};
	assert_eq!(items, ["group 0", "group 1", "group 2", "group 3"]);
	assert!(matches!(end, Poll::Ready(Ok(None))), "the read ends");
}

/// A replaced copy that got no group yet still backs one at or past where it was asked to
/// start: its first group may still land within the grace.
#[test]
fn a_replaced_copy_backs_a_group_before_its_first_arrival() {
	for ordered in [false, true] {
		let routes = Producer::new();
		let logical = logical(&routes);
		let a = copy();
		routes.serve(a.consume());
		let mut sub = subscribe(&logical, HOUR);
		write(&a, 0);
		assert_eq!(drain(&mut sub, ordered), [0]);
		a.clone().abort(Error::Dropped).unwrap();
		let b = copy();
		routes.serve(b.consume());
		let c = copy();
		routes.serve(c.consume());

		let mut failing = c.create_empty(group::Info { start: 1 }).unwrap();
		failing.write_frame(Frame::new(ts(1), b"a".as_ref())).unwrap();
		let noop = kio::Waiter::noop();
		let res = match ordered {
			true => sub.poll_next_group(&noop),
			false => sub.poll_recv_group(&noop),
		};
		let Poll::Ready(Ok(Some(mut reading))) = res else {
			panic!("expected group 1");
		};
		assert_eq!(read(&mut reading), Some(b"a".to_vec()));
		assert_eq!(drain(&mut sub, ordered), Vec::<u64>::new());

		// b's first group lands only now, and c's copy of it fails.
		let mut whole = b.create_empty(group::Info { start: 1 }).unwrap();
		whole.write_frame(Frame::new(ts(1), b"a".as_ref())).unwrap();
		whole.write_frame(Frame::new(ts(2), b"b".as_ref())).unwrap();
		whole.finish().unwrap();
		failing
			.handle()
			.abort(Error::Stream(StreamError::Session(SessionError::Cancel)))
			.unwrap();
		assert_eq!(read(&mut reading), Some(b"b".to_vec()), "ordered={ordered}");
		assert_eq!(read(&mut reading), None);
	}
}

/// A capped cursor never probes the gap outside its cap, but the resume reader still
/// waits for it. Its grace must wake the clean end before the replacement's budget.
#[test]
fn a_replaced_copys_gap_wakes_the_clean_end_at_its_grace() {
	for first_group in [false, true] {
		for ordered in [false, true] {
			let routes = Producer::new();
			let logical = logical(&routes);
			let a = received_copy();
			let pool = a.broadcast().pool.clone();
			let opened = a.consume().now();
			let noop = kio::Waiter::noop();
			pool.poll(opened, &noop);
			routes.serve(a.consume());
			let budget = Duration::from_secs(1);
			let mut sub = subscribe(&logical, budget);
			write(&a, 0);
			write(&a, 2);
			assert_eq!(drain(&mut sub, false), [2, 0]);

			pool.poll(opened.saturating_add(budget / 2), &noop);
			let b = copy();
			write(&b, if first_group { 3 } else { 2 });
			routes.serve(b.consume());
			if first_group {
				assert_eq!(recv(&mut sub).start, 3);
			}
			let _b = b.finish().unwrap();
			sub.set_range(..1);
			let wake = Arc::new(Wake::default());
			let waiter = kio::Waiter::new(wake.clone().into());
			let mut poll = || match ordered {
				true => sub.poll_next_group(&waiter),
				false => sub.poll_recv_group(&waiter),
			};
			assert!(poll().is_pending());
			wake.0.store(false, std::sync::atomic::Ordering::Relaxed);
			assert!(poll().is_pending());
			assert!(!wake.0.load(std::sync::atomic::Ordering::Relaxed));

			let deadline = opened.saturating_add(budget);
			assert_eq!(
				pool.poll(deadline.saturating_sub(Duration::from_micros(1)), &noop),
				Some(deadline)
			);
			assert!(
				!wake.0.load(std::sync::atomic::Ordering::Relaxed),
				"not before the grace"
			);
			pool.poll(deadline, &noop);
			assert!(
				wake.0.load(std::sync::atomic::Ordering::Relaxed),
				"first_group={first_group}, ordered={ordered}: the gap's grace wakes the reader"
			);
			assert!(matches!(poll(), Poll::Ready(Ok(None))));
		}
	}
}

/// A read parked on that wait, which never looks at the route, still wakes once the
/// front serves another route.
#[test]
fn a_read_waiting_past_a_drained_copy_wakes_when_the_route_changes() {
	let routes = Producer::new();
	let logical = logical(&routes);
	let a = received_copy();
	routes.serve(a.consume());
	let mut sub = subscribe(&logical, Duration::from_secs(1));
	write(&a, 0);
	write(&a, 2);
	assert_eq!(drain(&mut sub, false), [2, 0]);

	let b = copy();
	write(&b, 2);
	let b = b.finish().unwrap();
	routes.serve(b.consume());
	let wake = Arc::new(Wake::default());
	let waiter = kio::Waiter::new(wake.clone().into());
	assert!(sub.poll_recv_group(&waiter).is_pending(), "group 1 may still land");
	// Bounding the replaced copy updates its subscription, which wakes the read once.
	wake.0.store(false, std::sync::atomic::Ordering::Relaxed);
	assert!(sub.poll_recv_group(&waiter).is_pending());
	assert!(
		sub.poll_recv_group(&waiter).is_pending(),
		"nothing fired, so it parks again"
	);
	assert!(!wake.0.load(std::sync::atomic::Ordering::Relaxed));

	let c = copy();
	routes.serve(c.consume());
	assert!(wake.0.load(std::sync::atomic::Ordering::Relaxed));
}

/// A resumed read that found nothing parks again at once until something it parked on
/// fires, but parks anew for another task, which the next group then wakes instead.
#[test]
fn an_idle_resumed_read_parks_for_the_task_polling_it() {
	for ordered in [false, true] {
		let routes = Producer::new();
		let logical = logical(&routes);
		let a = copy();
		routes.serve(a.consume());
		let mut sub = subscribe(&logical, Duration::from_secs(1));
		write(&a, 0);
		let mut read = |waiter: &kio::Waiter| match ordered {
			true => sub.poll_next_group(waiter),
			false => sub.poll_recv_group(waiter),
		};
		let first = Arc::new(Wake::default());
		let waiter = kio::Waiter::new(first.clone().into());
		assert!(matches!(read(&waiter), Poll::Ready(Ok(Some(_)))));
		assert!(read(&waiter).is_pending());
		assert!(read(&waiter).is_pending(), "nothing fired, so it parks again");
		assert!(!first.0.load(std::sync::atomic::Ordering::Relaxed));

		let other = Arc::new(Wake::default());
		let moved = kio::Waiter::new(other.clone().into());
		assert!(read(&moved).is_pending());
		write(&a, 1);
		assert!(
			other.0.load(std::sync::atomic::Ordering::Relaxed),
			"the next group wakes the task that polled last"
		);
		assert!(matches!(read(&moved), Poll::Ready(Ok(Some(_)))));
	}
}

/// A group read past where the copy continuing it closes it short fails with the verdict
/// of the route that took over from that copy, when that route gave the group up.
#[test]
#[cfg(feature = "async")]
fn a_short_close_below_the_frames_read_fails_with_the_next_routes_verdict() {
	let routes = Producer::new();
	let logical = logical(&routes);
	let a = copy();
	routes.serve(a.consume());
	let mut sub = subscribe(&logical, HOUR);
	let mut first = a.create_empty(group::Info { start: 1 }).unwrap();
	first.write_frame(Frame::new(ts(1), b"a".as_ref())).unwrap();
	first.write_frame(Frame::new(ts(2), b"b".as_ref())).unwrap();
	let mut reading = recv(&mut sub);
	assert_eq!(read(&mut reading), Some(b"a".to_vec()));
	assert_eq!(read(&mut reading), Some(b"b".to_vec()));

	// The read moves onto b at frame 2 once a fails, and waits there.
	let b = copy();
	routes.serve(b.consume());
	let mut second = b.create_empty(group::Info { start: 1 }).unwrap();
	second.write_frame(Frame::new(ts(1), b"a".as_ref())).unwrap();
	a.clone().abort(Error::Dropped).unwrap();
	assert!(reading.poll_read_frame(&kio::Waiter::noop()).is_pending());
	// b closes the group below that frame, and c, which took over, gave it up.
	second.finish().unwrap();
	let c = copy();
	routes.serve(c.consume());
	c.drop_groups(1..2);
	for _ in 0..2 {
		let Poll::Ready(Err(err)) = reading.poll_read_frame(&kio::Waiter::noop()) else {
			panic!("the group fails");
		};
		assert_eq!(StreamError::from(&err), StreamError::NotFound, "{err:?}");
	}
	drop(first);
}

/// A drop poll with nothing to report still lets go of a replaced copy once the last
/// group handed out from it is dropped: nothing wakes the parked group read for that.
#[test]
#[cfg(feature = "async")]
fn a_drop_poll_lets_go_a_replaced_copy_once_its_group_is_dropped() {
	let routes = Producer::new();
	let logical = logical(&routes);
	let a = copy();
	routes.serve(a.consume());
	let mut sub = subscribe(&logical, HOUR);
	write(&a, 0);
	let Poll::Ready(Ok(Some(held))) = sub.poll_recv_group(&kio::Waiter::noop()) else {
		panic!("expected group 0");
	};
	let b = copy();
	routes.serve(b.consume());
	write(&b, 1);
	assert_eq!(drain(&mut sub, false), [1]);
	assert_eq!(copies(&routes), 2, "the held group keeps its copy");

	drop(held);
	assert!(sub.poll_drop(&kio::Waiter::noop()).is_pending());
	assert_eq!(copies(&routes), 1, "the replaced copy was let go");
}

/// A group still read from a replaced copy keeps that copy, even once the copy neither
/// caches it nor may land it again within its grace, until the read lets it go.
#[test]
#[cfg(feature = "async")]
fn a_held_group_keeps_its_replaced_copy_until_it_is_dropped() {
	let routes = Producer::new();
	let logical = logical(&routes);
	let a = received_copy();
	let pool = a.broadcast().pool.clone();
	let opened = a.consume().now();
	let noop = kio::Waiter::noop();
	pool.poll(opened, &noop);
	routes.serve(a.consume());
	let budget = Duration::from_secs(1);
	let mut sub = subscribe(&logical, budget);
	let mut open = a.create_empty(group::Info { start: 0 }).unwrap();
	open.write_frame(Frame::new(ts(0), b"a".as_ref())).unwrap();
	let mut reading = recv(&mut sub);
	assert_eq!(read(&mut reading), Some(b"a".to_vec()));

	let b = copy();
	routes.serve(b.consume());
	write(&b, 1);
	assert_eq!(drain(&mut sub, false), [1]);
	open.handle()
		.abort(Error::Stream(StreamError::DeliveryTimeout))
		.unwrap();
	pool.poll(opened.saturating_add(budget), &noop);
	assert!(sub.poll_recv_group(&fresh()).is_pending());
	assert_eq!(copies(&routes), 2, "group 0 is still read from the replaced copy");

	drop(reading);
	assert!(sub.poll_recv_group(&fresh()).is_pending());
	assert_eq!(copies(&routes), 1);
}

/// A group the serving copy aborts and re-creates is handed out once, as it is to a
/// direct reader of that copy.
#[test]
fn a_recreated_group_is_handed_out_once() {
	let routes = Producer::new();
	let logical = logical(&routes);
	let a = copy();
	routes.serve(a.consume());
	let mut sub = subscribe(&logical, HOUR);
	write(&a, 0);
	let open = a.create_empty(group::Info { start: 1 }).unwrap();
	assert_eq!(drain(&mut sub, false), [1, 0]);

	open.handle().abort(Error::Stream(StreamError::Cancel)).unwrap();
	write(&a, 1);
	write(&a, 2);
	assert_eq!(drain(&mut sub, false), [2]);
}

/// A range added behind a resumed reader caught up at the live edge hands out the older
/// group its route delivers after the update, though the reader's budget folded that gap
/// before any range held it.
#[test]
fn a_range_added_behind_a_caught_up_resumed_read_hands_out_what_arrives_later() {
	let routes = Producer::new();
	let logical = logical(&routes);
	let a = received_copy();
	routes.serve(a.consume());
	let latest = Subscription::default().with_ranges([track::Range::from(crate::track::Start::LATEST)]);
	let mut sub = logical.consume().subscribe(latest).now_or_never().unwrap().unwrap();
	write(&a, 5);
	assert_eq!(drain(&mut sub, false), [5]);
	write(&a, 6);
	write(&a, 7);
	assert_eq!(drain(&mut sub, false), [7, 6]);
	sub.edit(track::Edit {
		placed: Default::default(),
		retire: Vec::new(),
		add: vec![(1, track::Range::groups(3..=3))],
		feed: false,
	})
	.unwrap();
	assert_eq!(drain(&mut sub, false), Vec::<u64>::new(), "nothing held there yet");
	write(&a, 3);
	assert_eq!(drain(&mut sub, false), [3]);

	// Nor when another handle updates the ranges and the group lands before the reader
	// reads again.
	let ranges = [
		track::Range::from(crate::track::Start::LATEST),
		track::Range::groups(3..=4),
	];
	sub.control().update(sub.subscription().with_ranges(ranges)).unwrap();
	write(&a, 4);
	assert_eq!(drain(&mut sub, false), [4]);
}

/// A serving copy that ran out at its session's settled end still hands out a group in
/// flight below that end while a copy it replaced holds the read open, and wakes the read.
#[test]
fn a_late_group_on_a_drained_serving_copy_is_read() {
	let routes = Producer::new();
	let logical = logical(&routes);
	let a = received_copy();
	routes.serve(a.consume());
	let mut sub = subscribe(&logical, HOUR);
	write(&a, 0);
	assert_eq!(drain(&mut sub, false), [0]);
	write(&a, 2);

	// The replaced copy, capped at 2, may still deliver 1, which the new route is asked for.
	let b = received_copy();
	routes.serve(b.consume());
	assert_eq!(drain(&mut sub, false), [2]);
	write(&b, 3);
	assert_eq!(drain(&mut sub, false), [3]);
	b.finish_shared().unwrap();
	let wake = Arc::new(Wake::default());
	let waiter = kio::Waiter::new(wake.clone().into());
	assert!(
		sub.poll_recv_group(&waiter).is_pending(),
		"the replaced copy may still deliver 1"
	);

	write(&b, 1);
	assert!(
		wake.0.load(std::sync::atomic::Ordering::Relaxed),
		"the late group wakes the read"
	);
	assert_eq!(drain(&mut sub, false), [1]);
}

/// Ranges a front's reader edits one key at a time reach each of its copies as an edit,
/// keyed as the reader keys them, and place the reader's window where the same ranges
/// given whole do, across a route switch and copies answered or not.
#[test]
fn edited_ranges_reach_every_copy_as_given_whole() {
	use rand::{RngExt, SeedableRng};
	let mut rng = rand::rngs::StdRng::seed_from_u64(0x66726f6e74);
	let routes = Producer::new();
	let groups = || {
		let copy = copy();
		for key in (0..20_000).step_by(1000) {
			write(&copy, key);
		}
		copy
	};
	let (a, b) = (groups(), groups());
	routes.serve(a.consume());
	let range = |rng: &mut rand::rngs::StdRng| {
		let start = match rng.random_range(0..4) {
			0 => track::Start::Oldest,
			_ => track::Start::Time(rng.random_range(0..24_000)),
		};
		let end = rng.random_bool(0.6).then(|| rng.random_range(0..24_000));
		track::Range {
			start,
			end,
			..Default::default()
		}
	};
	let answer = |sub: &Subscriber| {
		let mut reader = sub.reader();
		let groups = reader.groups;
		for copy in &mut reader.copies {
			let _ = copy.poll_ready(groups, &kio::Waiter::noop());
		}
	};
	// Key 0 is the default subscription's one range.
	let mut live = BTreeMap::from([(0, track::Range::from(track::Start::LATEST))]);
	let (mut next, mut placed) = (0, 0);
	let edited = routes.consume().subscribe(Subscription::default().into(), None);
	for step in 0..300 {
		match step {
			50 => answer(&edited),
			150 => routes.serve(b.consume()),
			200 => answer(&edited),
			_ => {}
		}
		let retire: Vec<u64> = live.keys().copied().filter(|_| rng.random_bool(0.2)).collect();
		let add: Vec<(u64, track::Range)> = (0..rng.random_range(0..3))
			.map(|_| {
				next += 1;
				(next, range(&mut rng))
			})
			.collect();
		for key in &retire {
			live.remove(key);
		}
		live.extend(add.iter().copied());
		edited
			.subscription()
			.edit(track::Edit {
				placed: Default::default(),
				retire,
				add,
				feed: false,
			})
			.unwrap();
		edited.mirror().sync();
		{
			let reader = edited.reader();
			assert!(reader.mirrored.ranges().iter().eq(live.iter()), "step {step}");
			if let Some(Resumed::Ranges(keys)) = &reader.resumed {
				assert!(
					keys.iter().all(|key| live.contains_key(key)),
					"step {step}: only live ranges wait to be backfilled"
				);
			}
			for copy in &reader.copies {
				let held = copy.preferences().read();
				let keys: Vec<u64> = held.ranges().map(|(key, _)| key).collect();
				assert!(
					keys.iter().eq(live.keys()),
					"step {step}: the copy keys as the reader does"
				);
				for key in keys {
					assert_eq!(
						held.range(key).map(|range| (range, held.placed(key))),
						copy.wire(&reader.mirrored, key),
						"step {step}, key {key}"
					);
				}
			}
		}
		if step < 50 {
			continue;
		}
		let whole = routes
			.consume()
			.subscribe(Subscription::default().with_ranges(live.values().copied()).into(), None);
		answer(&whole);
		let resolved = edited.resolved_keys(live.keys().copied());
		assert_eq!(resolved, whole.resolved_keys(0..live.len() as u64), "step {step}");
		assert_eq!(edited.runs(0), whole.runs(0), "step {step}");
		placed += resolved.iter().flatten().count();
	}
	assert!(placed > 1000, "the copies placed the ranges: {placed}");
}

/// A held subscription asked whole resumes where its readers got to, as a new copy is
/// asked, and a reader's edit then reaches it as an edit, in the readers' order, even
/// while they need the live feed. A change of feed, which only a whole ask carries, keys
/// its ranges by position again.
#[test]
#[cfg(feature = "async")]
fn a_held_subscription_follows_its_readers_terms_edit_by_edit() {
	let routes = Producer::new();
	let logical = logical(&routes);
	let a = copy();
	routes.serve(a.consume());
	let mut terms = Subscription::default().with_max(HOUR).ordered(track::Order::Ascending);
	terms.feed = true;
	let mut holder = logical.consume().subscribe(terms).now_or_never().unwrap().unwrap();
	write(&a, 0);
	assert_eq!(recv(&mut holder).start, 0);

	let b = copy();
	let weak = logical.weak();
	let mut held = super::Held::new(b.consume().subscribe(Subscription::default()));
	assert!(routes.follow(&mut held, &weak));
	assert_eq!(
		b.subscription().unwrap().resume,
		Some(Position::new(0, 1)),
		"past the group the reader holds"
	);

	let revision = held.sub.preferences().read().revision;
	holder
		.edit(track::Edit {
			placed: Default::default(),
			retire: Vec::new(),
			add: vec![(
				1,
				track::Range {
					start: crate::track::Start::Time(5),
					end: None,
					order: track::Order::Ascending,
					..Default::default()
				},
			)],
			feed: true,
		})
		.unwrap();
	assert!(routes.follow(&mut held, &weak));
	{
		let asked = held.sub.preferences().read();
		assert!(
			matches!(asked.changes(revision), track::Changes::Keys(_)),
			"asked as an edit, not whole"
		);
		assert_eq!(asked.subscription().policy().order, track::Order::Ascending);
	}

	// Retiring the first range leaves the held subscription keyed past it. A feed only
	// a whole ask carries then keys the same ranges by position again.
	holder
		.edit(track::Edit {
			placed: Default::default(),
			retire: vec![0],
			add: Vec::new(),
			feed: true,
		})
		.unwrap();
	assert!(routes.follow(&mut held, &weak));
	let mut unfed = holder.subscription();
	unfed.feed = false;
	holder.update(unfed).unwrap();
	assert!(routes.follow(&mut held, &weak));
	let asked = held.sub.preferences().read();
	assert!(!asked.subscription().feed);
	assert_eq!(asked.ranges().map(|(key, _)| key).collect::<Vec<_>>(), [0]);
}

/// A held subscription following its readers' demand asks, edit by edit, for the ranges
/// the whole fold does, as readers edit their ranges, arrive, and leave, and keeps an
/// entry only for each reader still here.
#[test]
fn a_held_subscription_follows_each_edit_as_the_whole_fold() {
	use rand::{RngExt, SeedableRng};
	let mut rng = rand::rngs::StdRng::seed_from_u64(0x68656c64);
	let routes = Producer::new();
	let a = copy();
	for key in (0..20_000).step_by(1000) {
		write(&a, key);
	}
	let logical = logical(&routes);
	routes.serve(a.consume());
	let weak = logical.weak();
	let range = |rng: &mut rand::rngs::StdRng| {
		let start = match rng.random_range(0..4) {
			0 => track::Start::Oldest,
			_ => track::Start::Time(rng.random_range(0..24_000)),
		};
		let end = rng.random_bool(0.6).then(|| rng.random_range(0..24_000));
		let priority = rng.random_range(0..3);
		track::Range {
			start,
			end,
			priority,
			..Default::default()
		}
	};
	let reader = || {
		logical
			.consume()
			.subscribe(Subscription::default())
			.now_or_never()
			.unwrap()
			.unwrap()
	};
	// Each reader with its live keys; key 0 is the default subscription's one range.
	let mut readers: Vec<(track::Subscriber, Vec<u64>, u64)> = (0..3).map(|_| (reader(), vec![0], 0)).collect();
	let mut held = super::Held::new(a.consume().subscribe(Subscription::default()));
	let sorted = |mut ranges: Vec<track::Range>| {
		ranges.sort_unstable();
		ranges
	};
	for step in 0..400 {
		match rng.random_range(0..20) {
			0 => readers.push((reader(), vec![0], 0)),
			1 if readers.len() > 1 => {
				readers.swap_remove(rng.random_range(0..readers.len()));
			}
			_ => {
				let index = rng.random_range(0..readers.len());
				let (sub, live, next) = &mut readers[index];
				let retire: Vec<u64> = live.iter().copied().filter(|_| rng.random_bool(0.2)).collect();
				live.retain(|key| !retire.contains(key));
				let add: Vec<(u64, track::Range)> = (0..rng.random_range(0..3))
					.map(|_| {
						*next += 1;
						live.push(*next);
						(*next, range(&mut rng))
					})
					.collect();
				sub.edit(track::Edit {
					placed: Default::default(),
					retire,
					add,
					feed: false,
				})
				.unwrap();
			}
		}
		assert!(routes.follow(&mut held, &weak));
		let (demand, subscribers) = weak.subscription().unwrap();
		let whole = routes.subscription(demand.clone(), subscribers);
		let asked = held.sub.preferences().read().subscription();
		assert_eq!(sorted(asked.ranges), sorted(whole.ranges), "step {step}");
		// A reader that left takes its entry, and the allocation that entry kept, with it.
		let folded = held.fold.as_ref().map_or(0, |fold| fold.readers.len());
		assert_eq!(folded, readers.len(), "step {step}");
	}
	readers.clear();
	assert!(!routes.follow(&mut held, &weak), "the last reader lets it go");
}

/// A time start widened under the serving copy's resume point starts at the group holding
/// that time, as a plain reader of the route would, not at a group key equal to it.
#[kio::test]
async fn a_time_start_under_the_resume_point_reads_the_group_holding_it() {
	let routes = Producer::new();
	let logical = logical(&routes);
	let a = received_copy();
	let b = received_copy();
	for copy in [&a, &b] {
		write(copy, 6);
		write(copy, 8);
	}
	routes.serve(a.consume());
	let from = |time| {
		Subscription::default()
			.with_ranges([track::Range {
				start: crate::track::Start::Time(time),
				end: None,
				..Default::default()
			}])
			.with_max(HOUR)
	};
	let mut sub = logical.consume().subscribe(from(8)).now_or_never().unwrap().unwrap();
	assert_eq!(drain(&mut sub, false), [8]);
	// B resumes past 8, holding 6 and 8, and its next group lets A go.
	routes.serve(b.consume());
	write(&b, 9);
	assert_eq!(drain(&mut sub, false), [9]);
	a.abort(Error::Stream(StreamError::Cancel)).unwrap();
	sub.update(from(7)).unwrap();
	assert_eq!(drain(&mut sub, false), [6]);
	assert_eq!(sub.resolved_range(0).map(|resolved| resolved.start), Some(6));
	write(&b, 10);
	assert_eq!(drain(&mut sub, false), [10]);
}

/// A gap declared skipped right after a group already read is not asked of the next route, which
/// would send that group again as the one holding every time in the gap. One not declared is.
#[kio::test]
async fn a_skip_after_a_read_group_is_not_asked_again() {
	for skipped in [true, false] {
		let routes = Producer::new();
		let logical = logical(&routes);
		let a = received_copy();
		routes.serve(a.consume());
		let from = Subscription::default().with_ranges([track::Range::groups(6..)]);
		let mut sub = logical.consume().subscribe(from).now_or_never().unwrap().unwrap();
		write(&a, 6);
		write(&a, 8);
		assert_eq!(drain(&mut sub, false), [8, 6]);
		if skipped {
			a.skip_groups(7..8);
		}
		let b = received_copy();
		routes.serve(b.consume());
		a.abort(Error::Stream(StreamError::Cancel)).unwrap();
		assert_eq!(drain(&mut sub, false), Vec::<u64>::new());
		let asked = b.subscription().expect("subscribed").start();
		assert_eq!(asked, Some(if skipped { 8 } else { 7 }), "skipped {skipped}");
	}
}

/// How a reader came to count group 6 as handed out.
#[derive(Clone, Copy, Debug, PartialEq)]
enum Passed {
	/// It read the group, which the next route holds too, ended where given.
	Read(Option<u64>),
	/// It read the group, which no copy holds any more.
	Gone,
	/// The group fell past its budget unread.
	Folded,
}

/// A range starting at a group already read, or in the gap declared skipped after it while that
/// group spans the start, is placed at that group without asking the next route. That route says
/// where the start is once the group's End may come first, or the group was only counted as handed
/// out. Either way the range starts where a plain reader of the route would, even once the record
/// compacted the gap.
#[kio::test]
async fn a_start_in_a_skip_is_placed_at_the_group_read_before_it() {
	let ways = [
		Passed::Read(None),
		Passed::Read(Some(7)),
		Passed::Read(Some(9)),
		Passed::Gone,
		Passed::Folded,
	];
	for (passed, compacted) in ways.into_iter().flat_map(|passed| [(passed, false), (passed, true)]) {
		for start in 6..10 {
			let case = format!("{passed:?}, start {start}, compacted {compacted}");
			let end = match passed {
				Passed::Read(end) => end,
				_ => None,
			};
			let skips = end.unwrap_or(7)..10;
			let six = |track: &track::Producer| {
				let mut group = track.create_empty(group::Info { start: 6 }).unwrap();
				group.write_frame(Frame::new(ts(6), b"x".as_ref())).unwrap();
				match end {
					Some(end) => drop(group.finish_at(end).unwrap()),
					None => drop(group.finish().unwrap()),
				}
			};
			let routes = Producer::new();
			let logical = logical(&routes);
			let a = received_copy();
			routes.serve(a.consume());
			let from = |start| Subscription::default().with_ranges([track::Range::groups(start..)]);
			let mut sub = logical.consume().subscribe(from(5)).now_or_never().unwrap().unwrap();
			if passed != Passed::Folded {
				six(&a);
				assert_eq!(drain(&mut sub, false), [6], "{case}");
			}
			write(&a, 10);
			assert_eq!(drain(&mut sub, false), [10], "{case}");
			if passed == Passed::Folded {
				let held = Cover::new(std::iter::once(5..=u64::MAX));
				sub.record_mut().delivered.fold_below(7, Some(&held));
			}
			a.skip_groups(skips.clone());
			if compacted {
				sub.record_mut().delivered.compact_skip(skips.clone());
			}

			let b = received_copy();
			b.skip_groups(skips);
			if matches!(passed, Passed::Read(_)) {
				six(&b);
			}
			routes.serve(b.consume());
			a.abort(Error::Stream(StreamError::Cancel)).unwrap();
			assert_eq!(drain(&mut sub, false), Vec::<u64>::new(), "{case}");
			sub.update(from(start)).unwrap();
			assert_eq!(drain(&mut sub, false), Vec::<u64>::new(), "{case}");

			let placed = |sub: &mut track::Subscriber| sub.resolved_range(0).map(|resolved| resolved.start);
			let local = match passed {
				Passed::Read(None) => true,
				Passed::Read(_) | Passed::Gone => start == 6,
				// Compacted too, everything from 6 was judged: none of it goes out again.
				Passed::Folded => start == 6 && compacted,
			};
			let asked = b.subscription().expect("subscribed").start();
			// A route holding the group answers from its cache at once, leaving nothing asked.
			if local || !matches!(passed, Passed::Read(_)) {
				assert_eq!(asked, Some(if local { 10 } else { start }), "{case}");
			}
			if !matches!(passed, Passed::Read(_)) {
				assert_eq!(placed(&mut sub), local.then_some(6), "{case}");
				six(&b);
				assert_eq!(drain(&mut sub, false), Vec::<u64>::new(), "{case}");
			}
			let mut plain = b.consume().subscribe(from(start)).now_or_never().unwrap().unwrap();
			drain(&mut plain, false);
			let expected = placed(&mut plain);
			let ended = end.filter(|end| start >= *end);
			assert_eq!(expected, Some(ended.unwrap_or(6)), "{case}");
			assert_eq!(placed(&mut sub), expected, "{case}");
		}
	}
}

/// As [`a_time_start_under_the_resume_point_reads_the_group_holding_it`], with the group
/// holding the time still to land when the backfill learns no group sits between it and
/// the resume point: the backfill is kept for it, below where it was asked from.
#[kio::test]
async fn a_backfill_waits_for_the_group_holding_a_time_under_its_floor() {
	let routes = Producer::new();
	let logical = logical(&routes);
	let a = received_copy();
	write(&a, 6);
	write(&a, 8);
	let b = received_copy();
	write(&b, 8);
	routes.serve(a.consume());
	let from = |time| {
		Subscription::default()
			.with_ranges([track::Range {
				start: crate::track::Start::Time(time),
				end: None,
				..Default::default()
			}])
			.with_max(HOUR)
	};
	let mut sub = logical.consume().subscribe(from(8)).now_or_never().unwrap().unwrap();
	assert_eq!(drain(&mut sub, false), [8]);
	routes.serve(b.consume());
	write(&b, 9);
	assert_eq!(drain(&mut sub, false), [9]);
	a.abort(Error::Stream(StreamError::Cancel)).unwrap();
	sub.update(from(7)).unwrap();
	b.skip_groups(7..8);
	assert_eq!(drain(&mut sub, false), Vec::<u64>::new());
	write(&b, 10);
	assert_eq!(drain(&mut sub, false), [10]);
	write(&b, 6);
	assert_eq!(drain(&mut sub, false), [6]);
}

/// As [`a_backfill_waits_for_the_group_holding_a_time_under_its_floor`], with the group
/// landing as a later resume point widens the backfill for a gap above its floor alone: once
/// the local bounds change, it still hands out that group under its floor, unasked again.
#[kio::test]
async fn a_backfill_widened_past_its_time_start_still_reads_the_group_holding_it() {
	let routes = Producer::new();
	let logical = logical(&routes);
	let a = received_copy();
	write(&a, 6);
	write(&a, 8);
	let b = received_copy();
	write(&b, 8);
	routes.serve(a.consume());
	let from = |time| {
		Subscription::default()
			.with_ranges([track::Range {
				start: crate::track::Start::Time(time),
				end: None,
				..Default::default()
			}])
			.with_max(HOUR)
	};
	let mut sub = logical.consume().subscribe(from(8)).now_or_never().unwrap().unwrap();
	assert_eq!(drain(&mut sub, false), [8]);
	routes.serve(b.consume());
	write(&b, 9);
	assert_eq!(drain(&mut sub, false), [9]);
	a.abort(Error::Stream(StreamError::Cancel)).unwrap();
	sub.update(from(7)).unwrap();
	b.skip_groups(7..8);
	assert_eq!(drain(&mut sub, false), Vec::<u64>::new());
	write(&b, 10);
	assert_eq!(drain(&mut sub, false), [10]);
	// Before the read looks again, 6 lands, the route flaps back past 10, and the range
	// moves to 6, leaving 7, which no group holds, the lowest key to ask for.
	write(&b, 6);
	let c = copy();
	routes.serve(c.consume());
	routes.serve(b.consume());
	sub.update(from(6)).unwrap();
	write(&b, 11);
	assert_eq!(recv(&mut sub).start, 11);
	// A new local cap applies the local bounds to every copy again.
	let mut sub = sub.with_range(..100);
	assert_eq!(recv(&mut sub).start, 6);
	// From the copy that held it: the route is not asked for it again.
	assert!(!asked_for(&b, 6), "{:?}", b.subscription());
}

/// As [`a_time_start_under_the_resume_point_reads_the_group_holding_it`], for ranges
/// widened while the serving copy has yet to answer, so its cache places nothing: the
/// backfill asked from below its resume point places the start.
#[test]
#[cfg(feature = "async")]
fn a_backfill_places_a_time_start_its_serving_copy_raised() {
	let routes = Producer::new();
	let logical = logical(&routes);
	let a = received_copy();
	write(&a, 6);
	write(&a, 8);
	routes.serve(a.consume());
	let from = |time| {
		Subscription::default()
			.with_ranges([track::Range {
				start: crate::track::Start::Time(time),
				end: None,
				..Default::default()
			}])
			.with_max(HOUR)
	};
	let mut sub = logical.consume().subscribe(from(8)).now_or_never().unwrap().unwrap();
	assert_eq!(drain(&mut sub, false), [8]);
	let b = track::Request::new(Arc::new(broadcast::Info::default()), "video");
	routes.serve(b.consume());
	// The read subscribes the replacement, from 8, which has not answered yet.
	assert_eq!(drain(&mut sub, false), Vec::<u64>::new());
	a.abort(Error::Stream(StreamError::Cancel)).unwrap();
	sub.update(from(7)).unwrap();
	assert_eq!(drain(&mut sub, false), Vec::<u64>::new());

	let b = b.accept(crate::track::Info::timed());
	b.received();
	for key in [6, 8, 9] {
		write(&b, key);
	}
	let mut read = drain(&mut sub, false);
	read.sort_unstable();
	assert_eq!(read, [6, 9]);
	assert_eq!(sub.resolved_range(0).map(|resolved| resolved.start), Some(6));
}

/// As [`a_backfill_places_a_time_start_its_serving_copy_raised`], beside a range still
/// waiting on a group past the live edge: the raised start's backfill is asked without
/// waiting for that range to place.
#[test]
#[cfg(feature = "async")]
fn a_backfill_places_a_raised_start_beside_a_waiting_range() {
	let routes = Producer::new();
	let logical = logical(&routes);
	let a = received_copy();
	write(&a, 6);
	write(&a, 8);
	routes.serve(a.consume());
	let range = |start, end: Option<u64>| track::Range {
		start: crate::track::Start::Time(start),
		end,
		..Default::default()
	};
	let subscription = |ranges: Vec<track::Range>| Subscription::default().with_ranges(ranges).with_max(HOUR);
	let mut sub = logical
		.consume()
		.subscribe(subscription(vec![range(8, None)]))
		.now_or_never()
		.unwrap()
		.unwrap();
	assert_eq!(drain(&mut sub, false), [8]);
	let b = track::Request::new(Arc::new(broadcast::Info::default()), "video");
	routes.serve(b.consume());
	assert_eq!(drain(&mut sub, false), Vec::<u64>::new());
	a.abort(Error::Stream(StreamError::Cancel)).unwrap();
	sub.update(subscription(vec![range(7, Some(8)), range(20, None)]))
		.unwrap();
	assert_eq!(drain(&mut sub, false), Vec::<u64>::new());

	let b = b.accept(crate::track::Info::timed());
	b.received();
	for key in [6, 8] {
		write(&b, key);
	}
	assert_eq!(drain(&mut sub, false), [6]);
	assert_eq!(sub.resolved_range(0).map(|resolved| resolved.start), Some(6));
}

/// A reader of time 5 on, which read groups 5 to 8 from copy `a` before the switch to `b`,
/// an empty received copy that resumes at 8: the routes, the logical track, `a`, `b`, and
/// the reader.
fn read_to_8() -> (
	Producer,
	track::RouteProducer,
	track::Producer,
	track::Producer,
	track::Subscriber,
) {
	let routes = Producer::new();
	let logical = logical(&routes);
	let a = received_copy();
	for key in 5..=8 {
		write(&a, key);
	}
	routes.serve(a.consume());
	let mut sub = logical
		.consume()
		.subscribe(from_times(&[5]))
		.now_or_never()
		.unwrap()
		.unwrap();
	let mut read = drain(&mut sub, false);
	read.sort_unstable();
	assert_eq!(read, [5, 6, 7, 8]);
	let b = received_copy();
	routes.serve(b.consume());
	assert_eq!(drain(&mut sub, false), Vec::<u64>::new());
	(routes, logical, a, b, sub)
}

/// A subscription of a range from each time, within an hour.
fn from_times(times: &[u64]) -> Subscription {
	Subscription::default()
		.with_ranges(times.iter().map(|time| track::Range {
			start: track::Start::Time(*time),
			end: None,
			..Default::default()
		}))
		.with_max(HOUR)
}

/// A raised time start whose groups from its time the reader already holds is placed at
/// its time, with no backfill.
#[test]
fn a_raised_start_the_reader_holds_places_at_its_time() {
	let (routes, _logical, a, _b, mut sub) = read_to_8();
	a.abort(Error::Stream(StreamError::Cancel)).unwrap();
	sub.update(from_times(&[6])).unwrap();
	assert_eq!(drain(&mut sub, false), Vec::<u64>::new());
	assert_eq!(sub.resolved_range(0).map(|resolved| resolved.start), Some(6));
	assert_eq!(copies(&routes), 1, "nothing is backfilled");
}

/// As [`a_raised_start_the_reader_holds_places_at_its_time`], beside a range still waiting
/// on its anchors: the raised start is placed only once every other range is.
#[test]
fn a_held_raised_start_waits_for_a_range_beside_it() {
	let (_routes, _logical, a, b, mut sub) = read_to_8();
	a.abort(Error::Stream(StreamError::Cancel)).unwrap();
	sub.update(from_times(&[6, 20])).unwrap();
	assert_eq!(drain(&mut sub, false), Vec::<u64>::new());
	assert_eq!(sub.resolved_range(0), None, "waits for the range beside it");
	write(&b, 20);
	assert_eq!(drain(&mut sub, false), [20]);
	assert_eq!(sub.resolved_range(0).map(|resolved| resolved.start), Some(6));
}

/// As [`a_backfill_places_a_time_start_its_serving_copy_raised`], for a range that ends
/// past the resume point: the backfill, capped under it, places only the start, and the
/// read ends at the range's own end.
#[test]
#[cfg(feature = "async")]
fn a_backfill_places_a_raised_start_under_an_end_past_the_resume_point() {
	let routes = Producer::new();
	let logical = logical(&routes);
	let a = received_copy();
	write(&a, 6);
	write(&a, 8);
	routes.serve(a.consume());
	let from = |time, end| {
		Subscription::default()
			.with_ranges([track::Range {
				start: crate::track::Start::Time(time),
				end,
				..Default::default()
			}])
			.with_max(HOUR)
	};
	let mut sub = logical
		.consume()
		.subscribe(from(8, None))
		.now_or_never()
		.unwrap()
		.unwrap();
	assert_eq!(drain(&mut sub, false), [8]);
	let b = track::Request::new(Arc::new(broadcast::Info::default()), "video");
	routes.serve(b.consume());
	assert_eq!(drain(&mut sub, false), Vec::<u64>::new());
	a.abort(Error::Stream(StreamError::Cancel)).unwrap();
	sub.update(from(7, Some(9))).unwrap();
	assert_eq!(drain(&mut sub, false), Vec::<u64>::new());

	let b = b.accept(crate::track::Info::timed());
	b.received();
	b.anchored();
	for key in [6, 8, 9] {
		write(&b, key);
	}
	b.skip_groups(7..8);
	let mut read = drain(&mut sub, false);
	read.sort_unstable();
	assert_eq!(read, [6, 9]);
	let resolved = sub.resolved_range(0).expect("placed");
	assert_eq!((resolved.start, resolved.end), (6, Some(10)));
	assert!(matches!(
		sub.poll_recv_group(&kio::Waiter::noop()),
		Poll::Ready(Ok(None))
	));
}

/// A replaced copy refusing to place a time start leaves the read to the serving copy
/// instead of failing it.
#[test]
fn a_replaced_copys_refusal_leaves_the_read_to_the_serving_copy() {
	let routes = Producer::new();
	let logical = logical(&routes);
	let a = received_copy();
	a.anchored();
	write(&a, 0);
	write(&a, 2);
	routes.serve(a.consume());
	let mut sub = logical
		.consume()
		.subscribe(from_times(&[0]))
		.now_or_never()
		.unwrap()
		.unwrap();
	assert_eq!(drain(&mut sub, false), [2, 0]);
	let b = received_copy();
	b.anchored();
	routes.serve(b.consume());
	assert_eq!(drain(&mut sub, false), Vec::<u64>::new());
	sub.update(from_times(&[0, 1])).unwrap();
	assert_eq!(drain(&mut sub, false), Vec::<u64>::new());
	a.refuse_time(1, Error::Stream(StreamError::NotFound));
	let res = sub
		.poll_recv_group(&kio::Waiter::noop())
		.map(|res| res.map(|group| group.map(|group| group.start)));
	assert!(res.is_pending(), "{res:?}");
	b.time_starts([(1, Some(1))]);
	write(&b, 1);
	assert_eq!(drain(&mut sub, false), [1]);
}

/// A failed copy's late group waits for the window to place while a range still waits on
/// the copy continuing the track, though a range already placed holds the group.
#[test]
#[cfg(feature = "async")]
fn a_failed_copys_group_a_placed_range_holds_waits_for_the_window() {
	let routes = Producer::new();
	let logical = logical(&routes);
	let a = received_copy();
	for key in [5, 6, 8] {
		write(&a, key);
	}
	routes.serve(a.consume());
	let mut sub = logical
		.consume()
		.subscribe(from_times(&[0]))
		.now_or_never()
		.unwrap()
		.unwrap();
	let mut read = drain(&mut sub, false);
	read.sort_unstable();
	assert_eq!(read, [5, 6, 8]);
	let b = track::Request::new(Arc::new(broadcast::Info::default()), "video");
	routes.serve(b.consume());
	assert_eq!(drain(&mut sub, false), Vec::<u64>::new());
	// Late on the old route, which then fails.
	write(&a, 7);
	a.abort(Error::Stream(StreamError::Cancel)).unwrap();
	// Time 0 places as it is; time 20 waits on the next copy.
	sub.update(from_times(&[0, 20])).unwrap();
	let held = drain(&mut sub, false);
	assert_eq!(held, Vec::<u64>::new(), "held until the window places");

	let b = b.accept(crate::track::Info::timed());
	b.received();
	write(&b, 20);
	let mut read = drain(&mut sub, false);
	read.sort_unstable();
	assert_eq!(read, [7, 20]);
}

/// As [`a_backfill_places_a_raised_start_under_an_end_past_the_resume_point`], with the
/// replacement behind an inner front: the backfill through it places the start as a plain
/// copy's would, so the read ends once the range is read.
#[test]
#[cfg(feature = "async")]
fn a_raised_start_behind_an_inner_front_places_through_it() {
	let routes = Producer::new();
	let front = logical(&routes);
	let a = received_copy();
	write(&a, 6);
	write(&a, 8);
	routes.serve(a.consume());
	let from = |time, end| {
		Subscription::default()
			.with_ranges([track::Range {
				start: crate::track::Start::Time(time),
				end,
				..Default::default()
			}])
			.with_max(HOUR)
	};
	let mut sub = front
		.consume()
		.subscribe(from(8, None))
		.now_or_never()
		.unwrap()
		.unwrap();
	assert_eq!(drain(&mut sub, false), [8]);
	let inner_routes = Producer::new();
	let inner = logical(&inner_routes);
	let b = track::Request::new(Arc::new(broadcast::Info::default()), "video");
	inner_routes.serve(b.consume());
	routes.serve(inner.consume());
	assert_eq!(drain(&mut sub, false), Vec::<u64>::new());
	a.abort(Error::Stream(StreamError::Cancel)).unwrap();
	sub.update(from(7, Some(7))).unwrap();
	assert_eq!(drain(&mut sub, false), Vec::<u64>::new());

	let b = b.accept(crate::track::Info::timed());
	b.received();
	b.anchored();
	let mut read = Vec::new();
	for key in [6, 7, 8, 9] {
		write(&b, key);
		read.extend(drain(&mut sub, false));
	}
	assert_eq!(read, [7]);
	let resolved = sub.resolved_range(0).expect("placed");
	assert_eq!((resolved.start, resolved.end), (7, Some(8)));
	assert!(matches!(
		sub.poll_recv_group(&kio::Waiter::noop()),
		Poll::Ready(Ok(None))
	));
}

/// A backfill through an inner front waits on a copy that front replaced, not only on its
/// serving copy: the replaced copy still lands a late group under its cap that the serving
/// copy, whose feed starts past it, never will.
#[test]
#[cfg(feature = "async")]
fn a_backfill_through_an_inner_front_waits_on_a_copy_it_replaced() {
	let routes = Producer::new();
	let front = logical(&routes);
	let a = received_copy();
	write(&a, 6);
	write(&a, 8);
	routes.serve(a.consume());
	let mut sub = subscribe(&front, HOUR);
	assert_eq!(drain(&mut sub, false), [8, 6]);
	let inner_routes = Producer::new();
	let inner = logical(&inner_routes);
	let b = received_copy();
	write(&b, 6);
	write(&b, 8);
	inner_routes.serve(b.consume());
	routes.serve(inner.consume());
	assert_eq!(drain(&mut sub, false), Vec::<u64>::new());
	// The late group 7 is asked of the inner front.
	a.abort(Error::Stream(StreamError::Cancel)).unwrap();
	assert_eq!(drain(&mut sub, false), Vec::<u64>::new());

	// The inner front moves on to a copy whose feed starts past the gap.
	let mut c = received_copy();
	c.start_at(9).unwrap();
	write(&c, 9);
	inner_routes.serve(c.consume());
	assert_eq!(drain(&mut sub, false), [9]);

	write(&b, 7);
	assert_eq!(drain(&mut sub, false), [7]);
}

/// A reader whose time start no copy placed at a group yet keeps a replaced copy that may
/// still land the group holding that time, as a plain cursor on the logical track reads
/// it. The copy replacing it starts past the time: an anchored one leaves the start
/// waiting, and another reaches back past every group it holds.
#[test]
#[cfg(feature = "async")]
fn an_unplaced_time_start_waits_on_a_replaced_copy() {
	for anchored in [true, false] {
		let routes = Producer::new();
		let front = logical(&routes);
		let b = received_copy();
		b.anchored();
		routes.serve(b.consume());
		let mut sub = front
			.consume()
			.subscribe(Subscription::default().with_ranges([track::Range {
				start: crate::track::Start::Time(7),
				end: Some(7),
				..Default::default()
			}]))
			.now_or_never()
			.unwrap()
			.unwrap();
		write(&b, 8);
		assert_eq!(drain(&mut sub, false), Vec::<u64>::new());

		let mut c = received_copy();
		if anchored {
			c.anchored();
		}
		c.start_at(9).unwrap();
		write(&c, 9);
		routes.serve(c.consume());
		assert_eq!(drain(&mut sub, false), Vec::<u64>::new());

		let mut read = Vec::new();
		for key in [6, 7] {
			write(&b, key);
			read.extend(drain(&mut sub, false));
		}
		assert_eq!(read, [7], "anchored={anchored}");
		if anchored {
			let resolved = sub.resolved_range(0).expect("placed");
			assert_eq!((resolved.start, resolved.end), (7, Some(8)));
		}
		assert!(
			matches!(sub.poll_recv_group(&kio::Waiter::noop()), Poll::Ready(Ok(None))),
			"anchored={anchored}"
		);
	}
}

/// As [`an_unplaced_time_start_waits_on_a_replaced_copy`], with no group at the time: the
/// replaced copy declares it skipped, so the group holding the time starts below it, and
/// the reader waits for that group, as a plain cursor does. Once read, the skipped group is
/// waited for on no copy, whether or not the serving copy's START lies past it.
#[test]
#[cfg(feature = "async")]
fn an_unplaced_time_start_waits_below_its_time_on_a_replaced_copy() {
	for started in [true, false] {
		let routes = Producer::new();
		let front = logical(&routes);
		let b = received_copy();
		b.anchored();
		routes.serve(b.consume());
		let mut sub = front
			.consume()
			.subscribe(Subscription::default().with_ranges([track::Range {
				start: crate::track::Start::Time(7),
				end: Some(7),
				..Default::default()
			}]))
			.now_or_never()
			.unwrap()
			.unwrap();
		write(&b, 8);
		let mut c = received_copy();
		c.anchored();
		if started {
			c.start_at(9).unwrap();
		}
		write(&c, 9);
		routes.serve(c.consume());
		b.skip_groups(7..8);
		assert_eq!(drain(&mut sub, false), Vec::<u64>::new());

		write(&b, 6);
		assert_eq!(drain(&mut sub, false), [6]);
		let resolved = sub.resolved_range(0).expect("placed");
		assert_eq!((resolved.start, resolved.end), (6, Some(8)));
		assert!(
			matches!(sub.poll_recv_group(&kio::Waiter::noop()), Poll::Ready(Ok(None))),
			"started={started}"
		);
	}
}

/// As [`an_unplaced_time_start_waits_on_a_replaced_copy`], for an outer front's backfill
/// through an inner front: the inner front's reader is the one whose time start is
/// unplaced when it replaces its copy.
#[test]
#[cfg(feature = "async")]
fn a_backfill_through_an_inner_front_waits_on_a_copy_replaced_before_placing() {
	let routes = Producer::new();
	let front = logical(&routes);
	let a = received_copy();
	write(&a, 6);
	write(&a, 8);
	routes.serve(a.consume());
	let from = |time, end| {
		Subscription::default().with_ranges([track::Range {
			start: crate::track::Start::Time(time),
			end,
			..Default::default()
		}])
	};
	let mut sub = front
		.consume()
		.subscribe(from(8, None))
		.now_or_never()
		.unwrap()
		.unwrap();
	assert_eq!(drain(&mut sub, false), [8]);
	let inner_routes = Producer::new();
	let inner = logical(&inner_routes);
	let b = received_copy();
	b.anchored();
	inner_routes.serve(b.consume());
	routes.serve(inner.consume());
	assert_eq!(drain(&mut sub, false), Vec::<u64>::new());
	a.abort(Error::Stream(StreamError::Cancel)).unwrap();
	sub.update(from(7, Some(7))).unwrap();
	write(&b, 8);
	assert_eq!(drain(&mut sub, false), Vec::<u64>::new());

	// The inner front moves on to a copy whose feed starts past the time.
	let mut c = received_copy();
	c.anchored();
	c.start_at(9).unwrap();
	write(&c, 9);
	inner_routes.serve(c.consume());
	assert_eq!(drain(&mut sub, false), Vec::<u64>::new());

	let mut read = Vec::new();
	for key in [6, 7] {
		write(&b, key);
		read.extend(drain(&mut sub, false));
	}
	assert_eq!(read, [7]);
	let resolved = sub.resolved_range(0).expect("placed");
	assert_eq!((resolved.start, resolved.end), (7, Some(8)));
	assert!(matches!(
		sub.poll_recv_group(&kio::Waiter::noop()),
		Poll::Ready(Ok(None))
	));
}

/// A backfill's group that a range already placed holds goes out though another range
/// still waits on its anchors.
#[test]
#[cfg(feature = "async")]
fn a_backfill_group_a_placed_range_holds_goes_out_beside_a_waiting_range() {
	let routes = Producer::new();
	let front = logical(&routes);
	let a = received_copy();
	write(&a, 6);
	write(&a, 8);
	routes.serve(a.consume());
	let subscription = |ranges: &[track::Range]| {
		Subscription::default()
			.with_ranges(ranges.iter().copied())
			.with_max(HOUR)
	};
	let from = |time| track::Range {
		start: crate::track::Start::Time(time),
		end: None,
		..Default::default()
	};
	let mut sub = front
		.consume()
		.subscribe(subscription(&[from(8)]))
		.now_or_never()
		.unwrap()
		.unwrap();
	assert_eq!(drain(&mut sub, false), [8]);
	let b = track::Request::new(Arc::new(broadcast::Info::default()), "video");
	routes.serve(b.consume());
	assert_eq!(drain(&mut sub, false), Vec::<u64>::new());
	a.abort(Error::Stream(StreamError::Cancel)).unwrap();
	sub.update(subscription(&[from(7)])).unwrap();
	assert_eq!(drain(&mut sub, false), Vec::<u64>::new());
	let b = b.accept(crate::track::Info::timed());
	b.received();
	b.anchored();
	write(&b, 7);
	// A range whose start waits on a group still to land leaves the window pending.
	let waiting = track::Range {
		start: crate::track::Start::Time(9),
		end: None,
		..Default::default()
	};
	sub.update(subscription(&[from(7), waiting])).unwrap();
	assert_eq!(drain(&mut sub, false), [7]);
}

#[test]
fn a_replaced_copy_at_the_last_key_has_no_overflow_cap() {
	for (last, end) in [(Some(u64::MAX), None), (None, Some(0))] {
		let routes = Producer::new();
		let a = copy();
		routes.serve(a.consume());
		let sub = routes.consume().subscribe(Subscription::default().into(), None);
		let mut reader = sub.reader.lock().unwrap();
		let old = &mut reader.copies[0];
		old.until = Some(last);
		assert_eq!(old.wire_all(&Mirrored::of(&Subscription::default())).end(), end);
		// A reader's narrower bound survives an unbounded replacement cap.
		let requested = Mirrored::of(&Subscription::default().with_end(7));
		assert_eq!(old.wire_all(&requested).end(), Some(end.unwrap_or(7)));
	}
}

/// An untimed track has no media time to convict a group no route continues, so only
/// the wall clock gives it up. Nothing is written after the replacement's successor
/// arrives, so only the deadline wake can release the reader: against a cold route, and
/// against one whose copy already caches groups past the held one, so a cursor that
/// skips ahead cannot hide the stall.
#[kio::test]
#[cfg(feature = "async")]
async fn an_untimed_group_no_route_continues_is_given_up_by_wall_clock() {
	// No publisher max age, so only the subscription's budget gives the group up.
	let info = || crate::track::Info::default().with_max_age(None);
	let untimed = || track::Producer::new(Arc::new(broadcast::Info::default()), "video", info());
	for warm in [false, true] {
		let routes = Producer::new();
		let logical =
			track::RouteRequest::new(Arc::new(broadcast::Info::default()), "video", routes.consume()).accept(info());
		let a = untimed();
		routes.serve(a.consume());
		let mut sub = subscribe(&logical, Duration::from_secs(1));
		let mut open = a.create_empty(group::Info { start: 0 }).unwrap();
		open.write_frame(Frame::new(crate::Timestamp::unscaled(open.start), b"a".as_ref()))
			.unwrap();
		let mut reading = recv(&mut sub);
		assert_eq!(read(&mut reading), Some(b"a".to_vec()));

		let b = untimed();
		let pool = b.broadcast().pool.clone();
		// A driver collects the replacement's pool, so its wall deadlines fire.
		pool.step(Duration::ZERO);
		let write = |key| {
			let mut group = b.create_empty(group::Info { start: key }).unwrap();
			group
				.write_frame(Frame::new(crate::Timestamp::unscaled(group.start), b"b".as_ref()))
				.unwrap();
			group.finish().unwrap();
		};
		if warm {
			(1..=3).for_each(write);
		}
		routes.serve(b.consume());
		if !warm {
			write(1);
		}

		let wake = Arc::new(Wake::default());
		let waiter = kio::Waiter::new(wake.clone().into());
		assert!(
			reading.poll_read_frame(&waiter).is_pending(),
			"warm {warm}: not stale yet"
		);
		wake.0.store(false, std::sync::atomic::Ordering::Relaxed);
		assert!(
			reading.poll_read_frame(&waiter).is_pending(),
			"warm {warm}: not stale yet"
		);

		pool.step(Duration::from_secs(1));
		assert!(
			wake.0.load(std::sync::atomic::Ordering::Relaxed),
			"warm {warm}: the deadline never woke the reader"
		);
		let result = reading.poll_read_frame(&waiter);
		assert!(
			matches!(result, Poll::Ready(Err(Error::Stream(StreamError::Old)))),
			"warm {warm}: {result:?}"
		);
	}
}

/// The demand on a new copy keeps each reader's live join where its copy resolved it,
/// raised to the boundary a switch splits at. Ranges the reader changed since its
/// copies last heard resolve against the newest
/// answered copy's cache now, and an unanswered copy's resolution is for the ranges it
/// was asked for alone.
#[test]
fn the_fronts_subscription_keeps_where_a_live_join_resolved() {
	let routes = Producer::new();
	let a = copy();
	for sequence in 0..=10 {
		write(&a, sequence);
	}
	routes.serve(a.consume());
	// A live join, a range of its own for each end.
	let join = track::Start::live(None);
	let ranges = |past: u64| {
		Subscription::default().with_ranges([track::Range {
			start: join,
			end: Some(1_000_000 + past),
			..Default::default()
		}])
	};
	let preferences = track::Preferences::from(ranges(0));
	let mut sub = routes.consume().subscribe(preferences.clone(), None);
	let mut record = Record::default();
	let Poll::Ready(Ok(Some(candidate))) = sub.poll_peek_group(
		&mut track::Scan::next(false),
		false,
		&mut record,
		None,
		&kio::Waiter::noop(),
	) else {
		panic!("a group to reserve")
	};
	assert_eq!(sub.take(candidate).unwrap().start, 10);
	for sequence in 11..=20 {
		write(&a, sequence);
	}
	let start = || {
		let asked = routes.subscription(Subscription::default(), 1);
		(asked.ranges[0].start, asked.placed.get(&0).copied())
	};
	// Resolved at 0, raised to 20, the largest group held, which the copy drains to.
	assert_eq!(start(), (join, Some(20)));

	// Changed, but not yet mirrored into the copies.
	preferences.update(ranges(1)).unwrap();
	assert_eq!(start(), (join, Some(20)));

	sub.mirror().sync();
	let (b, _requests) = pending_copy();
	routes.serve(b.consume());
	assert_eq!(start(), (join, Some(20)));
	preferences.update(ranges(2)).unwrap();
	assert_eq!(start(), (join, None), "left for the copy to place");
}

/// A serving copy whose route failed places none of the ranges the reader changed since its
/// copies last heard: it placed them as if nothing followed its last group, and the copy
/// continuing the track places them instead.
#[test]
fn the_fronts_subscription_leaves_changed_ranges_past_a_failed_copy() {
	let routes = Producer::new();
	let a = copy();
	for sequence in 0..=10 {
		write(&a, sequence);
	}
	routes.serve(a.consume());
	let ranges = |past: u64| {
		Subscription::default()
			.with_ranges([track::Range {
				start: track::Start::LATEST,
				end: Some(1_000_000 + past),
				..Default::default()
			}])
			.ordered(track::Order::Ascending)
	};
	let preferences = track::Preferences::from(ranges(0));
	let mut sub = routes.consume().subscribe(preferences.clone(), None);
	let mut record = Record::default();
	let Poll::Ready(Ok(Some(candidate))) = sub.poll_peek_group(
		&mut track::Scan::next(false),
		false,
		&mut record,
		None,
		&kio::Waiter::noop(),
	) else {
		panic!("a group to reserve")
	};
	assert_eq!(sub.take(candidate).unwrap().start, 10);
	let start = || {
		let asked = routes.subscription(Subscription::default(), 1);
		(asked.ranges[0].start, asked.placed.get(&0).copied())
	};
	assert_eq!(start(), (track::Start::LATEST, Some(10)));

	a.abort(Error::Stream(StreamError::Session(SessionError::Cancel)))
		.unwrap();
	// Changed, but not yet mirrored into the copies.
	preferences.update(ranges(1)).unwrap();
	assert_eq!(start(), (track::Start::LATEST, None), "left for the next copy to place");
}

/// The demand on a new copy starts a time range at the group the serving copy resolves it
/// to, raised to the boundary: a range the reader added since its copies last heard
/// resolves against that copy's cache now, and one an answered copy holds nothing for is
/// left for the new copy to place, whatever the copies it replaced placed it at.
#[test]
fn the_fronts_subscription_starts_a_time_range_where_the_serving_copy_resolves_it() {
	let past = track::Range {
		start: track::Start::Time(100),
		end: None,
		..Default::default()
	};
	let first = track::Range {
		start: track::Start::Time(0),
		end: Some(0),
		..Default::default()
	};
	for switched in [false, true] {
		let routes = Producer::new();
		let a = copy();
		for sequence in [0, 4, 8] {
			write(&a, sequence);
		}
		routes.serve(a.consume());
		let ranges = match switched {
			false => vec![first],
			true => vec![first, past],
		};
		let preferences = track::Preferences::from(
			Subscription::default()
				.with_ranges(ranges)
				.ordered(track::Order::Ascending),
		);
		let mut sub = routes.consume().subscribe(preferences.clone(), None);
		let mut record = Record::default();
		let Poll::Ready(Ok(Some(candidate))) = sub.poll_peek_group(
			&mut track::Scan::next(false),
			false,
			&mut record,
			None,
			&kio::Waiter::noop(),
		) else {
			panic!("a group to reserve")
		};
		assert_eq!(sub.take(candidate).unwrap().start, 0);
		let start = || {
			routes
				.subscription(Subscription::default(), 1)
				.ranges
				.last()
				.unwrap()
				.start
		};
		assert_eq!(start(), track::Start::Time(8), "raised to the boundary");
		let b = copy();
		match switched {
			// Not yet mirrored into the copies: group 8 holds time 100.
			false => preferences
				.update(
					Subscription::default()
						.with_ranges([first, past])
						.ordered(track::Order::Ascending),
				)
				.unwrap(),
			// The new copy answered, holding nothing yet.
			true => {
				routes.serve(b.consume());
				assert!(matches!(
					sub.poll_peek_group(
						&mut track::Scan::next(false),
						false,
						&mut record,
						None,
						&kio::Waiter::noop()
					),
					Poll::Ready(Ok(Some(_)))
				));
			}
		}
		let expected = match switched {
			false => track::Start::Time(8),
			true => track::Start::Time(100),
		};
		assert_eq!(start(), expected, "switched={switched}");
	}
}

/// A live join the reader placed stays where it was placed after more edits than the
/// change log holds, whether they leave the other ranges as they were or not, rather than
/// moving to the copy's latest group now.
#[test]
fn a_placed_live_join_keeps_its_place_once_the_change_log_overflows() {
	// Holds no group this test writes, so it changes only the ranges.
	let later = track::Range {
		start: track::Start::Time(500),
		end: Some(600),
		..Default::default()
	};
	for left in [None, Some(later)] {
		let routes = Producer::new();
		let a = copy();
		for sequence in 0..=10 {
			write(&a, sequence);
		}
		routes.serve(a.consume());
		let join = track::Range {
			start: track::Start::LATEST,
			end: Some(1_000_000),
			..Default::default()
		};
		let preferences = track::Preferences::from(
			Subscription::default()
				.with_ranges([join])
				.ordered(track::Order::Ascending),
		);
		let mut sub = routes.consume().subscribe(preferences.clone(), None);
		let mut record = Record::default();
		let mut next = |sub: &mut Subscriber| {
			let Poll::Ready(Ok(Some(candidate))) = sub.poll_peek_group(
				&mut track::Scan::next(false),
				false,
				&mut record,
				None,
				&kio::Waiter::noop(),
			) else {
				panic!("a group to reserve")
			};
			sub.take(candidate).unwrap().start
		};
		assert_eq!((next(&mut sub), sub.floor()), (10, Some(10)));
		for sequence in 11..=20 {
			write(&a, sequence);
		}
		// Add and retire another range until the log no longer reaches the reader's revision.
		for _ in 0..40 {
			let add = track::Edit {
				add: vec![(1, track::Range::ALL.with_order(track::Order::Ascending))],
				..Default::default()
			};
			preferences.edit(add).unwrap();
			let retire = track::Edit {
				retire: vec![1],
				..Default::default()
			};
			preferences.edit(retire).unwrap();
		}
		if let Some(range) = left {
			let add = track::Edit {
				add: vec![(2, range.with_order(track::Order::Ascending))],
				..Default::default()
			};
			preferences.edit(add).unwrap();
		}
		assert_eq!((next(&mut sub), sub.floor()), (11, Some(10)), "{left:?}");
	}
}

/// A front's reader retires the gaps its ranges left behind once they move, as a plain
/// reader does: past one per run the ranges hold, lowest first.
#[test]
fn a_front_reader_retires_the_gaps_its_ranges_left() {
	let routes = Producer::new();
	let logical = logical(&routes);
	let a = copy();
	routes.serve(a.consume());
	let mut sub = history(&logical);
	for key in (0..=50).step_by(10) {
		write(&a, key);
	}
	assert_eq!(drain(&mut sub, false), [50, 40, 30, 20, 10, 0]);
	assert_eq!(sub.delivered_runs(), 6, "every gap is still owed");
	sub.update(Subscription::default().with_range(50..=50)).unwrap();
	assert_eq!(sub.delivered_runs(), 2, "0 through 40, then 50");
}

/// A front's reader knows the live edge only once its serving copy does, and places ranges
/// as its publisher would only while that copy does.
#[test]
fn a_front_reader_answers_for_its_serving_copy() {
	let noop = kio::Waiter::noop();
	let routes = Producer::new();
	let logical = logical(&routes);
	let mut sub = history(&logical);
	assert!(!sub.knows_edge(&noop), "no copy serves");
	assert!(!sub.places_as_upstream(&noop), "no copy serves");

	let a = received_copy();
	a.await_edge();
	routes.serve(a.consume());
	assert!(!sub.knows_edge(&noop), "the copy's upstream has not said");
	assert!(!sub.places_as_upstream(&noop), "the copy places ranges itself");
	a.answer_edge();
	assert!(sub.knows_edge(&noop));

	let b = received_copy();
	b.anchored();
	routes.serve(b.consume());
	assert!(sub.places_as_upstream(&noop));
}

/// A front's reader hears the answer of the route serving it: none while a failed route may be
/// replaced, then the replacement's.
#[test]
fn a_front_reader_hears_each_routes_answer() {
	let noop = kio::Waiter::noop();
	let routes = Producer::new();
	let logical = logical(&routes);
	let mut sub = history(&logical);
	assert!(sub.poll_answered(&noop).is_pending(), "no copy serves");

	let a = received_copy();
	a.await_edge();
	routes.serve(a.consume());
	assert!(sub.poll_answered(&noop).is_pending(), "the route has not answered");
	a.answer_edge();
	assert!(matches!(sub.poll_answered(&noop), Poll::Ready(Ok(None))));

	a.abort(Error::Transport("lost".into())).unwrap();
	assert!(sub.poll_answered(&noop).is_pending(), "another route may take over");
	let b = received_copy();
	b.await_edge();
	routes.serve(b.consume());
	assert!(sub.poll_answered(&noop).is_pending(), "the new route has not answered");
	b.report_largest(Position::group(3), false);
	b.answer_edge();
	assert!(matches!(
		sub.poll_answered(&noop),
		Poll::Ready(Ok(Some(Position { group: 3, frame: 0 })))
	));
}

/// A placed live join with no `max` is asked as the join it is, placed where it was, never
/// as a time start; one the copy's end leaves empty keeps none.
#[test]
fn a_placed_join_without_a_max_keeps_its_placed_time() {
	let join = track::Range::from(track::Start::Live { min: None, max: None });
	let (range, keep) = asked(&join, Some(5), None, None, None);
	assert_eq!(range.start, join.start);
	assert_eq!(keep, Some(5));
	let (range, keep) = asked(&join, Some(5), None, Some(3), None);
	assert!(range.is_empty());
	assert_eq!(keep, None);
}

/// Every live reader counts toward the demand on a new copy however many readers came
/// and went, and the readers list tracks the live count rather than every reader there
/// ever was.
#[test]
fn the_readers_list_tracks_the_live_readers() {
	let routes = Producer::new();
	let front = logical(&routes);
	let a = copy();
	routes.serve(a.consume());
	let mut live: Vec<_> = (0..5).map(|_| history(&front)).collect();
	write(&a, 5);
	for sub in &mut live {
		assert_eq!(recv(sub).start, 5);
	}
	let demand = front.weak().subscription().unwrap().0;
	assert_eq!(routes.subscription(demand.clone(), 5).start(), Some(5));
	for _ in 0..64 {
		drop(history(&front));
	}
	assert_eq!(routes.subscription(demand, 5).start(), Some(5));
	// Swept each time it fills, so it grows by doubling over the most readers alive at
	// once: here 6.
	let len = routes.readers.lock().unwrap().len();
	assert!(len <= 4 * 6, "{len} entries for 5 live readers");
}

#[test]
fn the_fronts_subscription_resumes_from_each_readers_floor() {
	let routes = Producer::new();
	let front = logical(&routes);
	let a = copy();
	routes.serve(a.consume());
	let mut first = history(&front);
	let mut second = history(&front);
	write(&a, 5);
	assert_eq!(recv(&mut first).start, 5);
	let demand = front.weak().subscription().unwrap().0;
	// One reader has not read anything yet, so it still needs the oldest range.
	assert_eq!(routes.subscription(demand.clone(), 2).start(), None);
	assert_eq!(recv(&mut second).start, 5);
	assert_eq!(routes.subscription(demand.clone(), 2).start(), Some(5));
	// A third subscription not yet polled has no reader, so it still needs the oldest range.
	assert_eq!(routes.subscription(demand.clone(), 3).start(), None);
	write(&a, 10);
	assert_eq!(recv(&mut first).start, 10);
	// From the boundary, the largest group held: what the second reader lacks below it is
	// the capped copy's to drain, or asked of the new route once a switch finds it missing.
	assert_eq!(routes.subscription(demand.clone(), 2).start(), Some(10));
	let pending = history(&front);
	assert_eq!(
		routes.subscription(front.weak().subscription().unwrap().0, 3).start(),
		None
	);
	drop(pending);
	drop(second);
	assert_eq!(routes.subscription(demand, 1).start(), Some(10));
}

#[derive(Default)]
struct Wake(std::sync::atomic::AtomicBool);

impl std::task::Wake for Wake {
	fn wake(self: Arc<Self>) {
		self.0.store(true, std::sync::atomic::Ordering::Relaxed);
	}
}

#[test]
#[cfg(feature = "async")]
fn a_parked_group_wakes_when_the_route_changes() {
	let routes = Producer::new();
	let logical = logical(&routes);
	let a = copy();
	routes.serve(a.consume());
	let mut sub = subscribe(&logical, Duration::from_secs(10));
	let _open = a.create_empty(group::Info { start: 0 }).unwrap();
	let mut reading = recv(&mut sub);
	let wake = Arc::new(Wake::default());
	let waiter = kio::Waiter::new(wake.clone().into());
	let first = reading.poll_read_frame(&waiter);
	assert!(first.is_pending(), "{first:?}");
	let b = copy();
	routes.serve(b.consume());
	assert!(wake.0.load(std::sync::atomic::Ordering::Relaxed));
}

#[test]
#[cfg(feature = "async")]
fn a_repeated_parked_group_read_does_not_settle_the_route_again() {
	let routes = Producer::new();
	let logical = logical(&routes);
	let a = copy();
	routes.serve(a.consume());
	write(&a, 10);
	write(&a, 11);
	let mut sub = history(&logical);
	assert_eq!(drain(&mut sub, false), [11, 10]);
	let b = track::Request::new(Arc::new(broadcast::Info::default()), "video");
	routes.serve(b.consume());
	a.abort(Error::Stream(StreamError::Cancel)).unwrap();
	let mut b = b.accept(crate::track::Info::timed());
	b.received();
	b.anchored();
	b.start_at(11).unwrap();
	sub.edit(track::Edit {
		placed: Default::default(),
		retire: Vec::new(),
		add: vec![(
			1,
			track::Range {
				start: crate::track::Start::Time(5),
				end: Some(9),
				..Default::default()
			},
		)],
		feed: false,
	})
	.unwrap();
	let noop = kio::Waiter::noop();
	assert!(sub.poll_recv_group(&noop).is_pending());
	let wake = Arc::new(Wake::default());
	let waiter = kio::Waiter::new(wake.clone().into());
	while b.poll_subscription_changed(&waiter).is_ready() {}
	wake.0.store(false, std::sync::atomic::Ordering::Relaxed);
	assert!(sub.poll_recv_group(&noop).is_pending());
	assert!(!wake.0.load(std::sync::atomic::Ordering::Relaxed));
}

/// A reader holding group 2, which its quiet route never finishes, after the front
/// switched to `copy`, a replacement that starts past it.
#[cfg(feature = "async")]
struct Held {
	group: group::Consumer,
	copy: track::Producer,
	/// The replacement's groups, by key.
	groups: std::collections::BTreeMap<u64, group::Producer>,
	wake: Arc<Wake>,
	waiter: kio::Waiter,
	_route: (
		Producer,
		track::RouteProducer,
		track::Producer,
		group::Producer,
		track::Subscriber,
	),
}

#[cfg(feature = "async")]
impl Held {
	/// `groups` are the replacement's `(key, first timestamp)`, written before the
	/// switch is noticed, so its subscription has passed the held group.
	#[cfg(feature = "async")]
	fn new(groups: &[(u64, Option<u64>)]) -> Self {
		let routes = Producer::new();
		let logical = logical(&routes);
		let a = copy();
		routes.serve(a.consume());
		let mut sub = subscribe(&logical, Duration::from_millis(100));
		for (key, ms) in [(0, 0), (1, 1000)] {
			let mut group = a.create_empty(group::Info { start: key }).unwrap();
			group.write_frame(Frame::new(ts(ms), b"x".as_ref())).unwrap();
			group.finish().unwrap();
			assert_eq!(recv(&mut sub).start, key);
		}
		let mut open = a.create_empty(group::Info { start: 2 }).unwrap();
		open.write_frame(Frame::new(ts(2000), b"held".as_ref())).unwrap();
		let mut group = recv(&mut sub);
		assert_eq!(read(&mut group), Some(b"held".to_vec()));

		let b = track::Producer::new(
			Arc::new(broadcast::Info::default()),
			"video",
			crate::track::Info::timed(),
		);
		b.received();
		routes.serve(b.consume());
		let groups = groups
			.iter()
			.map(|&(key, ms)| {
				let mut group = b.create_empty(group::Info { start: key }).unwrap();
				if let Some(ms) = ms {
					group.write_frame(Frame::new(ts(ms), b"b".as_ref())).unwrap();
				}
				(key, group)
			})
			.collect();

		let wake = Arc::new(Wake::default());
		let waiter = kio::Waiter::new(wake.clone().into());
		let mut held = Self {
			group,
			copy: b,
			groups,
			wake,
			waiter,
			_route: (routes, logical, a, open, sub),
		};
		assert!(!held.is_old(), "not stale yet");
		held
	}

	/// Poll the held group, forgetting earlier wakes so only a later one shows.
	fn is_old(&mut self) -> bool {
		self.wake.0.store(false, std::sync::atomic::Ordering::Relaxed);
		match self.group.poll_read_frame(&self.waiter) {
			Poll::Ready(Err(Error::Stream(StreamError::Old))) => true,
			Poll::Pending => false,
			other => panic!("unexpected read: {other:?}"),
		}
	}

	/// Re-poll after the first change to the replacement, forgetting any wake it caused, so
	/// from here on only the expiry index can wake the group.
	fn settle(&mut self) {
		assert!(!self.is_old());
	}

	fn woken(&self) -> bool {
		self.wake.0.load(std::sync::atomic::Ordering::Relaxed)
	}

	fn group(&self, key: u64) -> group::Producer {
		self.copy.create_empty(group::Info { start: key }).unwrap()
	}
}

#[test]
#[cfg(feature = "async")]
fn a_group_no_route_continues_wakes_when_its_successor_is_stamped() {
	let mut held = Held::new(&[(3, None), (4, Some(4000))]);
	// Group 2 ends where group 3 begins, so this is when it is known to be 1s behind.
	held.groups
		.get_mut(&3)
		.unwrap()
		.write_frame(Frame::new(ts(3000), b"successor".as_ref()))
		.unwrap();
	assert!(held.woken(), "the successor's first timestamp wakes the held group");
	assert!(held.is_old());
}

#[test]
#[cfg(feature = "async")]
fn a_group_no_route_continues_wakes_when_the_edge_passes_it() {
	let mut held = Held::new(&[(3, Some(3000))]);
	let mut newer = held.group(4);
	held.settle();
	newer.write_frame(Frame::new(ts(3050), b"b".as_ref())).unwrap();
	assert!(!held.woken(), "the edge is still within the budget");
	newer.write_frame(Frame::new(ts(3100), b"b".as_ref())).unwrap();
	assert!(held.woken(), "the edge crossing the budget wakes the held group");
	assert!(held.is_old());
}

/// The held group sits below everything the replacement holds, so a landing at the
/// top must not forget it before an older group lands as its new successor.
#[test]
#[cfg(feature = "async")]
fn a_group_no_route_continues_wakes_when_an_older_successor_lands() {
	let mut held = Held::new(&[(4, Some(4000))]);
	let mut edge = held.group(5);
	edge.write_frame(Frame::new(ts(4050), b"b".as_ref())).unwrap();
	held.settle();
	let _newer = held.group(6);
	assert!(!held.woken(), "a landing above the successor changes nothing");

	let mut successor = held.group(3);
	assert!(held.woken(), "a group landing below the successor wakes the held group");
	assert!(!held.is_old(), "its successor has no timestamp yet");
	successor.write_frame(Frame::new(ts(3000), b"b".as_ref())).unwrap();
	assert!(held.woken());
	assert!(held.is_old());
}

/// The replacement passed the held group, so it looked lost, but its subscription
/// can still deliver it out of order: that landing is the continuation.
#[test]
#[cfg(feature = "async")]
fn a_group_no_route_continues_wakes_when_it_lands_late() {
	let mut held = Held::new(&[(3, Some(3000))]);
	let _newer = held.group(4);
	held.settle();
	let _late = held.group(2);
	assert!(held.woken(), "the held group's own landing wakes it");
}

/// A nested fetch starts on the copy the inner front ended on, but the frame
/// header comes from its new route. Only the latter can age the stalled payload.
#[test]
#[cfg(feature = "async")]
fn a_recovered_frame_ages_on_the_copy_that_delivered_its_header() {
	let outer_routes = Producer::new();
	let outer = logical(&outer_routes);
	let inner_routes = Producer::new();
	let inner = logical(&inner_routes);
	let first = copy();
	inner_routes.serve(first.consume());
	outer_routes.serve(inner.consume());
	let mut sub = subscribe(&outer, Duration::ZERO);
	let info = crate::frame::Info {
		size: 4,
		timestamp: ts(0),
	};
	let original = first.create_empty(group::Info { start: 0 }).unwrap();
	let mut frame = original.create_frame(info).unwrap();
	frame.write(b"ab".as_ref()).unwrap();
	let mut group = recv(&mut sub);
	let mut chunks = group.next_frame().now_or_never().unwrap().unwrap().unwrap();
	assert_eq!(
		&chunks.read_chunk().now_or_never().unwrap().unwrap().unwrap()[..],
		b"ab"
	);

	let last = copy();
	let _empty = last.create_empty(group::Info { start: 0 }).unwrap();
	inner_routes.serve(last.consume());
	write(&last, 1);
	let _last = last.finish().unwrap();
	inner_routes.end(Ok(()));
	let current = copy();
	let replacement = current.create_empty(group::Info { start: 0 }).unwrap();
	let mut rest = replacement.create_frame(info).unwrap();
	rest.write(b"abc".as_ref()).unwrap();
	inner_routes.serve(current.consume());
	frame.abort_with(Error::Stream(StreamError::Evicted));
	assert_eq!(&chunks.read_chunk().now_or_never().unwrap().unwrap().unwrap()[..], b"c");
	assert!(chunks.read_chunk().now_or_never().is_none());
	write(&current, 1);
	assert!(matches!(
		chunks.read_chunk().now_or_never(),
		Some(Err(Error::Stream(StreamError::Old)))
	));
}

#[test]
#[cfg(feature = "async")]
fn a_half_read_frame_waits_for_the_replacement_header() {
	for arrives in [true, false] {
		let routes = Producer::new();
		let logical = logical(&routes);
		let a = copy();
		routes.serve(a.consume());
		let mut sub = subscribe(&logical, Duration::from_secs(10));
		let open = a.create_empty(group::Info { start: 0 }).unwrap();
		let mut frame = open
			.create_frame(crate::frame::Info {
				size: 4,
				timestamp: ts(0),
			})
			.unwrap();
		frame.write(b"ab".as_ref()).unwrap();
		let mut reading = recv(&mut sub);
		let mut chunks = reading.next_frame().now_or_never().unwrap().unwrap().unwrap();
		assert_eq!(
			&chunks.read_chunk().now_or_never().unwrap().unwrap().unwrap()[..],
			b"ab"
		);

		let b = copy();
		let mut replacement = b.create_empty(group::Info { start: 0 }).unwrap();
		routes.serve(b.consume());
		assert!(chunks.read_chunk().now_or_never().is_none());
		if !arrives {
			for key in 1..=4 {
				let mut group = b.create_empty(group::Info { start: key }).unwrap();
				group
					.write_frame(Frame::new(ts(key * 10_000), b"new".as_ref()))
					.unwrap();
				group.finish().unwrap();
			}
			assert!(matches!(
				chunks.read_chunk().now_or_never(),
				Some(Err(Error::Stream(StreamError::Old)))
			));
			continue;
		}
		replacement.write_frame(Frame::new(ts(0), b"abcd".as_ref())).unwrap();
		assert_eq!(
			&chunks
				.read_chunk()
				.now_or_never()
				.expect("replacement header arrived")
				.unwrap()
				.unwrap()[..],
			b"cd"
		);
	}
}

/// A replaced copy that fails while it still owes a group hands it to the serving route in
/// the same poll, and the poll returns, whether or not that route failed too: a backfill
/// reads the serving copy's own track, which still holds the group.
#[test]
fn a_failed_replaced_copy_backfills_once() {
	for serving_fails in [false, true] {
		let routes = Producer::new();
		let logical = logical(&routes);
		let a = copy();
		routes.serve(a.consume());
		let mut sub = subscribe(&logical, HOUR);
		write(&a, 0);
		assert_eq!(drain(&mut sub, false), [0]);
		// Held under the cap, so the switch leaves both to the replaced copy.
		let mut open = a.create_empty(group::Info { start: 1 }).unwrap();
		open.write_frame(Frame::new(ts(1), b"x".as_ref())).unwrap();
		write(&a, 2);
		let b = copy();
		routes.serve(b.consume());
		write(&b, 1);
		if serving_fails {
			b.clone()
				.abort(Error::Stream(StreamError::Session(SessionError::Cancel)))
				.unwrap();
		}
		// The old route fails before group 1 went out: the serving route owes it.
		open.handle()
			.abort(Error::Stream(StreamError::Session(SessionError::Cancel)))
			.unwrap();
		a.abort(Error::Stream(StreamError::Session(SessionError::Cancel)))
			.unwrap();
		let mut got = drain(&mut sub, false);
		got.sort_unstable();
		assert_eq!(got, [1, 2], "serving_fails={serving_fails}");
	}
}

/// A bounded reader of keys up to `end`, with an hour's budget.
fn subscribe_until(logical: &track::RouteProducer, end: u64) -> track::Subscriber {
	let subscription = Subscription::default().with_ranges([track::Range {
		start: crate::track::Start::Time(0),
		end: Some(end),
		..Default::default()
	}]);
	logical
		.consume()
		.subscribe(subscription)
		.now_or_never()
		.unwrap()
		.unwrap()
}

/// A bounded read waits for a backfill of a group a replaced copy gave up and then ran out
/// past: that copy delivers nothing more, so only the backfill may.
#[test]
fn a_bounded_read_waits_for_a_group_a_drained_replaced_copy_lacks() {
	let routes = Producer::new();
	let logical = logical(&routes);
	let a = received_copy();
	routes.serve(a.consume());
	let mut sub = subscribe_until(&logical, 5);
	for key in [0, 1, 2, 4] {
		write(&a, key);
	}
	let mut got = drain(&mut sub, false);
	got.sort_unstable();
	assert_eq!(got, [0, 1, 2, 4]);
	let mut b = received_copy();
	routes.serve(b.consume());
	// Its live feed starts at the resume point, so 3 comes only as a fill.
	b.start_at(4).unwrap();
	write(&b, 5);
	assert_eq!(drain(&mut sub, false), [5]);
	// The old route gives 3 up and finishes, so it ran out under its cap without it.
	a.drop_groups(3..4);
	let _finished = a.finish().unwrap();
	assert!(
		sub.poll_recv_group(&fresh()).is_pending(),
		"only the fill may deliver 3"
	);
	write(&b, 3);
	assert_eq!(drain(&mut sub, false), [3]);
}

/// A front asks its next route from the lowest boundary among its readers, though only one
/// still keeps a replaced copy holding a group past that copy's cap.
#[test]
fn the_fronts_subscription_resumes_at_the_lowest_boundary_when_one_reader_keeps_a_replaced_copy() {
	for keeper_first in [true, false] {
		let routes = Producer::new();
		let front = logical(&routes);
		let a = received_copy();
		routes.serve(a.consume());
		let mut first = subscribe(&front, HOUR);
		let mut second = subscribe(&front, HOUR);
		for key in 0..=4 {
			write(&a, key);
		}
		assert_eq!(drain(&mut first, false), [4, 3, 2, 1, 0]);
		assert_eq!(drain(&mut second, false), [4, 3, 2, 1, 0]);
		let mut open = a.create_empty(group::Info { start: 5 }).unwrap();
		open.write_frame(Frame::new(ts(5), b"x".as_ref())).unwrap();
		let (keeper, other) = match keeper_first {
			true => (&mut first, &mut second),
			false => (&mut second, &mut first),
		};
		// Only the keeper still reads group 5, so only it keeps `a` after the switch.
		let reading = recv(keeper);
		drop(recv(other));
		let b = received_copy();
		routes.serve(b.consume());
		write(&b, 7);
		assert_eq!(drain(keeper, false), [7]);
		assert_eq!(drain(other, false), [7]);
		// Past a's cap: only the keeper's boundary sees it.
		write(&a, 8);
		assert_eq!(drain(keeper, false), Vec::<u64>::new());
		assert_eq!(drain(other, false), Vec::<u64>::new());
		let resume = routes.subscription(front.weak().subscription().unwrap().0, 2).resume;
		assert_eq!(resume, Some(Position::new(7, 1)), "keeper_first={keeper_first}");
		drop(reading);
	}
}

/// A group moved onto another copy wakes when the reader's local cap rises over groups that
/// expire it.
#[test]
#[cfg(feature = "async")]
fn a_recovered_group_wakes_when_the_readers_cap_rises() {
	let routes = Producer::new();
	let logical = logical(&routes);
	let a = copy();
	routes.serve(a.consume());
	let mut sub = subscribe(&logical, Duration::from_secs(2));
	sub.set_range(..1);
	let mut open = a.create_empty(group::Info { start: 0 }).unwrap();
	open.write_frame(Frame::new(ts(0), b"a".as_ref())).unwrap();
	let mut reading = recv(&mut sub);
	assert_eq!(read(&mut reading), Some(b"a".to_vec()));

	let b = copy();
	let mut replacement = b.create_empty(group::Info { start: 0 }).unwrap();
	replacement.write_frame(Frame::new(ts(0), b"a".as_ref())).unwrap();
	routes.serve(b.consume());
	for key in 1..5 {
		let mut next = b.create_empty(group::Info { start: key }).unwrap();
		next.write_frame(Frame::new(ts(key * 1000), b"x".as_ref())).unwrap();
		next.finish().unwrap();
	}
	let wake = Arc::new(Wake::default());
	let waiter = kio::Waiter::new(wake.clone().into());
	assert!(reading.poll_read_frame(&waiter).is_pending(), "past the reader's cap");
	wake.0.store(false, std::sync::atomic::Ordering::Relaxed);

	sub.set_range(..5);
	assert!(wake.0.load(std::sync::atomic::Ordering::Relaxed));
	assert!(matches!(
		reading.poll_read_frame(&waiter),
		Poll::Ready(Err(Error::Stream(StreamError::Old)))
	));
}

#[test]
#[cfg(feature = "async")]
fn a_pending_fetch_wakes_and_moves_to_the_new_route() {
	let routes = Producer::new();
	let a = copy();
	let dynamic = a.requests();
	routes.serve(a.consume());
	let logical = logical(&routes);
	let mut fetching = logical.consume().fetch_group(0, None);
	let wake = Arc::new(Wake::default());
	let waiter = kio::Waiter::new(wake.clone().into());
	assert!(kio::Task::poll(&mut *fetching, &waiter).is_pending());
	let _request = dynamic.requested_fill_group().now_or_never().unwrap().unwrap();
	wake.0.store(false, std::sync::atomic::Ordering::Relaxed);
	let b = copy();
	let mut group = b.create_empty(group::Info { start: 0 }).unwrap();
	group.write_frame(Frame::new(ts(0), b"b".as_ref())).unwrap();
	group.finish().unwrap();
	routes.serve(b.consume());
	assert!(wake.0.load(std::sync::atomic::Ordering::Relaxed));
	assert!(matches!(kio::Task::poll(&mut *fetching, &waiter), Poll::Ready(Ok(_))));
}

#[test]
#[cfg(feature = "async")]
fn sparse_object_ids_refuse_ordinal_recovery() {
	let routes = Producer::new();
	let logical = logical(&routes);
	let a = copy();
	let group = a.create_empty(group::Info { start: 0 }).unwrap();
	group
		.set_wire(group::Wire {
			sparse: false,
			first_object: true,
			first_id: 6,
			extensions: false,
			has_end: true,
			hole: Some(0),
			last: None,
		})
		.unwrap();
	let mut frame = group
		.create_object(crate::frame::Header {
			info: crate::frame::Info {
				size: 1,
				timestamp: ts(0),
			},
			fields: Some(Arc::new(super::super::object::Fields {
				id: 6,
				properties: Default::default(),
			})),
			inflated: None,
		})
		.unwrap();
	frame.write(bytes::Bytes::from_static(b"a")).unwrap();
	let group = frame.finish().unwrap();
	routes.serve(a.consume());
	let mut sub = subscribe(&logical, Duration::MAX);
	let mut reading = recv(&mut sub);
	assert_eq!(read(&mut reading), Some(b"a".to_vec()));
	assert_eq!(a.consume().resume_position(), Some(Position::group(1)));
	let mut partial = group
		.create_object(crate::frame::Header {
			info: crate::frame::Info {
				size: 2,
				timestamp: ts(1),
			},
			fields: Some(Arc::new(super::super::object::Fields {
				id: 8,
				properties: Default::default(),
			})),
			inflated: None,
		})
		.unwrap();
	partial.write(bytes::Bytes::from_static(b"b")).unwrap();
	let mut chunks = reading.next_frame().now_or_never().unwrap().unwrap().unwrap();
	assert_eq!(chunks.read_chunk().now_or_never().unwrap().unwrap().unwrap(), b"b"[..]);
	partial.abort_with(Error::Dropped);
	routes.serve(copy().consume());
	assert!(matches!(
		chunks.read_chunk().now_or_never(),
		Some(Err(Error::Stream(StreamError::NotSupported)))
	));
	assert!(matches!(
		reading.read_frame().now_or_never(),
		Some(Err(Error::Stream(StreamError::NotSupported)))
	));
}

/// A replacement copy that joined past a gap, holding the group from Object 6.
#[cfg(feature = "async")]
fn joined_past_a_gap(objects: &[(u64, &'static [u8])]) -> track::Producer {
	let b = copy();
	let mut group = b.create_empty(group::Info { start: 0 }).unwrap();
	group
		.set_wire(group::Wire {
			sparse: false,
			first_object: false,
			first_id: 6,
			extensions: false,
			has_end: true,
			hole: Some(0),
			last: None,
		})
		.unwrap();
	for &(id, payload) in objects {
		let mut frame = group
			.create_object(crate::frame::Header {
				info: crate::frame::Info {
					size: payload.len() as u64,
					timestamp: ts(id),
				},
				fields: Some(Arc::new(super::super::object::Fields {
					id,
					properties: Default::default(),
				})),
				inflated: None,
			})
			.unwrap();
		frame.write(bytes::Bytes::from_static(payload)).unwrap();
		group = frame.finish().unwrap();
	}
	group.finish().unwrap();
	b
}

#[test]
#[cfg(feature = "async")]
fn a_replacement_past_a_gap_refuses_ordinal_recovery() {
	// A half-read Object 0 must not continue with Object 6's bytes.
	let routes = Producer::new();
	let front = logical(&routes);
	let a = copy();
	routes.serve(a.consume());
	let mut sub = subscribe(&front, Duration::from_secs(10));
	let open = a.create_empty(group::Info { start: 0 }).unwrap();
	let mut frame = open
		.create_frame(crate::frame::Info {
			size: 4,
			timestamp: ts(0),
		})
		.unwrap();
	frame.write(b"ab".as_ref()).unwrap();
	let mut reading = recv(&mut sub);
	let mut chunks = reading.next_frame().now_or_never().unwrap().unwrap().unwrap();
	assert_eq!(
		&chunks.read_chunk().now_or_never().unwrap().unwrap().unwrap()[..],
		b"ab"
	);
	drop(frame);
	a.clone().abort(Error::Dropped).unwrap();
	let b = joined_past_a_gap(&[(6, b"WXYZ")]);
	routes.serve(b.consume());
	assert!(matches!(
		chunks.read_chunk().now_or_never(),
		Some(Err(Error::Stream(StreamError::NotSupported)))
	));

	// A half-read frame 1 of a local copy (timestamp = group start) resumes onto a healthy
	// whole relayed copy whose frame 1 carries sparse moq-timestamp ID 33.
	let routes = Producer::new();
	let front = logical(&routes);
	let dense = copy();
	routes.serve(dense.consume());
	let mut sub = subscribe(&front, Duration::from_secs(10));
	let mut open = dense.create_empty(group::Info { start: 0 }).unwrap();
	open.write_frame(Frame::new(ts(0), b"head".as_ref())).unwrap();
	let mut frame = open
		.create_frame(crate::frame::Info {
			size: 4,
			timestamp: ts(0),
		})
		.unwrap();
	frame.write(b"ab".as_ref()).unwrap();
	let mut reading = recv(&mut sub);
	assert_eq!(read(&mut reading), Some(b"head".to_vec()));
	let mut chunks = reading.next_frame().now_or_never().unwrap().unwrap().unwrap();
	assert_eq!(
		&chunks.read_chunk().now_or_never().unwrap().unwrap().unwrap()[..],
		b"ab"
	);
	drop(frame);
	dense.clone().abort(Error::Dropped).unwrap();

	// Relayed from a moq-transport publisher, whose Object IDs are timestamps.
	let mut info = crate::track::Info::timed();
	info.properties = Some(Arc::new(crate::model::object::TrackProperties {
		version: crate::ietf::Version::Draft23,
		values: Vec::new(),
	}));
	let sparse = track::Producer::new(Arc::new(broadcast::Info::default()), "video", info);
	let mut group = sparse.create_empty(group::Info { start: 0 }).unwrap();
	group
		.set_wire(group::Wire {
			sparse: false,
			first_object: true,
			first_id: 0,
			extensions: true,
			has_end: true,
			hole: None,
			last: None,
		})
		.unwrap();
	for (id, ms, payload) in [(0u64, 0u64, b"head".as_slice()), (33u64, 33u64, b"abcd".as_slice())] {
		let mut f = group
			.create_object(crate::frame::Header {
				info: crate::frame::Info {
					size: payload.len() as u64,
					timestamp: ts(ms),
				},
				fields: Some(Arc::new(super::super::object::Fields {
					id,
					properties: Default::default(),
				})),
				inflated: None,
			})
			.unwrap();
		f.write(bytes::Bytes::copy_from_slice(payload)).unwrap();
		group = f.finish().unwrap();
	}
	group.finish().unwrap();
	routes.serve(sparse.consume());
	assert_eq!(
		&chunks.read_chunk().now_or_never().unwrap().unwrap().unwrap()[..],
		b"cd"
	);
	assert_eq!(chunks.read_chunk().now_or_never().unwrap().unwrap(), None);

	// Ordinal 2 of that copy is Object 8, not Object 2.
	let routes = Producer::new();
	let front = logical(&routes);
	let a = copy();
	routes.serve(a.consume());
	let mut sub = subscribe(&front, Duration::from_secs(10));
	let mut open = a.create_empty(group::Info { start: 0 }).unwrap();
	open.write_frame(Frame::new(ts(0), b"a".as_ref())).unwrap();
	open.write_frame(Frame::new(ts(1), b"b".as_ref())).unwrap();
	let mut reading = recv(&mut sub);
	assert_eq!(read(&mut reading), Some(b"a".to_vec()));
	assert_eq!(read(&mut reading), Some(b"b".to_vec()));
	let b = joined_past_a_gap(&[(6, b"x"), (7, b"y"), (8, b"z")]);
	routes.serve(b.consume());
	assert!(matches!(
		reading.read_frame().now_or_never(),
		Some(Err(Error::Stream(StreamError::NotSupported)))
	));

	// A batch holding the old copy's frame hides the refusal, but the next read sees it,
	// whether a batch or a single frame served from what that batch prefetched.
	for single in [false, true] {
		let routes = Producer::new();
		let front = logical(&routes);
		let a = copy();
		routes.serve(a.consume());
		let mut sub = subscribe(&front, Duration::from_secs(10));
		let mut open = a.create_empty(group::Info { start: 0 }).unwrap();
		open.write_frame(Frame::new(ts(0), b"a".as_ref())).unwrap();
		let mut reading = recv(&mut sub);
		let b = joined_past_a_gap(&[(6, b"x"), (7, b"y"), (8, b"z")]);
		routes.serve(b.consume());
		let mut batch = crate::frame::Buffer::<4>::new();
		let waiter = kio::Waiter::noop();
		assert!(matches!(
			reading.poll_read_frames(&waiter, &mut batch),
			Poll::Ready(Ok(1))
		));
		assert_eq!(&batch.filled_mut()[0].payload[..], b"a");
		let next = match single {
			true => reading.read_frame().now_or_never().unwrap().map(|_| ()),
			false => match reading.poll_read_frames(&waiter, &mut batch) {
				Poll::Ready(res) => res.map(|_| ()),
				Poll::Pending => panic!("the batch parked"),
			},
		};
		assert!(
			matches!(next, Err(Error::Stream(StreamError::NotSupported))),
			"single={single}"
		);
	}
}

#[test]
fn a_fetched_group_wakes_when_the_route_changes() {
	let routes = Producer::new();
	let a = copy();
	let _open = a.create_empty(group::Info { start: 0 }).unwrap();
	routes.serve(a.consume());
	let mut reading = logical(&routes)
		.consume()
		.fetch_group(0, None)
		.now_or_never()
		.unwrap()
		.unwrap();
	let wake = Arc::new(Wake::default());
	let waiter = kio::Waiter::new(wake.clone().into());
	let first = reading.poll_read_frame(&waiter);
	assert!(first.is_pending(), "{first:?}");
	routes.serve(copy().consume());
	assert!(wake.0.load(std::sync::atomic::Ordering::Relaxed));
}

/// As [`a_fetched_group_outlives_its_delivery_giving_up`], mid-frame: the rest's request
/// losing the header again consumes the last attempt, even at the same offset.
#[test]
#[cfg(feature = "async")]
fn a_fetched_frame_bounds_repeated_delivery_loss() {
	let resets = [
		StreamError::Old,
		StreamError::Evicted,
		StreamError::TooFarBehind,
		StreamError::DeliveryTimeout,
	];
	for reset in resets {
		let routes = Producer::new();
		let a = copy();
		let dynamic = a.requests();
		routes.serve(a.consume());

		let arriving = a.create_empty(group::Info { start: 0 }).unwrap();
		let info = crate::frame::Info {
			size: 4,
			timestamp: ts(0),
		};
		let mut frame = arriving.create_frame(info).unwrap();
		frame.write(b"ab".as_ref()).unwrap();
		let mut fetched = logical(&routes)
			.consume()
			.fetch_group(0, None)
			.now_or_never()
			.unwrap()
			.unwrap();
		let mut chunks = fetched.next_frame().now_or_never().unwrap().unwrap().unwrap();
		assert_eq!(
			&chunks.read_chunk().now_or_never().unwrap().unwrap().unwrap()[..],
			b"ab"
		);

		frame.abort_with(Error::Stream(reset.clone()));
		assert!(chunks.read_chunk().now_or_never().is_none(), "{reset:?}");
		let request = dynamic.requested_fill_group().now_or_never().unwrap().unwrap();
		assert_eq!((request.key(), request.frame_start()), (0, 0), "{reset:?}");
		let rest = request.accept(None).unwrap().expect("a fresh group");
		let header = rest.create_frame(info).unwrap();
		assert!(chunks.read_chunk().now_or_never().is_none(), "{reset:?}");

		header.abort_with(Error::Stream(reset.clone()));
		if reset != StreamError::Old {
			assert!(chunks.read_chunk().now_or_never().is_none(), "{reset:?}");
			let retry = dynamic.requested_fill_group().now_or_never().unwrap().unwrap();
			assert_eq!(retry.frame_start(), 0);
			let last = retry.accept(None).unwrap().unwrap();
			let header = last.create_frame(info).unwrap();
			assert!(chunks.read_chunk().now_or_never().is_none());
			header.abort_with(Error::Stream(reset.clone()));
		}
		let res = chunks.read_chunk().now_or_never();
		assert!(dynamic.requested_fill_group().now_or_never().is_none(), "{reset:?}");
		assert!(
			matches!(&res, Some(Err(Error::Stream(code))) if *code == reset),
			"{reset:?}: {res:?}"
		);
	}
}

/// A legacy DROP may be the only notice of a reset. Only the routed reader can fill.
#[test]
#[cfg(feature = "async")]
fn a_legacy_drop_recovers_without_a_reset() {
	for bounded in [false, true] {
		let routes = Producer::new();
		let a = received_copy();
		let dynamic = a.requests();
		routes.serve(a.consume());
		let logical = logical(&routes);
		let mut sub = subscribe(&logical, HOUR);
		let mut arriving = a.create_empty(group::Info { start: 0 }).unwrap();
		arriving.write_frame(Frame::new(ts(0), b"a".as_ref())).unwrap();
		let mut bare = arriving.consume();
		let mut reading = recv(&mut sub);
		assert_eq!(read(&mut bare), Some(b"a".to_vec()));
		assert_eq!(read(&mut reading), Some(b"a".to_vec()));
		if bounded {
			track::Producer::abort_legacy(vec![arriving.handle()]);
			a.give_up(0..1, track::Hole::stale(HOUR));
		} else {
			a.give_up(0..1, track::Hole::superseded());
		}
		assert!(matches!(
			bare.read_frame().now_or_never(),
			Some(Err(Error::Stream(StreamError::Old)))
		));
		let result = reading.read_frame().now_or_never();
		assert!(result.is_none(), "{result:?}");
		let request = dynamic.requested_fill_group().now_or_never().unwrap().unwrap();
		assert_eq!(request.frame_start(), 1);
		let mut rest = request.accept(None).unwrap().unwrap();
		rest.write_frame(Frame::new(ts(1), b"b".as_ref())).unwrap();
		rest.finish().unwrap();
		assert_eq!(read(&mut reading), Some(b"b".to_vec()));
		assert_eq!(read(&mut reading), None);
	}
}

/// A fill may lose its stream before the reader wakes to take it.
#[test]
#[cfg(feature = "async")]
fn a_preempted_unread_fill_gets_one_more_attempt() {
	let routes = Producer::new();
	let a = copy();
	let dynamic = a.requests();
	routes.serve(a.consume());
	let logical = logical(&routes);
	let mut sub = subscribe(&logical, HOUR);
	let mut arriving = a.create_empty(group::Info { start: 0 }).unwrap();
	arriving.write_frame(Frame::new(ts(0), b"a".as_ref())).unwrap();
	let mut reading = recv(&mut sub);
	assert_eq!(read(&mut reading), Some(b"a".to_vec()));
	let reset = Error::Stream(StreamError::TooFarBehind);
	arriving.handle().abort(reset.clone()).unwrap();
	assert!(reading.read_frame().now_or_never().is_none());
	let request = dynamic.requested_fill_group().now_or_never().unwrap().unwrap();
	let retry = request.accept(None).unwrap().unwrap();
	retry.handle().abort(reset).unwrap();
	let result = reading.read_frame().now_or_never();
	assert!(result.is_none(), "{result:?}");
	let request = dynamic.requested_fill_group().now_or_never().unwrap().unwrap();
	assert_eq!(request.frame_start(), 1);
	let mut last = request.accept(None).unwrap().unwrap();
	last.write_frame(Frame::new(ts(1), b"b".as_ref())).unwrap();
	last.finish().unwrap();
	assert_eq!(read(&mut reading), Some(b"b".to_vec()));
	assert_eq!(read(&mut reading), None);
}

/// A fetch a fill answers asked under no budget, so the publisher's too old ends it unasked.
#[test]
#[cfg(feature = "async")]
fn a_fetched_group_a_fill_delivers_ends_on_its_stale_reset() {
	let routes = Producer::new();
	let a = copy();
	let requests = a.requests();
	routes.serve(a.consume());
	let mut fetch = logical(&routes).consume().fetch_group(0, None);
	assert!(kio::Task::poll(&mut *fetch, &kio::Waiter::noop()).is_pending());
	let request = requests.requested_fill_group().now_or_never().unwrap().unwrap();
	let mut filled = request.accept(None).unwrap().expect("a fresh group");
	filled.write_frame(Frame::new(ts(0), b"a".as_ref())).unwrap();
	let mut fetched = fetch.now_or_never().unwrap().unwrap();
	assert_eq!(read(&mut fetched), Some(b"a".to_vec()));
	filled.handle().abort(Error::Stream(StreamError::Old)).unwrap();
	let res = fetched.read_frame().now_or_never();
	assert!(matches!(res, Some(Err(Error::Stream(StreamError::Old)))), "{res:?}");
	assert!(requests.requested_fill_group().now_or_never().is_none());
}

/// A fetch answered from a group still arriving over a subscription outlives that
/// delivery giving up on it, as too old, by preempting it as too far behind, or past its
/// delivery timeout. Progress does not replenish the two recovery attempts.
#[test]
#[cfg(feature = "async")]
fn a_fetched_group_outlives_its_delivery_giving_up() {
	let resets = [
		StreamError::Old,
		StreamError::Evicted,
		StreamError::TooFarBehind,
		StreamError::DeliveryTimeout,
	];
	for (reset, again) in resets
		.into_iter()
		.flat_map(|reset| [(reset.clone(), false), (reset, true)])
	{
		let routes = Producer::new();
		let a = copy();
		let dynamic = a.requests();
		routes.serve(a.consume());

		let mut arriving = a.create_empty(group::Info { start: 0 }).unwrap();
		arriving.write_frame(Frame::new(ts(0), b"a".as_ref())).unwrap();
		let mut fetched = logical(&routes)
			.consume()
			.fetch_group(0, None)
			.now_or_never()
			.unwrap()
			.unwrap();
		assert_eq!(read(&mut fetched), Some(b"a".to_vec()));

		// The publisher resets the subscription's stream for the group.
		arriving.handle().abort(Error::Stream(reset.clone())).unwrap();
		let result = fetched.read_frame().now_or_never();
		assert!(result.is_none(), "{reset:?} {result:?}");

		let request = dynamic.requested_fill_group().now_or_never().unwrap().unwrap();
		assert_eq!((request.key(), request.frame_start()), (0, 1), "{reset:?}");
		let mut rest = request.accept(None).unwrap().expect("a fresh group");
		rest.write_frame(Frame::new(ts(1), b"b".as_ref())).unwrap();
		assert_eq!(read(&mut fetched), Some(b"b".to_vec()), "{reset:?}");
		if again {
			rest.handle().abort(Error::Stream(reset.clone())).unwrap();
			if reset != StreamError::Old {
				let result = fetched.read_frame().now_or_never();
				assert!(result.is_none(), "{reset:?} {result:?}");
				let retry = dynamic.requested_fill_group().now_or_never().unwrap().unwrap();
				assert_eq!(retry.frame_start(), 2);
				let mut last = retry.accept(None).unwrap().unwrap();
				last.write_frame(Frame::new(ts(2), b"c".as_ref())).unwrap();
				assert_eq!(read(&mut fetched), Some(b"c".to_vec()));
				last.handle().abort(Error::Stream(reset.clone())).unwrap();
			}
			let res = fetched.read_frame().now_or_never();
			assert!(matches!(res, Some(Err(_))), "{reset:?}: {res:?}");
			assert!(dynamic.requested_fill_group().now_or_never().is_none(), "{reset:?}");
			continue;
		}
		rest.finish().unwrap();
		assert_eq!(read(&mut fetched), None, "{reset:?}");
	}
}

/// A copy's upstream resetting a group's stream as too old judged that copy's subscription,
/// not whether the group exists. A reader wider than the budget the copy asked, such as a
/// relay's one-shot SUBSCRIBE for the group or a reader with a longer budget, asks the route
/// for the rest, as the route would answer that reader's own request; a reader no wider
/// takes the verdict without asking.
#[test]
#[cfg(feature = "async")]
fn a_copys_stale_reset_stands_only_for_a_reader_no_wider() {
	for (reader, dropped) in [
		("bounded", false),
		("longer", false),
		("edge", false),
		("bounded", true),
		("longer", true),
		("edge", true),
	] {
		let routes = Producer::new();
		let logical = logical(&routes);
		let a = copy();
		let dynamic = a.requests();
		routes.serve(a.consume());
		// The copy's upstream subscription asked a live join at the live edge, which its
		// publisher may judge the group under.
		a.judge_under(Duration::ZERO);

		let mut arriving = a.create_empty(group::Info { start: 0 }).unwrap();
		arriving.write_frame(Frame::new(ts(0), b"a".as_ref())).unwrap();
		let mut sub = match reader {
			"bounded" => {
				let one = Subscription::default().with_ranges([track::Range {
					start: track::Start::Time(0),
					end: Some(0),
					..Default::default()
				}]);
				logical.consume().subscribe(one).now_or_never().unwrap().unwrap()
			}
			"longer" => subscribe(&logical, Duration::from_secs(10)),
			_ => subscribe(&logical, Duration::ZERO),
		};
		let mut reading = recv(&mut sub);
		assert_eq!(read(&mut reading), Some(b"a".to_vec()), "{reader} {dropped}");

		arriving.handle().abort(Error::Stream(StreamError::Old)).unwrap();
		let _next = a.create_empty(group::Info { start: 1 }).unwrap();
		// Lite-07 also names it dropped too old, which the copy records under the budget asked.
		if dropped {
			a.give_up(0..1, track::Hole::stale(Duration::ZERO));
		}
		let res = reading.read_frame().now_or_never();
		if reader == "edge" {
			assert!(matches!(res, Some(Err(_))), "{reader} {dropped}: {res:?}");
			assert!(dynamic.requested_fill_group().now_or_never().is_none(), "nothing asked");
			continue;
		}
		assert!(res.is_none(), "{reader} {dropped}: {res:?}");
		let request = dynamic.requested_fill_group().now_or_never().unwrap().unwrap();
		assert_eq!((request.key(), request.frame_start()), (0, 1), "{reader} {dropped}");
		let mut rest = request.accept(None).unwrap().expect("a fresh group");
		rest.write_frame(Frame::new(ts(1), b"b".as_ref())).unwrap();
		rest.finish().unwrap();
		assert_eq!(read(&mut reading), Some(b"b".to_vec()), "{reader} {dropped}");
		assert_eq!(read(&mut reading), None, "{reader} {dropped}");
	}
}

/// The reader's own fetch answers under the reader's own terms, so a group it delivered
/// failing too old ends the read: the route is not asked again. Mirrors "a fetched group's
/// stale reset stands" in `js/net/src/resume.test.ts`.
#[test]
#[cfg(feature = "async")]
fn a_fetched_groups_stale_reset_stands() {
	let routes = Producer::new();
	let logical = logical(&routes);
	let a = copy();
	let dynamic = a.requests();
	routes.serve(a.consume());
	a.judge_under(Duration::ZERO);

	let mut arriving = a.create_empty(group::Info { start: 0 }).unwrap();
	arriving.write_frame(Frame::new(ts(0), b"a".as_ref())).unwrap();
	let mut sub = subscribe(&logical, Duration::from_secs(10));
	let mut reading = recv(&mut sub);
	assert_eq!(read(&mut reading), Some(b"a".to_vec()));

	arriving.handle().abort(Error::Stream(StreamError::Old)).unwrap();
	let _next = a.create_empty(group::Info { start: 1 }).unwrap();
	assert!(reading.read_frame().now_or_never().is_none());
	let request = dynamic.requested_fill_group().now_or_never().unwrap().unwrap();
	let mut rest = request.accept(None).unwrap().expect("a fresh group");
	rest.write_frame(Frame::new(ts(1), b"b".as_ref())).unwrap();
	assert_eq!(read(&mut reading), Some(b"b".to_vec()));

	rest.handle().abort(Error::Stream(StreamError::Old)).unwrap();
	let res = reading.read_frame().now_or_never();
	assert!(dynamic.requested_fill_group().now_or_never().is_none(), "asked again");
	assert!(matches!(res, Some(Err(_))), "{res:?}");
}

/// As [`a_fetched_groups_stale_reset_stands`], with the fetch adopted from a newer route
/// whose copy asked a narrower budget than the reader: its OLD still stands.
#[test]
#[cfg(feature = "async")]
fn a_group_fetched_from_another_route_stands_on_its_stale_reset() {
	let routes = Producer::new();
	let logical = logical(&routes);
	let a = copy();
	routes.serve(a.consume());
	a.judge_under(Duration::ZERO);

	let mut arriving = a.create_empty(group::Info { start: 0 }).unwrap();
	arriving.write_frame(Frame::new(ts(0), b"a".as_ref())).unwrap();
	let mut sub = subscribe(&logical, Duration::from_secs(10));
	let mut reading = recv(&mut sub);
	assert_eq!(read(&mut reading), Some(b"a".to_vec()));

	let b = copy();
	let dynamic = b.requests();
	b.judge_under(Duration::ZERO);
	routes.serve(b.consume());
	let _next = b.create_empty(group::Info { start: 1 }).unwrap();
	arriving.handle().abort(Error::Stream(StreamError::Old)).unwrap();
	assert!(reading.read_frame().now_or_never().is_none());
	let request = dynamic.requested_fill_group().now_or_never().unwrap().unwrap();
	let mut rest = request.accept(None).unwrap().expect("a fresh group");
	rest.write_frame(Frame::new(ts(1), b"b".as_ref())).unwrap();
	assert_eq!(read(&mut reading), Some(b"b".to_vec()));

	rest.handle().abort(Error::Stream(StreamError::Old)).unwrap();
	let res = reading.read_frame().now_or_never();
	assert!(dynamic.requested_fill_group().now_or_never().is_none(), "asked again");
	assert!(matches!(res, Some(Err(Error::Stream(StreamError::Old)))), "{res:?}");
}

/// A non-OLD failure can recover a group with a fetch from the serving copy. That fetched
/// incarnation answers under the reader's terms, so a later OLD does not spend another request.
#[test]
#[cfg(feature = "async")]
fn a_fetched_replacement_from_a_non_old_failure_stands_on_its_stale_reset() {
	let routes = Producer::new();
	let logical = logical(&routes);
	let a = copy();
	routes.serve(a.consume());
	a.judge_under(Duration::ZERO);

	let mut arriving = a.create_empty(group::Info { start: 0 }).unwrap();
	arriving.write_frame(Frame::new(ts(0), b"a".as_ref())).unwrap();
	let mut sub = subscribe(&logical, Duration::from_secs(10));
	let mut reading = recv(&mut sub);
	assert_eq!(read(&mut reading), Some(b"a".to_vec()));

	let b = copy();
	let dynamic = b.requests();
	b.judge_under(Duration::ZERO);
	routes.serve(b.consume());
	let _next = b.create_empty(group::Info { start: 1 }).unwrap();
	arriving.handle().abort(Error::Stream(StreamError::Cancel)).unwrap();
	assert!(reading.read_frame().now_or_never().is_none());
	let request = dynamic.requested_fill_group().now_or_never().unwrap().unwrap();
	assert_eq!((request.key(), request.frame_start()), (0, 1));
	let mut rest = request.accept(None).unwrap().expect("a fetched replacement");
	rest.write_frame(Frame::new(ts(1), b"b".as_ref())).unwrap();
	assert_eq!(read(&mut reading), Some(b"b".to_vec()));

	rest.handle().abort(Error::Stream(StreamError::Old)).unwrap();
	let res = reading.read_frame().now_or_never();
	assert!(matches!(res, Some(Err(Error::Stream(StreamError::Old)))), "{res:?}");
	assert!(dynamic.requested_fill_group().now_or_never().is_none(), "asked again");
}

/// A live subscription on a replacement route is not a fetch. If it later resets the group OLD
/// under its narrower budget, a wider reader asks that route once for the remaining frames.
#[test]
#[cfg(feature = "async")]
fn a_live_replacement_from_another_route_asks_on_its_stale_reset() {
	let routes = Producer::new();
	let logical = logical(&routes);
	let a = copy();
	routes.serve(a.consume());
	a.judge_under(Duration::ZERO);

	let mut arriving = a.create_empty(group::Info { start: 0 }).unwrap();
	arriving.write_frame(Frame::new(ts(0), b"a".as_ref())).unwrap();
	let mut sub = subscribe(&logical, Duration::from_secs(10));
	let mut reading = recv(&mut sub);
	assert_eq!(read(&mut reading), Some(b"a".to_vec()));

	let b = copy();
	let dynamic = b.requests();
	b.judge_under(Duration::ZERO);
	routes.serve(b.consume());
	arriving.handle().abort(Error::Stream(StreamError::Old)).unwrap();
	assert!(reading.read_frame().now_or_never().is_none());
	let mut replacement = b.create_empty(group::Info { start: 0 }).unwrap();
	replacement.write_frame(Frame::new(ts(0), b"a".as_ref())).unwrap();
	replacement.write_frame(Frame::new(ts(1), b"b".as_ref())).unwrap();
	assert_eq!(read(&mut reading), Some(b"b".to_vec()));

	let _next = b.create_empty(group::Info { start: 1 }).unwrap();
	replacement.handle().abort(Error::Stream(StreamError::Old)).unwrap();
	assert!(reading.read_frame().now_or_never().is_none());
	let request = dynamic.requested_fill_group().now_or_never().unwrap().unwrap();
	assert_eq!((request.key(), request.frame_start()), (0, 2));
	let mut rest = request.accept(None).unwrap().expect("a fresh group");
	rest.write_frame(Frame::new(ts(2), b"c".as_ref())).unwrap();
	rest.finish().unwrap();
	assert_eq!(read(&mut reading), Some(b"c".to_vec()));
	assert_eq!(read(&mut reading), None);
}

/// Mirrors `routeFailed` in `js/net/src/resume.test.ts`: only these stream codes are a
/// route failing to deliver; every other code judges the group.
#[test]
fn only_delivery_codes_are_a_route_failing() {
	const DELIVERY: [u32; 6] = [0x0, 0x1, 0x3, 0x4, 0x31, 0x36];
	for code in (0..0x40).chain([64, 64 + 5, 0xffff_ffff]) {
		let err = Error::Stream(StreamError::from_code(code));
		assert_eq!(err.retryable(), DELIVERY.contains(&code), "{code:#x}: {err:?}");
	}
	assert!(Error::Stream(StreamError::Unroutable).retryable());
}

/// A failure judging the group repeats on every copy from its route, so it ends a read or
/// fetched group once without asking that route again.
#[test]
#[cfg(feature = "async")]
fn a_verdict_is_never_asked_of_its_own_route() {
	let verdicts = [
		Error::WrongSize,
		Error::Stream(StreamError::GroupTooLarge),
		Error::Stream(StreamError::MalformedTrack),
		Error::Stream(StreamError::Unauthorized),
	];
	for err in verdicts {
		for fetched in [false, true] {
			let routes = Producer::new();
			let logical = logical(&routes);
			let a = copy();
			let dynamic = a.requests();
			routes.serve(a.consume());
			let mut sub = subscribe(&logical, HOUR);
			let mut open = a.create_empty(group::Info { start: 0 }).unwrap();
			open.write_frame(Frame::new(ts(0), b"a".as_ref())).unwrap();
			let mut reading = match fetched {
				true => logical.consume().fetch_group(0, None).now_or_never().unwrap().unwrap(),
				false => recv(&mut sub),
			};
			assert_eq!(read(&mut reading), Some(b"a".to_vec()));

			open.handle().abort(err.clone()).unwrap();
			for _ in 0..2 {
				let res = reading.read_frame().now_or_never();
				assert!(
					matches!(&res, Some(Err(got)) if StreamError::from(got) == StreamError::from(&err)),
					"{err:?} fetched={fetched}: {res:?}"
				);
			}
			assert!(
				dynamic.requested_fill_group().now_or_never().is_none(),
				"{err:?} fetched={fetched}: asked its own route again"
			);
		}
	}
}

/// A live join, as the first copy resolved it, stays once a route switch lets that copy
/// go.
#[test]
#[cfg(feature = "async")]
fn the_floor_outlives_the_first_copy() {
	let routes = Producer::new();
	let logical = logical(&routes);
	let a = copy();
	routes.serve(a.consume());
	write(&a, 4);
	write(&a, 5);
	let subscription = Subscription::default().with_ranges([track::Range::from(track::Start::LATEST)]);
	let mut sub = logical
		.consume()
		.subscribe(subscription)
		.now_or_never()
		.unwrap()
		.unwrap();
	assert_eq!(drain(&mut sub, false), [5]);
	assert_eq!(sub.floor(), Some(5));
	assert_eq!(sub.next_in_range(0), Some(5));

	let b = copy();
	routes.serve(b.consume());
	write(&b, 6);
	assert_eq!(drain(&mut sub, false), [6]);
	let readers = routes.readers.lock().unwrap();
	let reader = readers[0].upgrade().unwrap();
	assert_eq!(reader.lock().unwrap().copies.len(), 1, "the first copy was let go");
	drop(readers);
	assert_eq!(sub.floor(), Some(5));
	assert_eq!(sub.next_in_range(0), Some(5));
}

#[test]
fn ending_the_front_releases_a_pending_fetch() {
	let routes = Producer::new();
	let a = copy();
	let _dynamic = a.requests();
	routes.serve(a.consume());
	let logical = logical(&routes);
	let mut fetching = logical.consume().fetch_group(0, None);
	let waiter = kio::Waiter::noop();
	assert!(kio::Task::poll(&mut *fetching, &waiter).is_pending());
	routes.end(Err(Error::Stream(StreamError::Unroutable)));
	assert!(matches!(
		kio::Task::poll(&mut *fetching, &waiter),
		Poll::Ready(Err(Error::Stream(StreamError::Unroutable)))
	));
}

#[test]
#[cfg(feature = "async")]
fn held_read_preferences_follow_the_reader() {
	enum Read {
		Group(Box<group::Consumer>),
		Frame(Box<crate::frame::Consumer>),
	}
	impl Read {
		fn poll(&mut self, waiter: &kio::Waiter) -> Poll<Result<()>> {
			match self {
				Self::Group(group) => group
					.poll_read_frame(waiter)
					.map(|result| result.map(|frame| assert!(frame.is_none()))),
				Self::Frame(frame) => frame
					.poll_read_chunk(waiter)
					.map(|result| result.map(|frame| assert!(frame.is_none()))),
			}
		}
	}
	for recovered in [false, true] {
		for widen in [false, true] {
			for chunked in [false, true] {
				let routes = Producer::new();
				let logical = logical(&routes);
				let a = copy();
				routes.serve(a.consume());
				let mut sub = subscribe(&logical, Duration::from_secs(if widen { 2 } else { 10 }));
				let b = copy();
				// Both routes carry the same content, including the unfinished payload.
				let writers = [&a, &b].map(|source| source.create_empty(group::Info { start: 0 }).unwrap());
				// Each group's writer, held open by its unfinished frame when chunked.
				let _writers: Vec<_> = writers
					.into_iter()
					.map(|mut group| {
						group.write_frame(Frame::new(ts(0), b"first".as_ref())).unwrap();
						match chunked {
							false => (Some(group), None),
							true => {
								let mut frame = group
									.create_frame(crate::frame::Info {
										size: 4,
										timestamp: ts(1),
									})
									.unwrap();
								frame.write(b"ab".as_ref()).unwrap();
								(None, Some(frame))
							}
						}
					})
					.collect();
				let mut group = recv(&mut sub);
				assert_eq!(read(&mut group), Some(b"first".to_vec()));
				// Give both read APIs the same wake-driven schedule. A detached frame
				// must observe preferences without its parent group being polled.
				let mut reading = if chunked {
					let mut frame = group.next_frame().now_or_never().unwrap().unwrap().unwrap();
					assert_eq!(&frame.read_chunk().now_or_never().unwrap().unwrap().unwrap()[..], b"ab");
					drop(group);
					Read::Frame(Box::new(frame))
				} else {
					Read::Group(Box::new(group))
				};
				let source = if recovered {
					routes.serve(b.consume());
					&b
				} else {
					&a
				};
				let wake = Arc::new(Wake::default());
				let waiter = kio::Waiter::new(wake.clone().into());
				assert!(reading.poll(&waiter).is_pending());
				if recovered {
					// Retire the original copy so its preferences stop being mirrored: its
					// route goes away, since a replayed group alone never bounds it.
					a.clone().abort(Error::Dropped).unwrap();
					assert!(sub.recv_group().now_or_never().is_none());
					assert!(a.subscription().is_none());
				}
				sub.control()
					.update(
						Subscription::default()
							.prioritized(7)
							.with_max(Duration::from_secs(if widen { 10 } else { 2 })),
					)
					.unwrap();
				// The update reaches the copy being read at once. Nothing landed above the
				// held group, so no budget can convict it yet: the read need not wake until
				// a group lands, and judges the new budget then.
				assert_eq!(
					source.subscription().unwrap().policy().priority,
					7,
					"recovered={recovered}, widen={widen}, chunked={chunked}: preference update did not reach the copy"
				);
				for key in 1..=4 {
					let mut next = source.create_empty(group::Info { start: key }).unwrap();
					next.write_frame(Frame::new(ts(key * 1000), b"next".as_ref())).unwrap();
					next.finish().unwrap();
				}
				let result = reading.poll(&waiter);
				if widen {
					assert!(
						result.is_pending(),
						"recovered={recovered}, chunked={chunked}: widened budget was ignored"
					);
				} else {
					assert!(
						matches!(result, Poll::Ready(Err(Error::Stream(StreamError::Old)))),
						"recovered={recovered}, chunked={chunked}: narrowed budget did not expire the read"
					);
				}
				assert_eq!(source.subscription().unwrap().policy().priority, 7);
				if widen {
					// Observing one change must re-arm the waiter for the next change.
					wake.0.store(false, std::sync::atomic::Ordering::Relaxed);
					sub.control()
						.update(Subscription::default().prioritized(8).with_max(Duration::from_secs(10)))
						.unwrap();
					assert!(
						wake.0.load(std::sync::atomic::Ordering::Relaxed),
						"recovered={recovered}, chunked={chunked}: second update did not wake the held read"
					);
					assert!(reading.poll(&waiter).is_pending());
					assert_eq!(source.subscription().unwrap().policy().priority, 8);
				}
			}
		}
	}
}

/// Whether some reader asked `route` for group `key`.
fn asked_for(route: &track::Producer, key: u64) -> bool {
	(route.subscription())
		.and_then(|subscription| subscription.start())
		.is_some_and(|start| start <= key)
}

/// A group of the window under the serving copy's resume point that the local floor keeps
/// out and the publisher skipped is accounted for: the read ends once the rest is read.
#[test]
fn a_skip_under_the_resume_point_the_local_floor_keeps_out_ends_the_read() {
	let routes = Producer::new();
	let logical = logical(&routes);
	let a = copy();
	write(&a, 0);
	a.skip_groups(1..2);
	write(&a, 2);
	routes.serve(a.consume());
	let subscription = Subscription::default()
		.with_ranges([track::Range {
			start: track::Start::Time(0),
			end: Some(3),
			..Default::default()
		}])
		.with_max(HOUR);
	let sub = logical
		.consume()
		.subscribe(subscription)
		.now_or_never()
		.unwrap()
		.unwrap();
	let mut sub = sub;
	assert_eq!(drain(&mut sub, false), [2, 0]);
	let b = copy();
	write(&b, 3);
	routes.serve(b.consume());
	let mut sub = sub.with_range(2..4);
	assert_eq!(drain(&mut sub, false), [3]);
	assert!(matches!(
		sub.poll_recv_group(&kio::Waiter::noop()),
		Poll::Ready(Ok(None))
	));
}

/// A kept-out key no copy ever declared anything for is asked of the serving route, here
/// another front: the ask reaches that front's own route, whose skip ends the read.
#[test]
fn a_kept_out_key_is_asked_through_an_inner_front() {
	let routes = Producer::new();
	let front = logical(&routes);
	let a = copy();
	write(&a, 0);
	// A drop is no verdict on the track: another route may still carry the group.
	a.drop_groups(1..2);
	write(&a, 2);
	routes.serve(a.consume());
	let subscription = Subscription::default().with_ranges([track::Range {
		start: track::Start::Time(0),
		end: Some(3),
		..Default::default()
	}]);
	let mut sub = front.consume().subscribe(subscription).now_or_never().unwrap().unwrap();
	assert_eq!(drain(&mut sub, false), [2, 0]);
	let inner_routes = Producer::new();
	let inner = logical(&inner_routes);
	let b = copy();
	write(&b, 3);
	inner_routes.serve(b.consume());
	routes.serve(inner.consume());
	let mut sub = sub.with_range(2..4);
	assert_eq!(drain(&mut sub, false), [3]);
	assert!(sub.poll_recv_group(&fresh()).is_pending(), "1 is owed");
	assert!(asked_for(&b, 1), "{:?}", b.subscription());
	b.skip_groups(1..2);
	assert!(matches!(sub.poll_recv_group(&fresh()), Poll::Ready(Ok(None))));
}

/// As above, with the skip only the start of a gap the reader lacks, declared while the copy
/// that knew it is still held: the reader records it, so it needs no new ask once that copy
/// goes. The rest of the gap, a group the replaced copy dropped, is inside the local floor.
#[kio::test]
async fn a_skip_starting_a_gap_the_local_floor_keeps_out_ends_the_read() {
	let routes = Producer::new();
	let logical = logical(&routes);
	let a = copy();
	write(&a, 0);
	a.skip_groups(1..2);
	a.drop_groups(2..3);
	write(&a, 3);
	routes.serve(a.consume());
	// A live join reaching back to the oldest group, so the reader's budget bounds how long
	// a replaced copy is waited on.
	let subscription = Subscription::default().with_ranges([track::Range {
		start: track::Start::live(Some(HOUR)),
		end: Some(4),
		..Default::default()
	}]);
	let mut sub = logical
		.consume()
		.subscribe(subscription)
		.now_or_never()
		.unwrap()
		.unwrap();
	assert_eq!(drain(&mut sub, false), [3, 0]);
	let b = copy();
	write(&b, 4);
	routes.serve(b.consume());
	let mut sub = sub.with_range(2..5);
	assert_eq!(drain(&mut sub, false), [4]);
	assert!(
		sub.poll_recv_group(&kio::Waiter::noop()).is_pending(),
		"the replaced copy may still deliver 2"
	);
	// Past the grace a late group is waited for, the replaced copy has nothing more and goes.
	kio::clock::sleep(HOUR).await;
	assert!(matches!(sub.poll_recv_group(&fresh()), Poll::Ready(Ok(None))));
	assert!(!asked_for(&b, 1), "{:?}", b.subscription());
}

/// As above, with the kept-out start of the gap skipped in parts: the replaced copy knows
/// one, the serving copy the other, and neither knows it whole. The reader records the run
/// they declare together.
#[kio::test]
async fn a_skip_split_between_a_replaced_and_the_serving_copy_ends_the_read() {
	let routes = Producer::new();
	let logical = logical(&routes);
	let a = copy();
	write(&a, 0);
	a.drop_groups(1..2);
	a.skip_groups(2..3);
	a.drop_groups(3..4);
	write(&a, 4);
	routes.serve(a.consume());
	// A live join reaching back to the oldest group, so the reader's budget bounds how long
	// a replaced copy is waited on.
	let subscription = Subscription::default().with_ranges([track::Range {
		start: track::Start::live(Some(HOUR)),
		end: Some(5),
		..Default::default()
	}]);
	let mut sub = logical
		.consume()
		.subscribe(subscription)
		.now_or_never()
		.unwrap()
		.unwrap();
	assert_eq!(drain(&mut sub, false), [4, 0]);
	let b = copy();
	b.skip_groups(1..2);
	write(&b, 5);
	routes.serve(b.consume());
	let mut sub = sub.with_range(3..6);
	assert_eq!(drain(&mut sub, false), [5]);
	assert!(
		sub.poll_recv_group(&kio::Waiter::noop()).is_pending(),
		"the replaced copy may still deliver 3"
	);
	kio::clock::sleep(HOUR).await;
	assert!(matches!(sub.poll_recv_group(&fresh()), Poll::Ready(Ok(None))));
}

/// A kept-out key that only a copy since let go declared skipped stays skipped: the track
/// keeps the skip, so only the keys that copy dropped are asked of the serving route, and
/// its answer ends the read, as it ends one cursor's.
#[kio::test]
async fn a_kept_out_skip_a_let_go_copy_knew_stays_skipped() {
	let routes = Producer::new();
	let logical = logical(&routes);
	let a = copy();
	write(&a, 0);
	a.drop_groups(1..2);
	a.skip_groups(2..3);
	a.drop_groups(3..5);
	write(&a, 5);
	routes.serve(a.consume());
	let subscription = Subscription::default().with_ranges([track::Range {
		start: track::Start::Time(0),
		end: Some(6),
		..Default::default()
	}]);
	let mut sub = logical
		.consume()
		.subscribe(subscription)
		.now_or_never()
		.unwrap()
		.unwrap();
	assert_eq!(drain(&mut sub, false), [5, 0]);
	let b = copy();
	write(&b, 6);
	routes.serve(b.consume());
	let mut sub = sub.with_range(3..7);
	assert_eq!(drain(&mut sub, false), [6]);
	// History waits on a replaced copy until it has nothing more: its route fails, so it goes,
	// and the new route answers the groups it dropped.
	a.abort(Error::Stream(StreamError::Cancel)).unwrap();
	b.skip_groups(3..5);
	assert!(sub.poll_recv_group(&fresh()).is_pending(), "1 and 2 are owed");
	assert!(asked_for(&b, 1), "{:?}", b.subscription());
	// Only the drop is owed: the let-go copy's skip of 2 is the content's own.
	b.skip_groups(1..2);
	assert!(matches!(sub.poll_recv_group(&fresh()), Poll::Ready(Ok(None))));
}

/// A serving copy that drains cleanly before any group past the cap supersedes what the copy
/// it replaced holds: an unread group there, kept out by the local cap, is waited for a
/// budget from the drain, and the track then ends.
#[kio::test]
async fn a_clean_drain_ends_the_wait_for_a_replaced_copys_unread_group_after_a_budget() {
	let routes = Producer::new();
	let logical = logical(&routes);
	let a = copy();
	write(&a, 0);
	write(&a, 1);
	routes.serve(a.consume());
	let budget = Duration::from_secs(1);
	// Oldest first, so group 1 is left unread.
	let ascending = Subscription::default()
		.with_max(budget)
		.ordered(track::Order::Ascending);
	let mut sub = logical.consume().subscribe(ascending).now_or_never().unwrap().unwrap();
	assert_eq!(recv(&mut sub).start, 0);
	sub.set_range(..1);
	let b = copy();
	routes.serve(b.consume());
	let _b = b.finish().unwrap();
	assert!(sub.poll_recv_group(&fresh()).is_pending(), "group 1 is still unread");
	kio::clock::sleep(2 * budget).await;
	assert!(matches!(sub.poll_recv_group(&fresh()), Poll::Ready(Ok(None))));
}

/// Late groups a replaced copy holds unread, fresh by their own successors there, outlive
/// the serving copy's old arrival above them making the gap below it stale, as they do on
/// one track: a cursor never forgets what it still holds to hand out.
#[kio::test]
async fn a_replaced_copys_unread_late_groups_outlive_the_serving_copys_stale_verdict() {
	for (routed, expire) in [(false, false), (true, false), (true, true)] {
		let routes = Producer::new();
		let logical = logical(&routes);
		let a = copy();
		routes.serve(a.consume());
		let budget = Duration::from_secs(1);
		let mut sub = {
			let consumer = if routed { logical.consume() } else { a.consume() };
			let subscribing = consumer.subscribe(session().with_max(budget));
			subscribing.now_or_never().unwrap().unwrap()
		};
		write(&a, 0);
		write(&a, 5);
		// Held, so the replaced copy stays subscribed.
		let held = recv(&mut sub);
		assert_eq!(drain(&mut sub, false), [0]);
		let b = copy();
		if routed {
			routes.serve(b.consume());
		}
		let serving = if routed { &b } else { &a };
		assert_eq!(drain(&mut sub, false), Vec::<u64>::new());
		// 6 arrives long before the late groups, and the reader looks only once they land:
		// 4 is stale by 5, while 2 and 1 are fresh by 4 and 2.
		write(serving, 6);
		kio::clock::sleep(2 * budget).await;
		for key in [4, 2, 1] {
			write(&a, key);
		}
		drop(held);
		let _ = sub.poll_drop(&fresh());
		if expire {
			// Without a group read, retention ends when the local successors age out.
			kio::clock::sleep(budget).await;
			let _ = sub.poll_drop(&fresh());
			assert!(a.subscription().is_none());
			assert_eq!(drain(&mut sub, false), [6]);
		} else {
			assert_eq!(drain(&mut sub, false), [6, 2, 1], "routed {routed}");
		}
	}
}

/// Late groups that land on a replaced copy only after it expired, so no read of it ever
/// looked at them, stay owed past the serving copy's hand-out to a later widened budget, as
/// one track's arrivals do.
#[kio::test]
async fn a_widened_budget_reads_late_groups_landing_on_an_expired_copy_past_a_hand_out() {
	let ms = Duration::from_millis;
	for routed in [false, true] {
		let routes = Producer::new();
		let logical = logical(&routes);
		let a = copy();
		routes.serve(a.consume());
		let mut sub = {
			let consumer = if routed { logical.consume() } else { a.consume() };
			let subscribing = consumer.subscribe(session().with_max(ms(1000)));
			subscribing.now_or_never().unwrap().unwrap()
		};
		write(&a, 0);
		write(&a, 5);
		// Held, so the replaced copy stays subscribed once it expires.
		let _held = recv(&mut sub);
		assert_eq!(drain(&mut sub, false), [0]);
		let b = copy();
		if routed {
			routes.serve(b.consume());
		}
		let serving = if routed { &b } else { &a };
		write(serving, 6);
		kio::clock::sleep(ms(900)).await;
		assert_eq!(drain(&mut sub, false), [6]);
		// A budget past 6 superseding it, the replaced copy expires and goes unread.
		kio::clock::sleep(ms(1500)).await;
		assert!(sub.poll_recv_group(&fresh()).is_pending());
		for key in [4, 2, 1] {
			write(&a, key);
		}
		write(serving, 7);
		// Newest first, so the late groups are left unread.
		assert_eq!(recv(&mut sub).start, 7, "routed {routed}");
		// Wide enough to read the copy again and keep 2 and 1, not 4: 5 arrived past it.
		sub.update(Subscription::default().with_max(ms(2000))).unwrap();
		assert_eq!(drain(&mut sub, false), [2, 1], "routed {routed}");
	}
}

/// An idle read skips 1, then its copy goes away. Only the new route can
/// deliver it once the budget widens, after its neighbours have folded.
#[kio::test]
async fn a_widening_reopens_a_skip_after_the_route_leaves() {
	for nested in [false, true] {
		let routes = Producer::new();
		let outer = logical(&routes);
		let inner_routes = Producer::new();
		let inner = logical(&inner_routes);
		let a = copy();
		inner_routes.serve(a.consume());
		routes.serve(if nested { inner.consume() } else { a.consume() });
		let mut sub = subscribe_session(&outer, Duration::from_secs(1));
		write(&a, 0);
		assert_eq!(drain(&mut sub, false), [0]);
		write(&a, 1);
		write(&a, 2);
		kio::clock::sleep(Duration::from_millis(1500)).await;
		write(&a, 3);
		assert_eq!(drain(&mut sub, false), [3, 2]);
		a.evict(1);
		let b = received_copy();
		routes.serve(b.consume());
		write(&b, 4);
		assert_eq!(drain(&mut sub, false), [4]);
		a.abort(Error::Stream(StreamError::Cancel)).unwrap();
		kio::clock::sleep(Duration::from_millis(1500)).await;
		write(&b, 5);
		assert_eq!(drain(&mut sub, false), [5]);
		sub.update(Subscription::default().with_max(HOUR)).unwrap();
		assert!(drain(&mut sub, false).is_empty());
		assert!(asked_for(&b, 1), "nested {nested}");
		write(&b, 1);
		assert_eq!(drain(&mut sub, false), [1], "nested {nested}");
	}
}

/// A widened ordered reader on a front (direct or nested) takes back an unreturned stale gap
/// its serving copy gave up under a narrower budget and asks its fill again, while a gap it
/// already returned stays settled across widening and route switches.
#[kio::test]
#[cfg(feature = "async")]
async fn a_widened_front_ordered_reader_asks_stale_give_ups_again() {
	let waiter = kio::Waiter::noop();
	let read = |ordered: &mut track::Ordered| -> Vec<String> {
		let mut items = Vec::new();
		while let Poll::Ready(Ok(Some(item))) = ordered.poll_next_item(&waiter) {
			items.push(match item {
				track::Item::Group(group) => format!("group {}", group.start),
				track::Item::Gap { range, error, .. } => format!("gap {range:?} ({error})"),
			});
		}
		items
	};
	for nested in [false, true] {
		for returned in [false, true] {
			let routes = Producer::new();
			let outer = logical(&routes);
			let inner_routes = Producer::new();
			let inner = logical(&inner_routes);
			let a = received_copy();
			let dynamic_a = a.requests();
			if nested {
				inner_routes.serve(a.consume());
				routes.serve(inner.consume());
			} else {
				routes.serve(a.consume());
			}
			let narrow = Duration::from_secs(1);
			let mut ordered = subscribe(&outer, narrow).ordered();
			write(&a, 0);
			assert_eq!(read(&mut ordered), ["group 0"], "nested={nested} returned={returned}");
			if returned {
				a.skip_groups(1..2);
			}
			a.give_up(2..3, track::Hole::stale(narrow));
			write(&a, 3);
			if returned {
				assert_eq!(
					read(&mut ordered),
					["gap 2..3 (old)", "group 3"],
					"nested={nested} returned={returned}"
				);
			} else {
				assert_eq!(read(&mut ordered), Vec::<String>::new(), "nested={nested}");
				assert!(
					dynamic_a.poll_requested_fill(&waiter).is_pending(),
					"2..3 is settled as stale under narrow budget (nested={nested})"
				);
			}

			ordered.update(Subscription::default().with_max(HOUR)).unwrap();
			if returned {
				let b = received_copy();
				let dynamic_b = b.requests();
				if nested {
					inner_routes.serve(b.consume());
				} else {
					routes.serve(b.consume());
				}
				assert_eq!(
					read(&mut ordered),
					Vec::<String>::new(),
					"returned gap stays settled across switch (nested={nested})"
				);
				assert!(dynamic_a.poll_requested_fill(&waiter).is_pending());
				assert!(dynamic_b.poll_requested_fill(&waiter).is_pending());
				write(&b, 2);
				write(&b, 4);
				assert_eq!(
					read(&mut ordered),
					["group 4"],
					"group 2 is never delivered after its gap was returned (nested={nested})"
				);
			} else {
				a.skip_groups(1..2);
				assert_eq!(
					read(&mut ordered),
					Vec::<String>::new(),
					"group 3 waits while reopened 2..3 is asked again (nested={nested})"
				);
				let Poll::Ready(Ok(Some(fill))) = dynamic_a.poll_requested_fill(&waiter) else {
					panic!("widened budget must ask fill for 2..3 again (nested={nested})");
				};
				assert_eq!(fill.start().group..fill.end(), 2..3, "nested={nested}");
				write(&a, 2);
				assert_eq!(read(&mut ordered), ["group 2", "group 3"], "nested={nested}");
			}
		}
	}
}

/// A widened ordered reader on a front (direct or nested) asks its serving copy's fill again
/// when that copy's own fill aged out as stale under a narrower live join while an earlier
/// history range held the gap buffered.
#[kio::test]
#[cfg(feature = "async")]
async fn a_widened_front_ordered_reader_asks_its_copys_aged_fill_again() {
	let waiter = kio::Waiter::noop();
	let read = |ordered: &mut track::Ordered| -> Vec<String> {
		let mut items = Vec::new();
		while let Poll::Ready(Ok(Some(item))) = ordered.poll_next_item(&waiter) {
			items.push(match item {
				track::Item::Group(group) => format!("group {}", group.start),
				track::Item::Gap { range, error, .. } => format!("gap {range:?} ({error})"),
			});
		}
		items
	};
	for nested in [false, true] {
		let routes = Producer::new();
		let outer = logical(&routes);
		let inner_routes = Producer::new();
		let inner = logical(&inner_routes);
		let a = received_copy();
		let dynamic_a = a.requests();
		if nested {
			inner_routes.serve(a.consume());
			routes.serve(inner.consume());
		} else {
			routes.serve(a.consume());
		}
		let narrow = Duration::from_secs(1);
		let subscription = |max| {
			Subscription::default().with_ranges([
				track::Range::groups(0..2),
				track::Range {
					start: track::Start::Live {
						min: None,
						max: Some(max),
					},
					end: None,
					..Default::default()
				},
			])
		};
		let mut ordered = outer
			.consume()
			.subscribe(subscription(narrow))
			.now_or_never()
			.unwrap()
			.unwrap()
			.ordered();
		write(&a, 0);
		assert_eq!(read(&mut ordered), ["group 0"], "nested={nested}");
		write(&a, 2);
		write(&a, 3);
		a.evict(2);
		assert_eq!(read(&mut ordered), Vec::<String>::new(), "nested={nested}");
		let Poll::Ready(Ok(Some(initial_fill))) = dynamic_a.poll_requested_fill(&waiter) else {
			panic!("fill requested for evicted 2..3 (nested={nested})");
		};
		assert_eq!(initial_fill.start().group..initial_fill.end(), 2..3, "nested={nested}");

		// Age out 2..3 past the live join's narrow budget while 1..2 stays owed by history 0..2.
		elapse(&a, Duration::from_millis(1500));
		assert_eq!(
			read(&mut ordered),
			Vec::<String>::new(),
			"2..3 waits behind owed 1..2 (nested={nested})"
		);
		assert!(
			!initial_fill.is_wanted(2),
			"aged fill for 2..3 must be cancelled before widening (nested={nested})"
		);
		drop(initial_fill);

		ordered.update(subscription(HOUR)).unwrap();
		a.skip_groups(1..2);
		assert_eq!(
			read(&mut ordered),
			Vec::<String>::new(),
			"group 3 waits while widened budget re-asks 2..3 (nested={nested})"
		);
		let Poll::Ready(Ok(Some(reopened))) = dynamic_a.poll_requested_fill(&waiter) else {
			panic!("widened budget must re-ask fill for 2..3 (nested={nested})");
		};
		assert_eq!(reopened.start().group..reopened.end(), 2..3, "nested={nested}");
		write(&a, 2);
		assert_eq!(read(&mut ordered), ["group 2", "group 3"], "nested={nested}");
	}
}

/// Rejudging a queued stale drop that overlaps an unreturned final gap must not delete
/// the final gap waiting in `Ordered::gaps`.
#[kio::test]
#[cfg(feature = "async")]
async fn a_widened_front_rejudge_preserves_an_unreturned_final_gap() {
	let waiter = kio::Waiter::noop();
	let read = |ordered: &mut track::Ordered| -> Vec<String> {
		let mut items = Vec::new();
		while let Poll::Ready(Ok(Some(item))) = ordered.poll_next_item(&waiter) {
			items.push(match item {
				track::Item::Group(group) => format!("group {}", group.start),
				track::Item::Gap { range, error, .. } => format!("gap {range:?} ({error})"),
			});
		}
		items
	};
	let routes = Producer::new();
	let outer = logical(&routes);
	let a = received_copy();
	routes.serve(a.consume());
	let narrow = Duration::from_secs(1);
	let mut ordered = subscribe(&outer, narrow).ordered();
	write(&a, 0);
	assert_eq!(read(&mut ordered), ["group 0"]);

	// Final drop 2..3 waits in Ordered::gaps behind owed 1..2.
	a.drop_groups(2..3);
	assert_eq!(read(&mut ordered), Vec::<String>::new());

	// Switch to copy B which gives up 2..4 as stale(narrow) while copy A still feeds 1..2.
	let b = received_copy();
	routes.serve(b.consume());
	b.give_up(2..4, track::Hole::stale(narrow));
	assert_eq!(read(&mut ordered), Vec::<String>::new());

	// Widening reopens 3..4 from B's queued stale drop, but must preserve final 2..3.
	ordered.update(Subscription::default().with_max(HOUR)).unwrap();
	assert_eq!(read(&mut ordered), Vec::<String>::new());
	a.skip_groups(1..2);
	b.skip_groups(1..2);
	write(&b, 3);
	write(&b, 4);
	assert_eq!(read(&mut ordered), ["gap 2..3 (not found)", "group 3", "group 4"]);
}

/// While a route switch's new copy is still pending (or unresolved), rejudge keeps the track's
/// `max_age` clamp instead of falsely withdrawing a buffered OLD gap and re-asking upstream.
#[kio::test]
#[cfg(feature = "async")]
async fn a_route_switch_keeps_the_tracks_max_age_clamp_while_pending() {
	let waiter = kio::Waiter::noop();
	let read = |ordered: &mut track::Ordered| -> Vec<String> {
		let mut items = Vec::new();
		while let Poll::Ready(Ok(Some(item))) = ordered.poll_next_item(&waiter) {
			items.push(match item {
				track::Item::Group(group) => format!("group {}", group.start),
				track::Item::Gap { range, error, .. } => format!("gap {range:?} ({error})"),
			});
		}
		items
	};
	let max_age = Duration::from_secs(2);
	let info = crate::track::Info::timed().with_max_age(Some(max_age));
	let routes = Producer::new();
	let outer =
		track::RouteRequest::new(Arc::new(broadcast::Info::default()), "video", routes.consume()).accept(info.clone());
	let a = track::Producer::new(Arc::new(broadcast::Info::default()), "video", info.clone());
	a.received();
	let dynamic_a = a.requests();
	routes.serve(a.consume());

	let mut ordered = subscribe(&outer, Duration::from_secs(5)).ordered();
	write(&a, 0);
	assert_eq!(read(&mut ordered), ["group 0"]);
	a.give_up(2..3, track::Hole::stale(max_age));
	assert_eq!(read(&mut ordered), Vec::<String>::new());
	assert!(dynamic_a.poll_requested_fill(&waiter).is_pending());

	// Switch to an unresolved route request (no info yet) so the new copy is Sub::Pending.
	let broadcast_b = crate::broadcast::Producer::new(broadcast::Info::default());
	let request_b = broadcast_b.reserve_track("video").unwrap();
	routes.serve(request_b.consume());
	// Poll while pending: 2..3 must remain clamped by the track's 2s max_age, not withdrawn.
	assert_eq!(read(&mut ordered), Vec::<String>::new());
	let b = request_b.accept(info);
	b.received();
	let dynamic_b = b.requests();
	a.skip_groups(1..2);
	b.skip_groups(1..2);
	write(&b, 3);
	assert_eq!(read(&mut ordered), ["gap 2..3 (old)", "group 3"]);
	assert!(dynamic_a.poll_requested_fill(&waiter).is_pending());
	assert!(dynamic_b.poll_requested_fill(&waiter).is_pending());
}

/// Only the replaced copy holds the finished group at the switch boundary. Its successor
/// across the switch makes it stale for one second's budget but fresh for two.
#[kio::test]
async fn a_widened_budget_recovers_the_switch_boundary() {
	for nested in [false, true] {
		let routes = Producer::new();
		let outer = logical(&routes);
		let inner_routes = Producer::new();
		let inner = logical(&inner_routes);
		let a = copy();
		if nested {
			inner_routes.serve(a.consume());
			routes.serve(inner.consume());
		} else {
			routes.serve(a.consume());
		}
		let mut sub = subscribe_session(&outer, Duration::from_secs(1));
		write(&a, 0);
		let held = recv(&mut sub);
		assert_eq!(held.start, 0);
		if !nested {
			drop(held);
		}
		write(&a, 1);

		let b = copy();
		routes.serve(b.consume());
		write(&b, 2);
		assert_eq!(recv(&mut sub).start, 2);
		kio::clock::sleep(Duration::from_millis(1500)).await;
		write(&b, 3);
		assert_eq!(recv(&mut sub).start, 3);
		if nested {
			// The lease keeps the copy while an idle read skips 1. Once 2 goes stale too,
			// handing out 4 must still leave the gap at 1 open for a wider budget.
			assert!(sub.poll_recv_group(&kio::Waiter::noop()).is_pending());
			kio::clock::sleep(Duration::from_millis(1100)).await;
			write(&b, 4);
			assert_eq!(drain(&mut sub, false), [4]);
		}
		let wider = Duration::from_secs(if nested { 3 } else { 2 });
		sub.update(Subscription::default().with_max(wider)).unwrap();
		assert_eq!(drain(&mut sub, false), [1], "nested {nested}");
	}
}

/// A replaced copy's unread late groups stay owed while it is past the reader's budget, so a
/// later widened budget still reads them though the serving copy handed out groups meanwhile,
/// as one track's skipped groups stay owed to a wider budget.
#[kio::test]
async fn a_widened_budget_reads_an_expired_copys_groups_past_a_hand_out() {
	let ms = Duration::from_millis;
	for routed in [false, true] {
		let routes = Producer::new();
		let logical = logical(&routes);
		let a = copy();
		routes.serve(a.consume());
		let mut sub = {
			let consumer = if routed { logical.consume() } else { a.consume() };
			let subscribing = consumer.subscribe(session().with_max(ms(1000)));
			subscribing.now_or_never().unwrap().unwrap()
		};
		write(&a, 0);
		write(&a, 5);
		// Held, so the replaced copy stays subscribed once it expires.
		let _held = recv(&mut sub);
		assert_eq!(drain(&mut sub, false), [0]);
		let b = copy();
		if routed {
			routes.serve(b.consume());
		}
		let serving = if routed { &b } else { &a };
		write(serving, 6);
		kio::clock::sleep(ms(900)).await;
		assert_eq!(drain(&mut sub, false), [6]);
		kio::clock::sleep(ms(50)).await;
		for key in [4, 2, 1] {
			write(&a, key);
		}
		write(serving, 7);
		// Newest first, so the late groups are left unread.
		assert_eq!(recv(&mut sub).start, 7, "routed {routed}");
		// The replaced copy expires, and 2 and 1 go stale by 4 under the reader's budget.
		kio::clock::sleep(ms(1450)).await;
		write(serving, 8);
		assert_eq!(drain(&mut sub, false), [8], "routed {routed}");
		// Wide enough to read the copy again and keep 2 and 1, not 4: 5 arrived past it.
		sub.update(Subscription::default().with_max(ms(2000))).unwrap();
		assert_eq!(drain(&mut sub, false), [2, 1], "routed {routed}");
	}
}

/// A leased copy's unread group stops holding back the fold once its track's max age bound
/// passed, as no widened budget reads it then: the reader's record of the serving route's
/// later gaps stays compact however long the lease lasts. So it does when the copy is an
/// inner front serving that track.
#[kio::test]
async fn an_expired_copy_past_its_max_age_bound_holds_back_no_gap() {
	let ms = Duration::from_millis;
	for nested in [false, true] {
		let routes = Producer::new();
		let logical = logical(&routes);
		let info = crate::track::Info::timed().with_max_age(ms(2000));
		let a = track::Producer::new(Arc::new(broadcast::Info::default()), "video", info);
		let inner_routes = Producer::new();
		let inner = self::logical(&inner_routes);
		if nested {
			inner_routes.serve(a.consume());
			routes.serve(inner.consume());
		} else {
			routes.serve(a.consume());
		}
		let mut sub = subscribe_session(&logical, ms(1000));
		write(&a, 0);
		write(&a, 5);
		// Held, so the replaced copy stays subscribed once it expires.
		let _held = recv(&mut sub);
		assert_eq!(drain(&mut sub, false), [0]);
		let b = copy();
		routes.serve(b.consume());
		write(&b, 6);
		kio::clock::sleep(ms(900)).await;
		assert_eq!(drain(&mut sub, false), [6]);
		kio::clock::sleep(ms(50)).await;
		for key in [4, 2, 1] {
			write(&a, key);
		}
		write(&b, 7);
		// Newest first, so the late groups are left unread.
		assert_eq!(recv(&mut sub).start, 7);
		for key in (9..40).step_by(2) {
			kio::clock::sleep(ms(1100)).await;
			write(&b, key);
			assert_eq!(drain(&mut sub, false), [key], "nested {nested}");
		}
		// No more than after the first of them, however long the lease lasts.
		assert_eq!(sub.delivered_runs(), 3, "nested {nested}");
	}
}

/// A leased old copy can leave its unread boundary group open forever. The serving copy's
/// publisher max age still expires that group, so sparse groups on the new route keep the record
/// compact instead of retaining one run per group.
#[kio::test]
async fn an_open_leased_boundary_group_does_not_pin_sparse_folding() {
	let ms = Duration::from_millis;
	for nested in [false, true] {
		for widen in [false, true] {
			let routes = Producer::new();
			let logical = logical(&routes);
			let a = track::Producer::new(
				Arc::new(broadcast::Info::default()),
				"video",
				crate::track::Info::timed().with_max_age(ms(2000)),
			);
			let b = track::Producer::new(
				Arc::new(broadcast::Info::default()),
				"video",
				crate::track::Info::timed().with_max_age(ms(2000)),
			);
			let inner_routes = Producer::new();
			let inner = self::logical(&inner_routes);
			if nested {
				inner_routes.serve(a.consume());
				routes.serve(inner.consume());
			} else {
				routes.serve(a.consume());
			}
			write(&a, 0);
			let mut sub = subscribe_session(&logical, ms(1000));
			let _held = recv(&mut sub);
			let mut open = a.create_empty(group::Info { start: 1 }).unwrap();
			open.write_frame(Frame::new(ts(1), b"x".as_ref())).unwrap();
			routes.serve(b.consume());
			write(&b, 2);
			write(&b, 3);
			assert_eq!(recv(&mut sub).start, 3, "nested {nested}");
			assert_eq!(recv(&mut sub).start, 2, "nested {nested}");
			// Group 1 is now idle on A and is skipped under the one-second reader budget.
			kio::clock::sleep(ms(1100)).await;
			assert!(drain(&mut sub, false).is_empty(), "nested {nested}");
			if widen {
				// Widen before B's two-second max age expires. The leased copy must still reoffer group 1.
				sub.update(Subscription::default().with_max(ms(2000))).unwrap();
				assert_eq!(drain(&mut sub, false), [1], "nested {nested}");
			}
			for key in (5..2000).step_by(17) {
				kio::clock::sleep(ms(1100)).await;
				write(&b, key);
				assert_eq!(drain(&mut sub, false), [key], "nested {nested}");
			}
			assert!(
				sub.delivered_runs() <= if widen { 4 } else { 3 },
				"nested {nested}, widen {widen}: {} runs",
				sub.delivered_runs()
			);
		}
	}
}

/// An expired copy's unread group still fresh by its own successor at the track's max age
/// stays owed, so a budget widened past that age reads it, while one stale even at that age
/// is forgotten. So it does when the copy is an inner front serving that track.
#[kio::test]
async fn a_widened_budget_reads_an_expired_copys_group_fresh_at_its_max_age() {
	let ms = Duration::from_millis;
	for nested in [false, true] {
		let routes = Producer::new();
		let logical = logical(&routes);
		let info = crate::track::Info::timed().with_max_age(ms(2000));
		let a = track::Producer::new(Arc::new(broadcast::Info::default()), "video", info);
		let inner_routes = Producer::new();
		let inner = self::logical(&inner_routes);
		if nested {
			inner_routes.serve(a.consume());
			routes.serve(inner.consume());
		} else {
			routes.serve(a.consume());
		}
		let mut sub = subscribe_session(&logical, ms(1000));
		write(&a, 0);
		write(&a, 5);
		// Held, so the replaced copy stays subscribed once it expires.
		let _held = recv(&mut sub);
		assert_eq!(drain(&mut sub, false), [0]);
		let b = copy();
		routes.serve(b.consume());
		write(&b, 6);
		assert_eq!(drain(&mut sub, false), [6]);
		kio::clock::sleep(ms(900)).await;
		// 3 lands with its successor 4, while 4's successor 5 landed long before.
		write(&a, 3);
		write(&a, 4);
		write(&b, 7);
		// Newest first, so the late groups are left unread.
		assert_eq!(recv(&mut sub).start, 7);
		// The replaced copy expires, past the track's max age since it was replaced.
		kio::clock::sleep(ms(1200)).await;
		write(&b, 8);
		assert_eq!(drain(&mut sub, false), [8]);
		// Wider than the max age, which still keeps 3 fresh by 4, but not 4 by 5.
		sub.update(Subscription::default().with_max(ms(3000))).unwrap();
		assert_eq!(drain(&mut sub, false), [3], "nested {nested}");
	}
}

/// A key the local floor keeps out right above a backfill that ends there is asked of the
/// serving route from that key: the backfill, with nothing left it was asked for, goes
/// rather than being widened from its own lower floor.
#[kio::test]
async fn a_kept_out_key_above_a_finished_backfill_is_asked_from_itself() {
	let routes = Producer::new();
	let logical = logical(&routes);
	let a = copy();
	write(&a, 0);
	write(&a, 3);
	routes.serve(a.consume());
	// A live join reaching back to the oldest group, so the reader's budget bounds how long
	// a backfill is waited on.
	let subscription = Subscription::default().with_ranges([track::Range {
		start: track::Start::live(Some(HOUR)),
		end: Some(9),
		..Default::default()
	}]);
	let mut sub = logical
		.consume()
		.subscribe(subscription)
		.now_or_never()
		.unwrap()
		.unwrap();
	assert_eq!(drain(&mut sub, false), [3, 0]);
	let mut sub = sub.with_range(2..);
	let b = copy();
	b.skip_groups(1..2);
	write(&b, 4);
	routes.serve(b.consume());
	assert_eq!(drain(&mut sub, false), [4]);
	assert!(asked_for(&b, 2), "{:?}", b.subscription());
	// The switch's backfill of 2 goes unanswered past the budget.
	kio::clock::sleep(2 * HOUR).await;
	assert!(sub.poll_recv_group(&fresh()).is_pending(), "2 is owed");
	assert!(!asked_for(&b, 2), "{:?}", b.subscription());
	// Lowered, the floor asks for 1, which the route skipped; raised before the read looks
	// again, it keeps 2 out.
	let sub = sub.with_range(1..);
	assert!(asked_for(&b, 1), "{:?}", b.subscription());
	let mut sub = sub.with_range(3..);
	assert!(sub.poll_recv_group(&fresh()).is_pending(), "2 is owed");
	assert!(asked_for(&b, 2), "{:?}", b.subscription());
	assert!(!asked_for(&b, 1), "{:?}", b.subscription());
}

/// An unbounded reader asks the serving route for no key its local floor keeps out, so a
/// backfill that delivered the rest of what it was asked for goes, though it was asked from
/// below that floor.
#[test]
fn an_unbounded_read_keeps_no_backfill_for_a_kept_out_key() {
	let routes = Producer::new();
	let logical = logical(&routes);
	let a = copy();
	write(&a, 0);
	a.drop_groups(1..2);
	write(&a, 3);
	routes.serve(a.consume());
	let mut sub = subscribe(&logical, HOUR);
	assert_eq!(drain(&mut sub, false), [3, 0]);
	let b = copy();
	write(&b, 4);
	routes.serve(b.consume());
	assert_eq!(drain(&mut sub, false), [4]);
	assert!(asked_for(&b, 1), "{:?}", b.subscription());
	let mut sub = sub.with_range(2..);
	b.drop_groups(1..2);
	write(&b, 2);
	assert_eq!(drain(&mut sub, false), [2]);
	assert!(!asked_for(&b, 2), "{:?}", b.subscription());
}

/// A kept-out key is asked of the serving route alone: a copy of another route, though it
/// was asked for that key and stays for a group still read from it, is not asked to fill it.
#[kio::test]
async fn a_kept_out_key_is_asked_of_no_replaced_route() {
	let routes = Producer::new();
	let logical = logical(&routes);
	let a = copy();
	for key in [0, 1, 2] {
		write(&a, key);
	}
	routes.serve(a.consume());
	let mut sub = subscribe_until(&logical, 9);
	assert_eq!(drain(&mut sub, false), [2, 1, 0]);
	// Asked from 2, it never gets 3.
	let b = received_copy();
	let b_fills = b.requests();
	routes.serve(b.consume());
	write(&b, 4);
	let held = recv(&mut sub);
	assert_eq!(held.start, 4);
	let c = received_copy();
	routes.serve(c.consume());
	write(&c, 5);
	let mut sub = sub.with_range(4..10);
	assert_eq!(drain(&mut sub, false), [5]);
	assert!(asked_for(&c, 3), "{:?}", c.subscription());
	// Past the grace, the asked copy asks its own fills, and nothing asks b's.
	kio::clock::sleep(HOUR).await;
	assert!(sub.poll_recv_group(&fresh()).is_pending(), "3 is owed");
	assert!(b_fills.poll_requested_fill(&fresh()).is_pending());
	drop(held);
}

/// A kept-out key the asked copy's track forgot it was told is skipped, once the pool's expiry
/// window passed, is asked of that copy's fills: the route answered it once and will not
/// again unasked, and the copy kept for the ask would otherwise stand for an answer it lost.
#[kio::test]
async fn a_kept_out_skip_the_asked_copy_forgot_is_asked_again() {
	let routes = Producer::new();
	let logical = logical(&routes);
	let a = copy();
	write(&a, 0);
	a.drop_groups(1..5);
	write(&a, 5);
	routes.serve(a.consume());
	let subscription = Subscription::default().with_ranges([track::Range {
		start: track::Start::Time(0),
		end: Some(6),
		..Default::default()
	}]);
	let mut sub = logical
		.consume()
		.subscribe(subscription)
		.now_or_never()
		.unwrap()
		.unwrap();
	assert_eq!(drain(&mut sub, false), [5, 0]);
	let pool = crate::cache::Pool::new(crate::cache::Config::default().with_expiry(Duration::from_secs(10)));
	let b = track::Producer::new(
		Arc::new(broadcast::Info {
			pool: pool.clone(),
			..Default::default()
		}),
		"video",
		crate::track::Info::timed(),
	);
	b.received();
	let dynamic = b.requests();
	write(&b, 6);
	routes.serve(b.consume());
	let mut sub = sub.with_range(5..7);
	assert_eq!(drain(&mut sub, false), [6]);
	kio::clock::sleep(HOUR).await;
	assert!(sub.poll_recv_group(&fresh()).is_pending(), "1 to 4 are owed");
	assert!(asked_for(&b, 1), "{:?}", b.subscription());
	// Past the grace, what the route has not answered is asked of a fill too: the copy's
	// own miss of 5, which no budget makes stale, and the kept-out 1 to 4.
	let Poll::Ready(Ok(Some(missed))) = dynamic.poll_requested_fill(&fresh()) else {
		panic!("the copy's miss is asked of its fills");
	};
	assert_eq!(missed.start().group..missed.end(), 5..6);
	drop(missed);
	write(&b, 5);
	let Poll::Ready(Ok(Some(overdue))) = dynamic.poll_requested_fill(&fresh()) else {
		panic!("the overdue keys are asked of the copy's fills");
	};
	assert_eq!(overdue.start().group..overdue.end(), 1..5);
	// The upstream answers part of it, and the fill stays out for the rest.
	b.skip_groups(3..5);
	assert!(sub.poll_recv_group(&fresh()).is_pending(), "1 and 2 are owed");

	pool.step(Duration::from_secs(60));
	pool.sweep();
	b.skip_groups(1..3);
	drop(overdue);
	assert!(sub.poll_recv_group(&fresh()).is_pending(), "3 and 4 were forgotten");
	let Poll::Ready(Ok(Some(fill))) = dynamic.poll_requested_fill(&fresh()) else {
		panic!("the forgotten skip is asked of the copy's fills");
	};
	assert_eq!(fill.start().group..fill.end(), 3..5);
	b.skip_groups(3..5);
	assert!(matches!(sub.poll_recv_group(&fresh()), Poll::Ready(Ok(None))));
}

/// A single kept-out key the asked copy's track forgot, which its fill (a one-group FETCH on a
/// session) refuses, is given up as on one cursor, so the resumed read ends. An asked copy that
/// is another front's logical track asks its own serving copy and passes back what it gave up.
#[kio::test]
async fn a_forgotten_kept_out_key_a_fill_refused_ends_the_resumed_read() {
	for nested in [false, true] {
		let routes = Producer::new();
		let logical = logical(&routes);
		let mut fronts = Vec::new();
		let mut serve = |copy: &track::Producer| match nested {
			false => routes.serve(copy.consume()),
			true => {
				let inner_routes = Producer::new();
				let inner = self::logical(&inner_routes);
				inner_routes.serve(copy.consume());
				routes.serve(inner.consume());
				fronts.push((inner_routes, inner));
			}
		};
		let a = copy();
		write(&a, 0);
		a.drop_groups(1..5);
		write(&a, 5);
		serve(&a);
		let subscription = Subscription::default().with_ranges([track::Range {
			start: track::Start::Time(0),
			end: Some(6),
			..Default::default()
		}]);
		let mut sub = logical
			.consume()
			.subscribe(subscription)
			.now_or_never()
			.unwrap()
			.unwrap();
		assert_eq!(drain(&mut sub, false), [5, 0]);
		let pool = crate::cache::Pool::new(crate::cache::Config::default().with_expiry(Duration::from_secs(10)));
		let b = track::Producer::new(
			Arc::new(broadcast::Info {
				pool: pool.clone(),
				..Default::default()
			}),
			"video",
			crate::track::Info::timed(),
		);
		b.received();
		let dynamic = b.requests();
		write(&b, 6);
		write(&b, 5);
		serve(&b);
		let mut sub = sub.with_range(5..7);
		assert_eq!(drain(&mut sub, false), [6]);
		kio::clock::sleep(HOUR).await;
		assert!(
			sub.poll_recv_group(&fresh()).is_pending(),
			"nested={nested}: 1 to 4 are owed"
		);
		let Poll::Ready(Ok(Some(overdue))) = dynamic.poll_requested_fill(&fresh()) else {
			panic!("nested={nested}: the overdue keys are asked of the copy's fills");
		};
		assert_eq!(overdue.start().group..overdue.end(), 1..5);
		b.skip_groups(4..5);
		assert!(
			sub.poll_recv_group(&fresh()).is_pending(),
			"nested={nested}: 1 to 3 are owed"
		);

		pool.step(Duration::from_secs(60));
		pool.sweep();
		b.skip_groups(1..4);
		drop(overdue);
		assert!(
			sub.poll_recv_group(&fresh()).is_pending(),
			"nested={nested}: 4 was forgotten"
		);
		let Poll::Ready(Ok(Some(fill))) = dynamic.poll_requested_fill(&fresh()) else {
			panic!("nested={nested}: the forgotten key is asked of the copy's fills");
		};
		assert_eq!(fill.start().group..fill.end(), 4..5);
		fill.reject_groups(4..5, Error::Stream(StreamError::NotFound));
		let res = sub
			.poll_recv_group(&fresh())
			.map(|res| res.map(|group| group.map(|group| group.start)));
		assert!(matches!(res, Poll::Ready(Ok(None))), "nested={nested}: {res:?}");
	}
}

/// A kept-out key the serving route answers with a group stays owed, as on one cursor, and is
/// asked once: the copy asked for it stays, so the read waits without asking again, and a
/// floor lowered under it hands that group out.
#[test]
fn a_kept_out_group_is_asked_once_and_stays_owed() {
	let routes = Producer::new();
	let logical = logical(&routes);
	let a = copy();
	write(&a, 0);
	a.drop_groups(1..2);
	write(&a, 2);
	routes.serve(a.consume());
	let subscription = Subscription::default().with_ranges([track::Range {
		start: track::Start::Time(0),
		end: Some(3),
		..Default::default()
	}]);
	let mut sub = logical
		.consume()
		.subscribe(subscription)
		.now_or_never()
		.unwrap()
		.unwrap();
	assert_eq!(drain(&mut sub, false), [2, 0]);
	let b = copy();
	write(&b, 3);
	routes.serve(b.consume());
	let mut sub = sub.with_range(2..4);
	assert_eq!(drain(&mut sub, false), [3]);
	assert!(sub.poll_recv_group(&fresh()).is_pending(), "1 is owed");
	assert!(asked_for(&b, 1), "{:?}", b.subscription());
	// The copy asked, by its own lease, which goes with it.
	let asked = {
		let readers = routes.readers.lock().unwrap();
		let reader = readers.iter().find_map(Weak::upgrade).unwrap();
		let reader = reader.lock().unwrap();
		let b = b.consume();
		let asked = reader
			.copies
			.iter()
			.find(|copy| copy.replaced && copy.track.same_channel(&b));
		Arc::downgrade(&asked.expect("a copy asked").lease)
	};
	write(&b, 1);
	for _ in 0..4 {
		assert!(sub.poll_recv_group(&fresh()).is_pending(), "1 is owed");
		assert!(asked.strong_count() > 0, "asked once");
	}
	let mut sub = sub.with_range(1..4);
	assert_eq!(drain(&mut sub, false), [1]);
	assert!(matches!(sub.poll_recv_group(&fresh()), Poll::Ready(Ok(None))));
}

/// A window moved down again and again, each time over a key the local floor keeps out,
/// keeps one copy asked of the serving route past the budget, not one a move.
#[kio::test]
async fn a_window_moved_down_under_the_local_floor_keeps_one_ask() {
	let routes = Producer::new();
	let logical = logical(&routes);
	let a = copy();
	write(&a, 10);
	write(&a, 11);
	routes.serve(a.consume());
	let window = |start| Subscription::default().with_range(start..14);
	let mut sub = logical.consume().subscribe(window(10)).now_or_never().unwrap().unwrap();
	assert_eq!(drain(&mut sub, false), [11, 10]);
	let b = copy();
	write(&b, 12);
	routes.serve(b.consume());
	let mut sub = sub.with_range(10..13);
	assert_eq!(drain(&mut sub, false), [12]);
	for start in (0..10).rev() {
		// The route gets the group first, so the window's new start places there, kept out.
		write(&b, start);
		sub.update(window(start)).unwrap();
		assert!(sub.poll_recv_group(&fresh()).is_pending(), "{start} is owed");
	}
	kio::clock::sleep(HOUR).await;
	assert!(sub.poll_recv_group(&fresh()).is_pending(), "0 to 9 are owed");
	assert!(asked_for(&b, 0), "{:?}", b.subscription());
	let readers = routes.readers.lock().unwrap();
	let reader = readers.iter().find_map(Weak::upgrade).unwrap();
	let reader = reader.lock().unwrap();
	let b = b.consume();
	let asked = (reader.copies.iter())
		.filter(|copy| copy.replaced && copy.track.same_channel(&b))
		.count();
	assert_eq!(asked, 1);
}

/// A skip declared late on a replaced copy kept only for a group still read from it wakes
/// the read, though that copy is past its budget and no longer polled for groups.
#[kio::test]
async fn a_late_skip_on_a_kept_copy_wakes_the_read() {
	let routes = Producer::new();
	let logical = logical(&routes);
	let a = copy();
	write(&a, 0);
	a.drop_groups(1..2);
	a.drop_groups(3..5);
	let mut open = a.create_empty(group::Info { start: 5 }).unwrap();
	open.write_frame(Frame::new(ts(5), b"x".as_ref())).unwrap();
	routes.serve(a.consume());
	// A live join reaching back to the oldest group, so the reader's budget bounds how long
	// a replaced copy is waited on.
	let subscription = Subscription::default().with_ranges([track::Range {
		start: track::Start::live(Some(HOUR)),
		end: Some(6),
		..Default::default()
	}]);
	let mut sub = logical
		.consume()
		.subscribe(subscription)
		.now_or_never()
		.unwrap()
		.unwrap();
	let reading = recv(&mut sub);
	assert_eq!(reading.start, 5);
	assert_eq!(recv(&mut sub).start, 0);
	let b = copy();
	// The route answers fills, so its copy never gives 2 up as unfillable.
	let _requests = b.requests();
	b.skip_groups(1..2);
	write(&b, 6);
	routes.serve(b.consume());
	let mut sub = sub.with_range(3..7);
	assert_eq!(drain(&mut sub, false), [6]);
	kio::clock::sleep(HOUR).await;
	// 6 has superseded 2 for its whole budget. A closer successor starts 2's clock over.
	write(&b, 3);
	assert_eq!(drain(&mut sub, false), [3]);
	let wake = Arc::new(Wake::default());
	let waiter = kio::Waiter::new(wake.clone().into());
	assert!(sub.poll_recv_group(&waiter).is_pending(), "2 is still owed");
	wake.0.store(false, std::sync::atomic::Ordering::Relaxed);
	a.skip_groups(2..3);
	assert!(
		wake.0.load(std::sync::atomic::Ordering::Relaxed),
		"the skip wakes the read"
	);
	assert!(matches!(sub.poll_recv_group(&waiter), Poll::Ready(Ok(None))));
	drop(reading);
}

/// A skip known to a route an inner front replaced still ends the read once the outer front
/// switches away from the inner one too: from what the reader recorded, or else from the
/// outer front's serving route, asked again.
#[kio::test]
async fn a_skip_behind_an_inner_switch_ends_the_read() {
	let routes = Producer::new();
	let front = logical(&routes);
	let inner_routes = Producer::new();
	let inner = logical(&inner_routes);
	let a = copy();
	write(&a, 0);
	a.skip_groups(1..2);
	write(&a, 2);
	inner_routes.serve(a.consume());
	routes.serve(inner.consume());
	let subscription = Subscription::default()
		.with_ranges([track::Range {
			start: track::Start::Time(0),
			end: Some(4),
			..Default::default()
		}])
		.with_max(HOUR);
	let mut sub = front.consume().subscribe(subscription).now_or_never().unwrap().unwrap();
	assert_eq!(drain(&mut sub, false), [2, 0]);
	let b = copy();
	write(&b, 3);
	inner_routes.serve(b.consume());
	assert_eq!(drain(&mut sub, false), [3]);
	let c = copy();
	write(&c, 4);
	routes.serve(c.consume());
	let mut sub = sub.with_range(2..5);
	assert_eq!(drain(&mut sub, false), [4]);
	kio::clock::sleep(HOUR).await;
	// The route's answer, for a reader that asks.
	c.skip_groups(1..2);
	assert!(matches!(sub.poll_recv_group(&fresh()), Poll::Ready(Ok(None))));
}

/// On one route, a group of the window that the local floor keeps out and the publisher
/// skipped is the serving copy's to account for: the read ends once the rest is read.
#[test]
fn a_skip_under_the_local_floor_ends_a_single_route_read() {
	let routes = Producer::new();
	let logical = logical(&routes);
	let a = copy();
	a.skip_groups(0..1);
	write(&a, 1);
	write(&a, 2);
	routes.serve(a.consume());
	let subscription = Subscription::default()
		.with_ranges([track::Range {
			start: track::Start::Time(0),
			end: Some(2),
			..Default::default()
		}])
		.with_max(HOUR);
	let mut sub = logical
		.consume()
		.subscribe(subscription)
		.now_or_never()
		.unwrap()
		.unwrap()
		.with_range(1..3);
	assert_eq!(drain(&mut sub, false), [2, 1]);
	assert!(matches!(
		sub.poll_recv_group(&kio::Waiter::noop()),
		Poll::Ready(Ok(None))
	));
}

/// With overlapping ranges, a group the publisher skipped above the serving copy's resume
/// point is accounted for through either range, wherever an earlier copy placed the other.
#[test]
fn a_skip_between_overlapping_placements_ends_the_read() {
	let routes = Producer::new();
	let logical = logical(&routes);
	let a = copy();
	a.skip_groups(0..6);
	write(&a, 6);
	routes.serve(a.consume());
	let subscription = Subscription::default()
		.with_ranges([
			track::Range {
				start: track::Start::Time(8),
				end: Some(8),
				..Default::default()
			},
			track::Range {
				start: track::Start::Time(0),
				end: Some(8),
				..Default::default()
			},
		])
		.with_max(HOUR);
	let mut sub = logical
		.consume()
		.subscribe(subscription)
		.now_or_never()
		.unwrap()
		.unwrap();
	assert_eq!(drain(&mut sub, false), [6]);
	let b = copy();
	b.skip_groups(0..6);
	routes.serve(b.consume());
	assert_eq!(drain(&mut sub, false), Vec::<u64>::new());
	b.skip_groups(7..8);
	write(&b, 8);
	write(&b, 9);
	assert_eq!(drain(&mut sub, false), [8]);
	assert!(matches!(
		sub.poll_recv_group(&kio::Waiter::noop()),
		Poll::Ready(Ok(None))
	));
}

/// A front reader reaching back to the oldest group of a sparse-key track, as a viewer
/// joining a relay does, never settles the keys below the first group it read. Once the
/// pool shrinks under the gaps its publisher reported, it folds what it settled from
/// there, rather than end with [`Error::Lagged`].
#[test]
#[cfg(feature = "async")]
fn a_reader_folds_from_the_oldest_group_it_read() {
	const BASE: u64 = 1_000_000;
	const GAP: u64 = 100;
	let pool = crate::cache::Pool::new(crate::cache::Config::default().with_capacity(1 << 30));
	let broadcast = Arc::new(broadcast::Info {
		pool: pool.clone(),
		..Default::default()
	});
	let routes = Producer::new();
	let logical =
		track::RouteRequest::new(broadcast.clone(), "audio", routes.consume()).accept(crate::track::Info::timed());
	let a = track::Producer::new(broadcast, "audio", crate::track::Info::timed());
	routes.serve(a.consume());
	let mut sub = None;
	let mut read = |i: u64, size: usize| {
		let key = BASE + i * GAP;
		let mut group = a.create_empty(group::Info { start: key }).unwrap();
		group.write_frame(Frame::new(ts(key), vec![0u8; size])).unwrap();
		group.finish().unwrap();
		let sub = sub.get_or_insert_with(|| subscribe(&logical, HOUR));
		match sub.poll_recv_group(&kio::Waiter::noop()) {
			Poll::Ready(Ok(Some(group))) => assert_eq!(group.start, key),
			res => panic!(
				"the reader runs on at {key}: {:?}",
				res.map(|res| res.map(|group| group.map(|group| group.start)))
			),
		}
		// What a wire publisher tells its peer of the keys between groups.
		sub.record_mut()
			.tell(key + 1..key + GAP, crate::model::record::Report::Final);
	};
	for i in 0..1000 {
		read(i, 1);
	}
	pool.resize(64 * 1024);
	for i in 1000..1064 {
		read(i, 16 * 1024);
	}
	assert!(
		sub.as_ref().unwrap().record().runs() < 500,
		"pool pressure on a routed logical track must reach owe_readers and fold the record (left {} runs)",
		sub.as_ref().unwrap().record().runs(),
	);
}

/// A group a front's reader handed out and then gave back unread, as a publisher's group
/// that gave way for credit is, is reported again once it goes stale: the copy that settled
/// it on hand-out takes that back too.
#[test]
#[cfg(feature = "async")]
fn a_group_given_back_and_gone_stale_is_reported() {
	let (pool, _routes, source, mut sub) = front_reader();
	let waiter = kio::Waiter::noop();
	// A publisher polls drops before it serves, so the copy tracks them.
	assert!(sub.poll_drop(&waiter).is_pending());
	let _first = source.create_group(Frame::new(ts(0), &b"x"[..])).unwrap();
	assert!(matches!(sub.poll_recv_group(&waiter), Poll::Ready(Ok(Some(g))) if g.start == 0));
	// As the publisher's `give_way` does.
	sub.record_mut().untell(0..1);
	sub.give_back(0);

	// A group landing well past the budget convicts group 0.
	let _second = source.create_group(Frame::new(ts(5_000), &b"x"[..])).unwrap();
	pool.step(Duration::from_secs(5));
	assert!(matches!(sub.poll_recv_group(&waiter), Poll::Ready(Ok(Some(g))) if g.start == 5_000));
	let mut dropped = Vec::new();
	while let Poll::Ready((run, hole)) = sub.poll_drop(&waiter) {
		dropped.push((run, hole.stale_budget().is_some()));
	}
	assert!(
		dropped.iter().any(|(run, stale)| *stale && run.contains(&0)),
		"group 0 is reported stale: {dropped:?}"
	);
}

/// A group a front's publisher holds while it waits for stream credit stays out of its
/// copies' folds under a debt too, so giving it back can still untell it there.
#[test]
#[cfg(feature = "async")]
fn a_held_group_stays_above_the_copies_folds() {
	let (pool, _routes, source, mut sub) = front_reader();
	let waiter = kio::Waiter::noop();
	assert!(sub.poll_drop(&waiter).is_pending());
	let _first = source.create_group(Frame::new(ts(0), &b"x"[..])).unwrap();
	assert!(matches!(sub.poll_recv_group(&waiter), Poll::Ready(Ok(Some(g))) if g.start == 0));
	sub.hold(Some(0));
	// The pool runs short, and drop polls settle the records under the debt.
	// The groups the debt evicts unread are named dropped, never the held one.
	pool.resize(1);
	let mut groups = Vec::new();
	for key in 1..4 {
		groups.push(source.create_group(Frame::new(ts(key), vec![0u8; 4096])).unwrap());
		while let Poll::Ready((dropped, _)) = sub.poll_drop(&waiter) {
			assert!(!dropped.contains(&0), "{key}: {dropped:?}");
		}
	}
	assert!(
		!sub.resumed().copy_folded(0),
		"the held group stays above the copy's fold"
	);
}

/// A pending time start protects the last known group that may contain its time, including after
/// a newer group arrives beyond that time.
#[test]
#[cfg(feature = "async")]
fn a_pending_history_start_keeps_its_known_time_floor() {
	let (pool, _routes, source, mut sub) = front_reader();
	source.anchored();
	let ranges = session().with_ranges([
		track::Range {
			start: track::Start::Live {
				min: None,
				max: Some(Duration::from_secs(1)),
			},
			..Default::default()
		},
		track::Range {
			start: track::Start::Time(6700),
			..Default::default()
		},
	]);
	sub.update(ranges).unwrap();
	for key in [0, 6000] {
		write(&source, key);
	}
	assert!(
		!sub.resumed().reader().window().resolved_by_key().contains_key(&1),
		"the history time remains unresolved until its wire placement"
	);
	let budget = sub.resumed().reader().gap_budget();
	assert_eq!(budget.at(0), Duration::from_secs(1));
	assert_eq!(budget.at(2000), Duration::from_secs(1));
	assert_eq!(budget.at(6000), Duration::MAX);

	pool.step(Duration::from_secs(1));
	write(&source, 8000);
	let budget = sub.resumed().reader().gap_budget();
	assert_eq!(budget.at(2000), Duration::from_secs(1));
	assert_eq!(budget.at(6000), Duration::MAX);
	assert_eq!(budget.at(8000), Duration::MAX);
	let mut drops = Vec::new();
	while let Poll::Ready((run, _)) = sub.poll_drop(&kio::Waiter::noop()) {
		drops.push(run);
	}
	assert!(
		drops.iter().any(|run| run.contains(&2000)),
		"old verdict is reported: {drops:?}"
	);
	assert!(
		!drops.iter().any(|run| run.contains(&6000)),
		"history floor protects 6000: {drops:?}"
	);
}

/// A front's reader with a 1 s budget on a roomy pool, the received copy serving it, and the
/// routes and logical track to keep alive beside them.
#[cfg(feature = "async")]
fn front_reader() -> (crate::cache::Pool, impl Sized, track::Producer, track::Subscriber) {
	let pool = crate::cache::Pool::new(crate::cache::Config::default().with_capacity(1 << 40));
	let broadcast = Arc::new(broadcast::Info {
		pool: pool.clone(),
		..Default::default()
	});
	let routes = Producer::new();
	let logical =
		track::RouteRequest::new(broadcast.clone(), "audio", routes.consume()).accept(crate::track::Info::timed());
	let source = track::Producer::new(broadcast, "audio", crate::track::Info::timed());
	source.received();
	routes.serve(source.consume());
	let sub = match logical
		.consume()
		.subscribe(session().with_max(Duration::from_secs(1)))
		.poll_ok(&kio::Waiter::noop())
	{
		Poll::Ready(Ok(sub)) => sub,
		_ => panic!("logical subscription should resolve"),
	};
	(pool, (routes, logical), source, sub)
}

/// A front reader on a sparse live track settles each handed-out group on its copy so
/// `copy.sub`'s `reported` coalesces with declared skips and both copy and logical records
/// stay bounded.
#[test]
#[cfg(feature = "async")]
fn a_front_reader_on_a_sparse_live_track_keeps_a_bounded_record() {
	const BASE: u64 = 1_000_003;
	const SPACING: u64 = 17;
	let pool = crate::cache::Pool::new(crate::cache::Config::default().with_capacity(1 << 40));
	let broadcast = Arc::new(broadcast::Info {
		pool: pool.clone(),
		..Default::default()
	});
	let routes = Producer::new();
	let logical =
		track::RouteRequest::new(broadcast.clone(), "audio", routes.consume()).accept(crate::track::Info::timed());
	let source = track::Producer::new(broadcast, "audio", crate::track::Info::timed());
	source.received();
	routes.serve(source.consume());

	let mut sub = match logical
		.consume()
		.subscribe(Subscription::default().with_max(Duration::from_millis(200)))
		.poll_ok(&kio::Waiter::noop())
	{
		Poll::Ready(Ok(sub)) => sub,
		_ => panic!("logical subscription should resolve"),
	};
	let mut most = 0;
	for n in 0..500u64 {
		let key = BASE + n * SPACING;
		let mut group = source.create_empty(group::Info { start: key }).unwrap();
		group.write_frame(Frame::new(ts(key), &b"x"[..])).unwrap();
		group.finish_at(key + SPACING).unwrap();
		source.skip_groups(key + 1..key + SPACING);
		assert!(matches!(
			sub.poll_recv_group(&kio::Waiter::noop()),
			Poll::Ready(Ok(Some(g))) if g.start == key
		));
		sub.record_mut().tell(key..key + 1, crate::model::record::Report::Final);
		while let Poll::Ready((run, _)) = sub.poll_drop(&kio::Waiter::noop()) {
			assert_eq!(run, key + 1..key + SPACING);
		}
		most = most.max(pool.recorded() / crate::model::record::RUN_OVERHEAD);
	}
	assert!(most <= 60, "front copy + logical record grew to {most} runs");
}

/// An arrival-order routed subscriber with `Start::Oldest`, unlimited budget, and no
/// publisher `max_age` compacts its logical `delivered` runs across the serving route's
/// declared skips under pool debt, and if it later begins polling drops, those compacted
/// skips are still emitted rather than silently dropped.
#[test]
#[cfg(feature = "async")]
fn an_unlimited_front_reader_compacts_sparse_delivered_runs_under_debt() {
	const BASE: u64 = 1_000_003;
	const SPACING: u64 = 17;
	// Put the logical front on a 1-byte pool so reader debt fires immediately at 2 runs
	// (well before the 16-run non-debt watermark), while the serving source keeps its
	// declared skips on a separate pool.
	let logical_pool = crate::cache::Pool::new(crate::cache::Config::default().with_capacity(1));
	let source_pool = crate::cache::Pool::new(crate::cache::Config::default().with_capacity(64 * 1024 * 1024));
	let logical_broadcast = Arc::new(broadcast::Info {
		pool: logical_pool.clone(),
		..Default::default()
	});
	let source_broadcast = Arc::new(broadcast::Info {
		pool: source_pool,
		..Default::default()
	});
	let routes = Producer::new();
	let logical = track::RouteRequest::new(logical_broadcast, "sparse", routes.consume())
		.accept(crate::track::Info::timed().with_max_age(None));
	let source = track::Producer::new(
		source_broadcast,
		"sparse",
		crate::track::Info::timed().with_max_age(None),
	);
	source.received();
	routes.serve(source.consume());

	let mut sub = match logical
		.consume()
		.subscribe(Subscription::default().with_ranges([track::Range {
			start: track::Start::Oldest,
			end: None,
			..Default::default()
		}]))
		.poll_ok(&kio::Waiter::noop())
	{
		Poll::Ready(Ok(sub)) => sub,
		_ => panic!("logical subscription should resolve"),
	};

	let mut most_delivered = 0;
	let mut debt_compacted = false;
	let mut last_compacted_n = None;
	let mut prev_runs = 0;
	for n in 0..800u64 {
		let key = BASE + n * SPACING;
		let mut group = source.create_empty(group::Info { start: key }).unwrap();
		group.write_frame(Frame::new(ts(key), vec![0u8; 4 * 1024])).unwrap();
		group.finish_at(key + SPACING).unwrap();
		source.skip_groups(key + 1..key + SPACING);
		assert!(matches!(
			sub.poll_recv_group(&kio::Waiter::noop()),
			Poll::Ready(Ok(Some(g))) if g.start == key
		));
		let runs = sub.delivered_runs();
		// Debt compaction triggers at 2 runs (well before the 16-run non-debt watermark),
		// so within the first 10 groups `runs` drops below the delivered count `n + 1`.
		if n < 10 && runs <= n as usize {
			debt_compacted = true;
		}
		if runs < prev_runs || (n > 0 && runs == 1) {
			last_compacted_n = Some(n);
		}
		prev_runs = runs;
		most_delivered = most_delivered.max(runs);
	}
	assert!(
		debt_compacted,
		"expected debt-driven compaction before the 16-run watermark (peaked at {most_delivered})"
	);
	assert!(
		most_delivered <= 20,
		"logical delivered runs grew unboundedly to {most_delivered}"
	);

	// Starting `poll_drop` after compaction must still emit a retained skip that lies
	// strictly between two already-delivered groups that compaction joined.
	let joined_n = last_compacted_n.expect("compaction ran");
	let bridged_skip = BASE + (joined_n - 1) * SPACING + 1;
	let mut emitted = Vec::new();
	while let Poll::Ready((run, hole)) = sub.poll_drop(&kio::Waiter::noop()) {
		if hole == track::Hole::Skip {
			emitted.push(run);
		}
	}
	assert!(
		emitted.iter().any(|run| run.contains(&bridged_skip)),
		"expected bridged skip containing {bridged_skip} to be emitted after compaction, got {emitted:?}"
	);
}

/// An ordered reader over a front (as `moq export` uses) coalesces the keys between a sparse
/// live track's groups into the logical `reported` map even after `delivered.forget_below(key)`
/// passes them, so neither the logical record nor the copy's record grows. The keys come
/// declared skipped (lite-07) or given up as superseded, as a lite-05/06 upstream names them
/// with no SUBSCRIBE_SKIP: before or after the group above them lands, either returned as a
/// gap before that group.
#[test]
#[cfg(feature = "async")]
fn an_ordered_front_reader_coalesces_the_keys_between_groups_in_logical_reported() {
	const BASE: u64 = 1_000_003;
	const SPACING: u64 = 17;
	#[derive(Clone, Copy, Debug)]
	enum Between {
		Skipped,
		DroppedBefore,
		DroppedAfter,
	}
	for between in [Between::Skipped, Between::DroppedBefore, Between::DroppedAfter] {
		let pool = crate::cache::Pool::new(crate::cache::Config::default().with_capacity(1 << 40));
		let broadcast = Arc::new(broadcast::Info {
			pool: pool.clone(),
			..Default::default()
		});
		let routes = Producer::new();
		let logical =
			track::RouteRequest::new(broadcast.clone(), "video", routes.consume()).accept(crate::track::Info::timed());
		let source = track::Producer::new(broadcast, "video", crate::track::Info::timed());
		source.received();
		routes.serve(source.consume());

		let mut ordered = match logical
			.consume()
			.subscribe(Subscription::default().with_max(Duration::from_millis(200)))
			.poll_ok(&kio::Waiter::noop())
		{
			Poll::Ready(Ok(sub)) => sub.ordered(),
			_ => panic!("logical subscription should resolve"),
		};
		let mut most = 0;
		for n in 0..500u64 {
			let key = BASE + n * SPACING;
			// The keys between the previous group and this one.
			let below = key - SPACING + 1..key;
			if let (Between::DroppedBefore, true) = (between, n > 0) {
				source.give_up(below.clone(), track::Hole::superseded());
				let mut read = Vec::new();
				while let Poll::Ready(Ok(Some(item))) = ordered.poll_next_item(&kio::Waiter::noop()) {
					read.push(match item {
						track::Item::Gap { range, .. } => range,
						track::Item::Group(group) => panic!("{between:?}: group {}", group.start),
					});
				}
				assert_eq!(read, std::slice::from_ref(&below), "{between:?}");
			}
			let mut group = source.create_empty(group::Info { start: key }).unwrap();
			group.write_frame(Frame::new(ts(key), &b"x"[..])).unwrap();
			match between {
				Between::Skipped => {
					group.finish_at(key + SPACING).unwrap();
					source.skip_groups(key + 1..key + SPACING);
				}
				Between::DroppedBefore => {
					group.finish().unwrap();
				}
				Between::DroppedAfter => {
					group.finish().unwrap();
					if n > 0 {
						source.give_up(below.clone(), track::Hole::superseded());
					}
				}
			}
			let mut read = Vec::new();
			while let Poll::Ready(Ok(Some(item))) = ordered.poll_next_item(&kio::Waiter::noop()) {
				read.push(match item {
					track::Item::Group(group) => format!("group {}", group.start),
					track::Item::Gap { range, .. } => format!("gap {range:?}"),
				});
			}
			let mut expected = vec![format!("group {key}")];
			if let (Between::DroppedAfter, true) = (between, n > 0) {
				expected.insert(0, format!("gap {below:?}"));
			}
			assert_eq!(read, expected, "{between:?}");
			most = most.max(pool.recorded() / crate::model::record::RUN_OVERHEAD);
		}
		assert!(
			most <= 60,
			"{between:?}: ordered front reader record grew to {most} runs (logical reported did not coalesce)"
		);
	}
}

/// Two nested fronts reading a sparse stream whose serving source retains only the last few
/// declared skips must compact both the inner and outer logical delivery records as each
/// group is taken, before the serving cache expires those skip proofs.
#[test]
#[cfg(feature = "async")]
fn nested_fronts_compact_fresh_skips_with_short_retention() {
	nested_fronts_compact_fresh_skips(1_000_003);
}

/// From key 0, a debt fold raises each front's floor over the handed-out prefix, which must
/// not make a copy that never polled drops start reporting what it hands out.
#[test]
#[cfg(feature = "async")]
fn nested_fronts_from_key_zero_compact_fresh_skips() {
	nested_fronts_compact_fresh_skips(0);
}

#[cfg(feature = "async")]
fn nested_fronts_compact_fresh_skips(base: u64) {
	const SPACING: u64 = 17;
	let outer_pool = crate::cache::Pool::new(crate::cache::Config::default().with_capacity(1));
	let inner_pool = crate::cache::Pool::new(crate::cache::Config::default().with_capacity(1));
	// Expire the source's skip proofs before the 16-run full-scan watermark.
	let source_pool = crate::cache::Pool::new(
		crate::cache::Config::default()
			.with_capacity(3 * 1024)
			.with_expiry(Duration::from_secs(4)),
	);

	let outer_broadcast = Arc::new(broadcast::Info {
		pool: outer_pool.clone(),
		..Default::default()
	});
	let inner_broadcast = Arc::new(broadcast::Info {
		pool: inner_pool.clone(),
		..Default::default()
	});
	let source_broadcast = Arc::new(broadcast::Info {
		pool: source_pool,
		..Default::default()
	});

	let outer_routes = Producer::new();
	let outer = track::RouteRequest::new(outer_broadcast, "nested", outer_routes.consume())
		.accept(crate::track::Info::timed().with_max_age(None));
	let inner_routes = Producer::new();
	let inner = track::RouteRequest::new(inner_broadcast, "nested", inner_routes.consume())
		.accept(crate::track::Info::timed().with_max_age(None));
	let source = track::Producer::new(
		source_broadcast,
		"nested",
		crate::track::Info::timed().with_max_age(None),
	);
	source.received();
	inner_routes.serve(source.consume());
	outer_routes.serve(inner.consume());

	let mut sub = match outer
		.consume()
		.subscribe(Subscription::default().with_ranges([track::Range {
			start: track::Start::Oldest,
			end: None,
			..Default::default()
		}]))
		.poll_ok(&kio::Waiter::noop())
	{
		Poll::Ready(Ok(sub)) => sub,
		_ => panic!("outer subscription should resolve"),
	};

	let mut most_outer = 0;
	let mut most_inner = 0;
	for n in 0..200u64 {
		elapse(&source, Duration::from_secs(1));
		source.broadcast().pool.sweep();
		let key = base + n * SPACING;
		let mut group = source.create_empty(group::Info { start: key }).unwrap();
		group.write_frame(Frame::new(ts(key), &b"x"[..])).unwrap();
		group.finish_at(key + SPACING).unwrap();
		source.skip_groups(key + 1..key + SPACING);
		assert!(matches!(
			sub.poll_recv_group(&kio::Waiter::noop()),
			Poll::Ready(Ok(Some(g))) if g.start == key
		));
		most_outer = most_outer.max(outer_pool.recorded() / crate::model::record::RUN_OVERHEAD);
		most_inner = most_inner.max(inner_pool.recorded() / crate::model::record::RUN_OVERHEAD);
	}
	let mut earliest_retained = true;
	source.consume().with_skips(&mut |skip_end| {
		earliest_retained = skip_end(base + 1).is_some();
	});
	assert!(
		!earliest_retained,
		"source pool must expire older skips to exercise short skip retention"
	);
	assert!(
		most_outer <= 4,
		"outer nested front record grew to {most_outer} runs under short skip retention"
	);
	assert!(
		most_inner <= 4,
		"inner nested front record grew to {most_inner} runs under short skip retention"
	);
}

/// A key-order reader over two nested fronts keeps both fronts' records bounded on a sparse
/// live track whose upstream gives up the keys between groups as superseded (as a
/// lite-05/06 upstream names them, with no SUBSCRIBE_SKIP), before or after the group above
/// them lands, or only once the inner front's budget passed them. The inner front reads in
/// arrival order, so it must report even a run it passed for the outer front's `reported`
/// record to coalesce it.
#[test]
#[cfg(feature = "async")]
fn nested_fronts_coalesce_superseded_keys_between_groups() {
	const BASE: u64 = 1_000_003;
	const SPACING: u64 = 17;
	#[derive(Clone, Copy, Debug)]
	enum Drop {
		Before,
		After,
		// Given up only once the group above them aged past the reader's budget.
		Late,
	}
	// Groups a late drop trails the newest by: past the 200 ms budget at 17 ms apart.
	const LAG: u64 = 20;
	for drop in [Drop::Before, Drop::After, Drop::Late] {
		let pool = || crate::cache::Pool::new(crate::cache::Config::default().with_capacity(1 << 40));
		let (outer_pool, inner_pool) = (pool(), pool());
		let info = |pool: &crate::cache::Pool| {
			Arc::new(broadcast::Info {
				pool: pool.clone(),
				..Default::default()
			})
		};
		let outer_routes = Producer::new();
		let outer = track::RouteRequest::new(info(&outer_pool), "video", outer_routes.consume())
			.accept(crate::track::Info::timed());
		let inner_routes = Producer::new();
		let inner = track::RouteRequest::new(info(&inner_pool), "video", inner_routes.consume())
			.accept(crate::track::Info::timed());
		let source = track::Producer::new(info(&pool()), "video", crate::track::Info::timed());
		source.received();
		inner_routes.serve(source.consume());
		outer_routes.serve(inner.consume());

		let mut ordered = match outer
			.consume()
			.subscribe(Subscription::default().with_max(Duration::from_millis(200)))
			.poll_ok(&kio::Waiter::noop())
		{
			Poll::Ready(Ok(sub)) => sub.ordered(),
			_ => panic!("outer subscription should resolve"),
		};
		let (mut most_outer, mut most_inner) = (0, 0);
		let mut read = Vec::new();
		for n in 0..500u64 {
			let key = BASE + n * SPACING;
			// The keys between the previous group and this one.
			let below = key - SPACING + 1..key;
			if let (Drop::Before, true) = (drop, n > 0) {
				source.give_up(below.clone(), track::Hole::superseded());
			}
			let mut group = source.create_empty(group::Info { start: key }).unwrap();
			group.write_frame(Frame::new(ts(key), &b"x"[..])).unwrap();
			group.finish().unwrap();
			match drop {
				Drop::After if n > 0 => {
					source.give_up(below.clone(), track::Hole::superseded());
				}
				Drop::Late if n > LAG => {
					let late = key - LAG * SPACING;
					source.give_up(late - SPACING + 1..late, track::Hole::superseded());
				}
				_ => {}
			}
			while let Poll::Ready(Ok(Some(item))) = ordered.poll_next_item(&kio::Waiter::noop()) {
				if let track::Item::Group(group) = item {
					read.push(group.start);
				}
			}
			most_outer = most_outer.max(outer_pool.recorded() / crate::model::record::RUN_OVERHEAD);
			most_inner = most_inner.max(inner_pool.recorded() / crate::model::record::RUN_OVERHEAD);
		}
		// Read in key order, each group once, up to the gaps still waiting for a late drop.
		let lag = match drop {
			Drop::Late => LAG as usize,
			_ => 0,
		};
		assert!(read.len() + lag >= 500, "{drop:?}: read {} groups", read.len());
		assert!(
			read.iter()
				.enumerate()
				.all(|(n, key)| *key == BASE + n as u64 * SPACING),
			"{drop:?}"
		);
		// Each group a late drop has yet to settle keeps its told run and the gap below it.
		// Ordered media-time expiry tells each group's stale gap as a run of its own too.
		assert!(
			most_outer <= 4 * LAG && most_inner <= 4 * LAG,
			"{drop:?}: nested front records grew to {most_outer} outer and {most_inner} inner runs"
		);
	}
}

/// Handing out a group past the track's max age gives up the older ones its upstream never
/// accounted for, whether or not the wire was told of the groups handed out. Under the reader's
/// own budget, not the bound that judged them: one with none has no wider budget to ask with.
#[kio::test]
#[cfg(feature = "async")]
async fn a_newer_group_gives_up_the_missing_ones_it_ages_out() {
	for (max_delay, asked) in [(None, Duration::MAX), (Some(HOUR), HOUR)] {
		let routes = Producer::new();
		let logical = logical(&routes);
		let source = track::Producer::new(
			Arc::new(broadcast::Info::default()),
			"video",
			crate::track::Info::timed().with_max_age(Duration::from_secs(30)),
		);
		source.received();
		routes.serve(source.consume());
		let mut all = Subscription::default().with_ranges([track::Range::ALL]);
		if let Some(max_delay) = max_delay {
			all = all.with_max(max_delay);
		}
		let mut sub = logical.consume().subscribe(all).now_or_never().unwrap().unwrap();
		assert!(sub.poll_drop(&kio::Waiter::noop()).is_pending());
		let mut given_up = Vec::new();
		// Groups 1 and 3 never arrive.
		for key in [0, 2, 4, 100_000, 200_000] {
			write(&source, key);
			assert_eq!(recv(&mut sub).start, key);
			while let Poll::Ready((run, hole)) = sub.poll_drop(&kio::Waiter::noop()) {
				given_up.push((run, hole.stale_budget()));
			}
		}
		assert_eq!(given_up, [(1..2, Some(asked)), (3..4, Some(asked))]);
	}
}

/// A capped reader reports none of the keys it already passed of an ordinary drop crossing
/// the cap: only a superseded run an arrival-order reader passed untold goes out again.
#[test]
#[cfg(feature = "async")]
fn a_capped_reader_reports_no_passed_keys_of_a_drop_crossing_the_cap() {
	for key_order in [false, true] {
		let routes = Producer::new();
		let a = copy();
		routes.serve(a.consume());
		let preferences = track::Preferences::from(Subscription::default().with_max(HOUR));
		let mut sub = routes.consume().subscribe(preferences, None);
		let mut record = Record::default();
		// Passed untold, as a budget fold passes the keys between groups.
		record.delivered.insert_run(0..6);
		record.delivered.insert_run(8..10);
		a.give_up(3..20, track::Hole::Drop);
		let noop = kio::Waiter::noop();
		let drop = sub.poll_drop(&mut record, key_order, true, &noop);
		assert_eq!(drop.map(|(run, _)| run), Poll::Ready(6..8), "key_order={key_order}");
		// The rest of the run stays queued, crossing the cap.
		sub.set_range(0, Some(10), &record.delivered);
		let drop = sub.poll_drop(&mut record, key_order, false, &noop);
		assert!(drop.is_pending(), "key_order={key_order}: {drop:?}");
	}
}

#[kio::test]
async fn viewer_lag_tracks_only_the_serving_copy_across_splices() {
	let registry = stats::Registry::new(Default::default());
	let session = registry
		.tier(Default::default())
		.session(stats::SessionInfo::new(crate::Path::empty()))
		.with_peer_acks(true);
	let routes = Producer::new();
	let inner = logical(&routes);
	let outer = Producer::new();
	let logical = logical(&outer);
	outer.serve(inner.consume());
	let first = copy();
	let second = copy();
	routes.serve(first.consume());
	let _sub = logical
		.consume()
		.with_stats(session.egress(crate::Path::from_static("live")))
		.subscribe(None)
		.await
		.unwrap();
	let append = |track: &track::Producer, ms, bytes| {
		track
			.append_group(Frame::new(ts(ms), vec![0; bytes]))
			.unwrap()
			.finish()
			.unwrap();
	};
	append(&first, 0, 10);
	append(&second, 0, 10);
	let staged = routes.stage(second.consume());
	routes.splice(second.consume(), staged);
	append(&first, 100, 20);
	append(&second, 100, 20);
	routes.serve(first.consume());
	append(&first, 500, 30);
	append(&second, 500, 30);
	let third = copy();
	append(&third, 500, 30);
	outer.serve(third.consume());
	// An inner switch on the draining copy cannot steal the frontier back.
	routes.serve(second.consume());
	append(&second, 700, 40);
	let mut report = stats::Report::default();
	registry.report(&mut report, kio::clock::now());
	assert_eq!(report.traffic[0].publisher.lag.total(), 60);
	append(&third, 700, 40);
	registry.report(&mut report, kio::clock::now());
	assert_eq!(report.traffic[0].publisher.lag.buckets(), &[10, 0, 20, 0, 70, 0, 0, 0]);
}

#[test]
#[cfg(feature = "async")]
fn metadata_completion_follows_a_short_copy_with_unread_headers() {
	let routes = Producer::new();
	let front = logical(&routes);
	let a = copy();
	routes.serve(a.consume());
	let mut sub = crate::meta::Consumer::new(front.consume())
		.subscribe(Subscription::default().with_max(HOUR))
		.now_or_never()
		.unwrap()
		.unwrap();
	let mut short = a.create_empty(group::Info { start: 0 }).unwrap();
	short.write_frame(Frame::new(ts(0), b"a".as_ref())).unwrap();
	let mut reading = sub.recv_group().now_or_never().unwrap().unwrap().unwrap();
	let b = copy();
	let mut whole = b.create_empty(group::Info { start: 0 }).unwrap();
	whole.write_frame(Frame::new(ts(0), b"a".as_ref())).unwrap();
	whole.write_frame(Frame::new(ts(1), b"bb".as_ref())).unwrap();
	routes.serve(b.consume());
	short.finish().unwrap();
	assert!(reading.finished().now_or_never().is_none());
	whole.finish_at(2).unwrap();
	assert_eq!(reading.finished().now_or_never().unwrap().unwrap(), 0);
	assert_eq!(reading.end(), Some(2));
	for size in [1, 2] {
		assert_eq!(
			reading.next_header().now_or_never().unwrap().unwrap().unwrap().size,
			size
		);
	}
}

/// The reader's budget in [`ended_stall`].
const STALL_BUDGET: Duration = Duration::from_secs(2);

/// A read of group 0 stalled on the copy `b` it was fetched from, at frame 2, after the track
/// ended cleanly: no standby is left to move it off the stall. `a`, the copy the track moved
/// off, still has group 0 open, holding its first frame.
struct EndedStall {
	_sub: track::Subscriber,
	reading: group::Consumer,
	a: group::Producer,
	_keep: (
		group::Producer,
		group::Producer,
		track::Finished,
		track::Producer,
		Producer,
		track::RouteProducer,
	),
}

fn ended_stall() -> EndedStall {
	let routes = Producer::new();
	let logical = logical(&routes);
	let a = copy();
	routes.serve(a.consume());
	let mut sub = subscribe(&logical, STALL_BUDGET);

	let mut old = a.create_empty(group::Info { start: 0 }).unwrap();
	old.write_frame(Frame::new(ts(0), b"a".as_ref())).unwrap();
	let mut reading = recv(&mut sub);
	assert_eq!(read(&mut reading), Some(b"a".to_vec()));
	// Group 1's header raises the switch's boundary past group 0, which `a` may still finish.
	let header = a.create_empty(group::Info { start: 1 }).unwrap();

	// The track moves to `b`, whose subscription starts past group 0, so the stalled read
	// fetches the rest from it.
	let b = copy();
	let requests = b.requests();
	routes.serve(b.consume());
	assert!(reading.poll_read_frame(&kio::Waiter::noop()).is_pending());
	let Poll::Ready(request) = requests.poll_requested_fill_group(&kio::Waiter::noop()) else {
		panic!("the stalled read asked for the rest");
	};
	let request = request.unwrap();
	assert_eq!(request.frame_start(), 1);
	let mut rest = request.accept(None).unwrap().expect("a fresh group");
	rest.write_frame(Frame::new(ts(0), b"b".as_ref())).unwrap();
	assert_eq!(read(&mut reading), Some(b"b".to_vec()));

	// `b` stalls on the group and the track ends past it.
	write(&b, 1);
	let finished = b.finish().unwrap();
	routes.end(Ok(()));
	assert_eq!(recv(&mut sub).start, 1);
	EndedStall {
		_sub: sub,
		reading,
		a: old,
		_keep: (rest, header, finished, a, routes, logical),
	}
}

/// A read stalled on an ended track's serving copy, with no standby left to move it, waits out
/// the reader's budget and then reads on from a copy the track moved off that holds the next
/// frame, even one still open, rather than going stale (moq-dev/moq#10339).
#[kio::test]
async fn an_ended_tracks_stalled_read_moves_once_its_budget_lapses() {
	let EndedStall {
		mut reading,
		mut a,
		_sub,
		_keep,
	} = ended_stall();
	a.write_frame(Frame::new(ts(0), b"b".as_ref())).unwrap();
	a.write_frame(Frame::new(ts(0), b"c".as_ref())).unwrap();
	assert!(
		reading.poll_read_frame(&kio::Waiter::noop()).is_pending(),
		"within the budget"
	);

	kio::clock::sleep(STALL_BUDGET).await;
	let Poll::Ready(frame) = reading.poll_read_frame(&kio::Waiter::noop()) else {
		panic!("ready at the budget");
	};
	assert_eq!(frame.unwrap().map(|frame| frame.payload.to_vec()), Some(b"c".to_vec()));
	// Whole, as a copy received with its GROUP_END is.
	a.finish_at(1).unwrap();
	assert_eq!(read(&mut reading), None);
}

/// A read waiting out the end of a group it read every frame of ends, once its budget lapses,
/// with a copy the track moved off that ended the group whole there.
#[kio::test]
async fn an_ended_tracks_stalled_end_finishes_on_a_whole_copy() {
	let EndedStall {
		mut reading,
		mut a,
		_sub,
		_keep,
	} = ended_stall();
	a.write_frame(Frame::new(ts(0), b"b".as_ref())).unwrap();
	a.finish_at(1).unwrap();
	assert!(
		reading.poll_finished(&kio::Waiter::noop()).is_pending(),
		"within the budget"
	);

	kio::clock::sleep(STALL_BUDGET).await;
	let end = reading.poll_finished(&kio::Waiter::noop());
	assert!(matches!(end, Poll::Ready(Ok(2))), "{end:?}");
}

/// With no copy holding more, a stalled read of an ended track still goes stale at its budget.
#[kio::test]
async fn an_ended_tracks_stalled_read_without_a_copy_holding_more_goes_stale() {
	let EndedStall {
		mut reading,
		a: _a,
		_sub,
		_keep,
	} = ended_stall();
	kio::clock::sleep(STALL_BUDGET).await;
	let res = reading.poll_read_frame(&kio::Waiter::noop());
	assert!(
		matches!(res, Poll::Ready(Err(Error::Stream(StreamError::Old)))),
		"{res:?}"
	);
}

/// An end check stalled on an ended track goes stale at its budget even with a copy holding
/// more frames, as that copy is still open: moving there would leave the check where it was.
#[kio::test]
async fn an_ended_tracks_stalled_end_ignores_an_open_copy() {
	let EndedStall {
		mut reading,
		mut a,
		_sub,
		_keep,
	} = ended_stall();
	a.write_frame(Frame::new(ts(0), b"b".as_ref())).unwrap();
	a.write_frame(Frame::new(ts(0), b"c".as_ref())).unwrap();
	kio::clock::sleep(STALL_BUDGET).await;
	let end = reading.poll_finished(&kio::Waiter::noop());
	assert!(
		matches!(end, Poll::Ready(Err(Error::Stream(StreamError::Old)))),
		"{end:?}"
	);
}

/// A publisher's own expiry check, which cannot take another copy, keeps the budget's verdict
/// on a group stalled on an ended track, so the stream it holds is released.
#[kio::test]
async fn an_ended_tracks_stalled_group_still_expires_for_its_publisher() {
	let EndedStall {
		mut reading,
		mut a,
		_sub,
		_keep,
	} = ended_stall();
	a.write_frame(Frame::new(ts(0), b"b".as_ref())).unwrap();
	a.write_frame(Frame::new(ts(0), b"c".as_ref())).unwrap();
	assert!(!reading.poll_expired(&kio::Waiter::noop()), "within the budget");
	kio::clock::sleep(STALL_BUDGET).await;
	assert!(reading.poll_expired(&kio::Waiter::noop()));
}

/// A front's held group whose only range is a live join never placed, once the logical
/// track closes, ends the read from the track's own end: the group refused past it keeps
/// the serving copy from draining, so waiting on the copy would park the read for good.
#[test]
#[cfg(feature = "async")]
fn a_closed_front_ends_a_read_holding_a_group_its_join_never_placed() {
	let routes = Producer::new();
	let logical = logical(&routes);
	let a = received_copy();
	routes.serve(a.consume());
	let consumer = logical.consume();
	let sub = consumer
		.subscribe(Subscription::default().with_max(None))
		.now_or_never()
		.unwrap()
		.unwrap();
	let mut ordered = sub.ordered();
	// Fetched, so they set no live edge, and a live join places nothing.
	for key in [0, 2, 4] {
		let mut group = a.create_fetched(key).unwrap();
		group.write_frame(Frame::new(ts(key), b"x".as_ref())).unwrap();
		group.finish().unwrap();
	}
	a.drop_groups(1..2);
	let next = |ordered: &mut track::Ordered| match ordered.poll_next_item(&kio::Waiter::noop()) {
		Poll::Ready(Ok(Some(track::Item::Group(group)))) => Some(format!("group {}", group.start)),
		Poll::Ready(Ok(Some(track::Item::Gap { range, .. }))) => Some(format!("gap {range:?}")),
		Poll::Ready(Ok(None)) => Some("end".to_string()),
		Poll::Pending => None,
		Poll::Ready(Err(err)) => Some(format!("error ({err})")),
	};
	assert_eq!(next(&mut ordered).as_deref(), Some("group 0"));
	assert_eq!(next(&mut ordered).as_deref(), Some("gap 1..2"));
	let join = track::Range::from(crate::track::Start::LATEST);
	ordered.update(Subscription::default().with_ranges([join])).unwrap();
	logical.finish();
	assert!(matches!(
		ordered.poll_next_item(&kio::Waiter::noop()),
		Poll::Ready(Ok(None))
	));
	// Kept through the end, so ranges widened back over it read it ahead of group 4.
	ordered
		.update(
			Subscription::default()
				.with_ranges([track::Range::from(crate::track::Start::Oldest)])
				.with_max(None),
		)
		.unwrap();
	let mut items = Vec::new();
	while let Poll::Ready(Ok(Some(item))) = ordered.poll_next_item(&kio::Waiter::noop()) {
		items.push(match item {
			track::Item::Group(group) => format!("group {}", group.start),
			track::Item::Gap { range, .. } => format!("gap {range:?}"),
		});
	}
	assert_eq!(items.first().map(String::as_str), Some("group 2"), "{items:?}");
	assert!(items.contains(&"group 4".to_string()), "{items:?}");
}

/// An arrival reader read in key order afterwards never goes back: the history its live
/// join folded unjudged below the groups it read is passed with the first group the
/// ordered read hands out, or the first gap it returns, so a range added later over that
/// history, served by a replacement, offers none of it below what the read returned. A
/// group the read holds behind its gap goes out next.
#[test]
#[cfg(feature = "async")]
fn an_ordered_read_never_goes_back_over_folded_history() {
	for held in [true, false] {
		let routes = Producer::new();
		let logical = logical(&routes);
		let a = copy();
		routes.serve(a.consume());
		let latest = Subscription::default().with_ranges([track::Range::from(crate::track::Start::LATEST)]);
		let mut sub = logical.consume().subscribe(latest).now_or_never().unwrap().unwrap();
		write(&a, 10);
		assert_eq!(drain(&mut sub, false), [10]);
		write(&a, 11);
		assert_eq!(drain(&mut sub, false), [11]);
		assert!(sub.record().delivered.is_unjudged(5));
		let mut ordered = sub.ordered();
		let next = |ordered: &mut track::Ordered| match ordered.poll_next_item(&kio::Waiter::noop()) {
			Poll::Ready(Ok(Some(track::Item::Group(group)))) => Some(format!("group {}", group.start)),
			Poll::Ready(Ok(Some(track::Item::Gap { range, .. }))) => Some(format!("gap {range:?}")),
			Poll::Pending => None,
			other => panic!("ended: {:?}", other.map(|res| res.map(|_| ()))),
		};
		a.drop_groups(12..13);
		// Group 13 is handed out of the cursor and held behind the gap below it, or the read
		// returns the gap alone.
		let after = match held {
			true => {
				write(&a, 13);
				13
			}
			false => 14,
		};
		assert_eq!(next(&mut ordered).as_deref(), Some("gap 12..13"));

		let b = track::Request::new(Arc::new(broadcast::Info::default()), "video");
		routes.serve(b.consume());
		a.abort(Error::Stream(StreamError::Cancel)).unwrap();
		let history = track::Range {
			start: crate::track::Start::Time(5),
			end: Some(9),
			..Default::default()
		};
		ordered
			.update(Subscription::default().with_ranges([track::Range::from(crate::track::Start::LATEST), history]))
			.unwrap();
		let mut b = b.accept(crate::track::Info::timed());
		b.received();
		b.anchored();
		b.start_at(11).unwrap();
		write(&b, after);
		write(&b, 4);
		b.skip_groups(5..6);
		b.drop_groups(6..7);
		write(&b, 7);
		let items: Vec<String> = std::iter::from_fn(|| next(&mut ordered)).collect();
		assert_eq!(
			items,
			[format!("group {after}")],
			"held={held}: nothing below what the read returned"
		);
	}
}

/// A front's key-order reader that returned a gap before handing out any group still read
/// past it, as a plain reader does: once it widens back, a group landing below the gap is
/// reported old rather than lost.
#[test]
fn a_front_reports_a_late_arrival_below_a_gap_it_returned() {
	let since = |time: u64| {
		Subscription::default()
			.with_ranges([crate::track::Range {
				start: crate::track::Start::Time(time),
				end: None,
				..Default::default()
			}])
			.with_max(None)
	};
	let waiter = kio::Waiter::noop();
	let read = |sub: &mut track::Ordered| -> Vec<String> {
		let mut items = Vec::new();
		while let Poll::Ready(Ok(Some(item))) = sub.poll_next_item(&waiter) {
			items.push(match item {
				track::Item::Group(group) => format!("group {}", group.start),
				track::Item::Gap { range, error, .. } => format!("gap {range:?} ({error})"),
			});
		}
		items
	};
	let run = |routed: bool| -> Vec<Vec<String>> {
		let routes = Producer::new();
		let logical = logical(&routes);
		let a = copy();
		// Held, so the publisher may still create a key below its newest group.
		let _requests = a.requests();
		routes.serve(a.consume());
		// Group 4 ends whole at 5, so a read from time 5 starts at the dropped group 5.
		let mut group = a.create_empty(group::Info { start: 4 }).unwrap();
		group.write_frame(Frame::new(ts(4), b"x".as_ref())).unwrap();
		group.finish_at(5).unwrap();
		a.drop_groups(5..6);
		let consumer = match routed {
			true => logical.consume(),
			false => a.consume(),
		};
		let mut sub = consumer.subscribe(since(5)).now_or_never().unwrap().unwrap().ordered();
		let first = read(&mut sub);
		sub.update(since(0)).unwrap();
		let widened = read(&mut sub);
		write(&a, 3);
		vec![first, widened, read(&mut sub)]
	};
	let plain = run(false);
	assert_eq!(plain, [vec!["gap 5..6 (not found)"], vec![], vec!["gap 3..4 (old)"]]);
	assert_eq!(run(true), plain, "a front reads as its copy does");
}

/// The widest budget and the policy a reader's mirrored ranges keep counted match what a walk
/// over the ranges computes, across inserts, retunes, removals, and clears.
#[test]
fn mirrored_tallies_match_a_walk() {
	use rand::{RngExt, SeedableRng};
	let mut rng = rand::rngs::StdRng::seed_from_u64(0x74616c6c79);
	let range = |rng: &mut rand::rngs::StdRng| {
		let start = match rng.random_range(0..3) {
			0 => track::Start::Oldest,
			1 => track::Start::Time(rng.random_range(0..100)),
			_ => track::Start::Live {
				min: None,
				max: rng
					.random_bool(0.8)
					.then(|| Duration::from_millis(rng.random_range(0..4))),
			},
		};
		track::Range {
			start,
			// Sometimes before a time start, so the range is empty and counts no budget.
			end: rng.random_bool(0.5).then(|| rng.random_range(0..100)),
			priority: rng.random_range(-2..3),
			order: match rng.random_bool(0.5) {
				true => track::Order::Ascending,
				false => track::Order::Descending,
			},
		}
	};
	let mut mirrored = Mirrored::default();
	for step in 0..2000 {
		let key = rng.random_range(0..16);
		match rng.random_range(0..20) {
			0 => mirrored.clear(),
			1..=6 => mirrored.remove(key),
			7..=10 if mirrored.ranges().contains_key(&key) => {
				let old = mirrored.ranges()[&key];
				let new = range(&mut rng);
				mirrored.retune(key, old.with_policy(new.policy()));
			}
			_ => mirrored.insert(key, range(&mut rng), None),
		}
		let ranges = mirrored.ranges().values();
		assert_eq!(
			mirrored.widest(),
			crate::model::subscription::widest(ranges.clone()),
			"step {step}"
		);
		assert_eq!(mirrored.policy(), track::Policy::of(ranges), "step {step}");
	}
}

/// An ordered reader of a route that dies once it delivered group 0, part of 1 if `cut`, and all
/// of 2, having read 0.
#[cfg(feature = "async")]
fn died_above_a_lost_group(routes: &Producer, max_delay: Duration, cut: bool) -> (track::Producer, track::Ordered) {
	let logical = logical(routes);
	let a = received_copy();
	routes.serve(a.consume());
	let mut sub = subscribe(&logical, max_delay).ordered();
	write(&a, 0);
	assert_eq!(drain_items(&mut sub), ["group 0"]);
	let mut lost = cut.then(|| a.create_empty(group::Info { start: 1 }).unwrap());
	if let Some(lost) = &mut lost {
		lost.write_frame(Frame::new(ts(1), b"x".as_ref())).unwrap();
	}
	write(&a, 2);
	let failure = || Error::Stream(StreamError::Session(SessionError::Cancel));
	if let Some(lost) = lost {
		lost.handle().abort(failure()).unwrap();
	}
	a.clone().abort(failure()).unwrap();
	(a, sub)
}

/// No route replaces a dead one within the reader's budget: the group it lost is a gap below the
/// one held back for it.
#[test]
#[cfg(feature = "async")]
fn a_dead_route_the_budget_gives_up_on_leaves_a_gap() {
	for cut in [false, true] {
		let routes = Producer::new();
		let (a, mut sub) = died_above_a_lost_group(&routes, SHORT, cut);
		assert_eq!(drain_items(&mut sub), [""; 0], "cut {cut}");
		elapse(&a, 2 * SHORT);
		assert_eq!(drain_items(&mut sub), ["gap 1..2 old", "group 2"], "cut {cut}");
	}
}

/// The route replacing a dead one never answers for the group it lost, and the budget runs out:
/// that is a gap too.
#[test]
#[cfg(feature = "async")]
fn a_backfill_the_budget_gives_up_on_leaves_a_gap() {
	for looked in [false, true] {
		let routes = Producer::new();
		let (a, mut sub) = died_above_a_lost_group(&routes, SHORT, true);
		let mut b = received_copy();
		let _fills = b.requests();
		b.start_resolved(2).unwrap();
		routes.serve(b.consume());
		if looked {
			assert_eq!(drain_items(&mut sub), [""; 0]);
		}
		write(&b, 2);
		assert_eq!(drain_items(&mut sub), [""; 0], "looked {looked}");
		elapse(&a, 4 * SHORT);
		elapse(&b, 4 * SHORT);
		assert_eq!(drain_items(&mut sub), ["gap 1..2 old", "group 2"], "looked {looked}");
	}
}

/// With no route left, a group the last one lost is a gap below what it still held.
#[test]
#[cfg(feature = "async")]
fn the_last_routes_lost_group_is_a_gap() {
	for cut in [false, true] {
		let routes = Producer::new();
		let (_a, mut sub) = died_above_a_lost_group(&routes, HOUR, cut);
		routes.end(Err(Error::Stream(StreamError::Session(SessionError::Cancel))));
		let items = drain_items(&mut sub);
		assert_eq!(
			items[..items.len() - 1],
			["gap 1..2 not found", "group 2"],
			"cut {cut}: {items:?}"
		);
	}
}

/// A whole group reaches the next one, so no key between them is lost with the route that dies, nor
/// waited for: not while no route replaces it, not once none is left, and not once the next one
/// serves, whichever copy the reader still holds.
#[test]
#[cfg(feature = "async")]
fn a_whole_groups_span_is_no_gap_once_its_route_dies() {
	#[derive(Clone, Copy, Debug)]
	enum Then {
		Between,
		Ended,
		/// Whether the reader looks before the next route's group lands.
		Replaced(bool),
	}
	for then in [Then::Between, Then::Ended, Then::Replaced(false), Then::Replaced(true)] {
		let routes = Producer::new();
		let logical = logical(&routes);
		let whole = |track: &track::Producer, key| {
			let mut group = track.create_empty(group::Info { start: key }).unwrap();
			group.write_frame(Frame::new(ts(key), b"x".as_ref())).unwrap();
			group.finish_at(key + 10).unwrap();
		};
		let failure = || Error::Stream(StreamError::Session(SessionError::Cancel));
		let a = received_copy();
		routes.serve(a.consume());
		let mut sub = subscribe(&logical, HOUR).ordered();
		whole(&a, 0);
		assert_eq!(drain_items(&mut sub), ["group 0"], "{then:?}");
		if matches!(then, Then::Replaced(_)) {
			let mut cut = a.create_empty(group::Info { start: 10 }).unwrap();
			cut.write_frame(Frame::new(ts(10), b"x".as_ref())).unwrap();
			cut.handle().abort(failure()).unwrap();
		} else {
			whole(&a, 10);
		}
		a.clone().abort(failure()).unwrap();
		match then {
			Then::Between => assert_eq!(drain_items(&mut sub), ["group 10"]),
			Then::Ended => {
				routes.end(Err(failure()));
				let items = drain_items(&mut sub);
				assert_eq!(items[..items.len() - 1], ["group 10"], "{items:?}");
			}
			Then::Replaced(looks) => {
				drop(a);
				assert_eq!(drain_items(&mut sub), [""; 0]);
				let mut b = received_copy();
				let fills = b.requests();
				b.start_resolved(10).unwrap();
				routes.serve(b.consume());
				for _ in 0..if looks { 3 } else { 0 } {
					assert_eq!(drain_items(&mut sub), [""; 0]);
				}
				whole(&b, 10);
				let mut items = drain_items(&mut sub);
				while let Poll::Ready(Ok(Some(fill))) = fills.poll_requested_fill(&kio::Waiter::noop()) {
					items.push(format!("fill {}..{}", fill.start().group, fill.end()));
					drop(fill);
					items.extend(drain_items(&mut sub));
				}
				assert_eq!(items, ["group 10"]);
			}
		}
	}
}

/// A route dies before anything was handed out, holding one whole group. A lower one may have been
/// in flight unseen, which only the next route can say, so the whole one waits for it rather than
/// be taken for the track's first.
#[test]
#[cfg(feature = "async")]
fn a_first_group_waits_for_the_next_route_to_rule_out_a_lower_one() {
	let routes = Producer::new();
	let logical = logical(&routes);
	let a = received_copy();
	routes.serve(a.consume());
	let mut sub = history(&logical).ordered();
	write(&a, 6);
	let failure = Error::Stream(StreamError::Session(SessionError::Cancel));
	a.clone().abort(failure).unwrap();
	assert_eq!(drain_items(&mut sub), [""; 0]);
	let b = received_copy();
	routes.serve(b.consume());
	b.skip_groups(0..5);
	write(&b, 5);
	write(&b, 6);
	assert_eq!(drain_items(&mut sub), ["group 5", "group 6"]);
}

/// The last route dies before anything was handed out. The track may just start at the lowest
/// group it sent, so nothing below that is a gap, while one cut short is.
#[test]
#[cfg(feature = "async")]
fn a_first_group_is_a_gap_only_once_it_arrived() {
	for cut in [false, true] {
		let routes = Producer::new();
		let logical = logical(&routes);
		let a = received_copy();
		routes.serve(a.consume());
		let mut sub = history(&logical).ordered();
		let failure = || Error::Stream(StreamError::Session(SessionError::Cancel));
		if cut {
			let mut lost = a.create_empty(group::Info { start: 5 }).unwrap();
			lost.write_frame(Frame::new(ts(5), b"x".as_ref())).unwrap();
			write(&a, 6);
			lost.handle().abort(failure()).unwrap();
		} else {
			write(&a, 6);
		}
		a.clone().abort(failure()).unwrap();
		routes.end(Err(failure()));
		let items = drain_items(&mut sub);
		let expected: &[&str] = match cut {
			true => &["gap 5..6 not found", "group 6"],
			false => &["group 6"],
		};
		assert_eq!(items[..items.len() - 1], *expected, "cut {cut}: {items:?}");
	}
}

/// A route dies having cut short every group it sent, and the reader, handed nothing yet, lets its
/// copy go. The next route has none of the first group, and says so as the group above lands: the
/// first is a gap, however the route puts it.
#[test]
#[cfg(feature = "async")]
fn a_first_group_lost_with_its_copy_is_a_gap() {
	for dropped in [false, true] {
		let routes = Producer::new();
		let logical = logical(&routes);
		let a = received_copy();
		routes.serve(a.consume());
		let mut sub = history(&logical).ordered();
		let failure = || Error::Stream(StreamError::Session(SessionError::Cancel));
		for key in [5, 6] {
			let mut lost = a.create_empty(group::Info { start: key }).unwrap();
			lost.write_frame(Frame::new(ts(key), b"x".as_ref())).unwrap();
			lost.handle().abort(failure()).unwrap();
		}
		a.clone().abort(failure()).unwrap();
		drop(a);

		let mut b = received_copy();
		b.starts_at_keys();
		let fills = b.requests();
		b.start_resolved(6).unwrap();
		routes.serve(b.consume());
		for _ in 0..3 {
			assert_eq!(drain_items(&mut sub), [""; 0], "dropped {dropped}");
		}
		let mut asked = Vec::new();
		while let Poll::Ready(Ok(Some(fill))) = fills.poll_requested_fill(&kio::Waiter::noop()) {
			asked.push(fill);
		}
		assert!(!asked.is_empty(), "dropped {dropped}: the lost group is asked for");
		for fill in asked {
			if dropped {
				fill.drop_groups(5..6);
			}
		}
		write(&b, 6);
		assert_eq!(
			drain_items(&mut sub),
			["gap 5..6 not found", "group 6"],
			"dropped {dropped}"
		);
	}
}

/// A front's reader ends with a retryable error once its route leaves more starts between its
/// groups unnamed than a reader may remember, and a new subscription reads on.
#[test]
#[cfg(feature = "async")]
fn unnamed_gaps_past_the_limit_end_a_front_reader() {
	let limit = crate::model::record::MAX_GAPS as u64;
	let routes = Producer::new();
	let logical = track::RouteRequest::new(Arc::new(broadcast::Info::default()), "test", routes.consume())
		.accept(crate::track::Info::timed());
	let source = track::Producer::new(
		Arc::new(broadcast::Info::default()),
		"test",
		crate::track::Info::timed(),
	);
	source.received();
	source.proven();
	routes.serve(source.consume());
	let subscribe = || match logical
		.consume()
		.subscribe(Subscription::default().with_max(None))
		.poll_ok(&kio::Waiter::noop())
	{
		Poll::Ready(Ok(sub)) => sub,
		_ => panic!("logical subscription should resolve"),
	};
	let write = |key| {
		let frame = Frame::new(ts(key), &b"x"[..]);
		source.create_group(frame).unwrap().finish_at(key + 1).unwrap();
	};
	let mut sub = subscribe();
	let mut ended = None;
	for n in 0..2 * limit {
		write(2 * n);
		match sub.poll_recv_group(&kio::Waiter::noop()) {
			Poll::Ready(Ok(Some(group))) => assert_eq!(group.start, 2 * n),
			Poll::Ready(Err(err)) => {
				ended = Some((n, err));
				break;
			}
			_ => panic!("group {n} is unread"),
		}
	}
	let (n, err) = ended.expect("the reader ends");
	assert!(n > limit, "ended after {n} groups");
	assert!(err.transient(), "{err}");

	let mut again = subscribe();
	assert!(matches!(
		again.poll_recv_group(&kio::Waiter::noop()),
		Poll::Ready(Ok(Some(group))) if group.start == 2 * n
	));
	write(2 * n + 2);
	assert!(matches!(
		again.poll_recv_group(&kio::Waiter::noop()),
		Poll::Ready(Ok(Some(group))) if group.start == 2 * n + 2
	));
}

/// Only the serving copy accounts for a gap: once a route failed over, what the old copy counted
/// as accounted for stays open for the new route to deliver.
#[test]
#[cfg(feature = "async")]
fn only_the_serving_copy_accounts_for_a_gap() {
	use crate::model::record::Gap;
	let routes = Producer::new();
	let logical = track::RouteRequest::new(Arc::new(broadcast::Info::default()), "test", routes.consume())
		.accept(crate::track::Info::timed());
	let source = || {
		let source = track::Producer::new(
			Arc::new(broadcast::Info::default()),
			"test",
			crate::track::Info::timed(),
		);
		source.received();
		source.proven();
		for key in [0, 10] {
			let frame = Frame::new(ts(key), &b"x"[..]);
			source.create_group(frame).unwrap().finish_at(key + 1).unwrap();
		}
		source
	};
	let first = source();
	// Skips past what a track retains leave the lowest accounted for, with no verdict held.
	let last = 100 + 4 * track::MAX_FINAL_RUNS as u64;
	first.skip_groups(5..6);
	for key in (100..last).step_by(2) {
		first.skip_groups(key..key + 1);
	}
	routes.serve(first.consume());
	let mut sub = match logical
		.consume()
		.subscribe(Subscription::default().with_max(None))
		.poll_ok(&kio::Waiter::noop())
	{
		Poll::Ready(Ok(sub)) => sub,
		_ => panic!("logical subscription should resolve"),
	};
	let look = |sub: &track::Subscriber| {
		let mut gaps = [(5..6, Gap::Open)];
		sub.look_up_gaps(&mut gaps);
		gaps[0].1
	};
	let _ = recv(&mut sub);
	assert_eq!(look(&sub), Gap::Given);

	let second = source();
	routes.serve(second.consume());
	let _newer = second.create_group(Frame::new(ts(20), &b"x"[..])).unwrap();
	assert_eq!(recv(&mut sub).start, 20);
	assert_eq!(look(&sub), Gap::Open);
}

/// A wire is told of every key of the window it reads, handed out or given up, however its reads
/// interleave with its drop polls while the publisher expires the groups: one it is told nothing
/// of, its subscriber waits on for good.
#[test]
#[cfg(feature = "async")]
fn a_wire_is_told_of_every_key_that_expires_as_it_reads() {
	const STEP: u64 = 100;
	let mut state = 0x9E37_79B9_7F4A_7C15_u64;
	let mut below = |limit: u64| {
		state ^= state << 13;
		state ^= state >> 7;
		state ^= state << 17;
		state % limit
	};
	for case in 0..300 {
		let held = 2 + below(20);
		let before = 1 + below(60);
		let window = 1 + below(before + 20);
		let front = below(2) == 0;
		let routes = Producer::new();
		let logical = logical(&routes);
		let source = track::Producer::new(
			Arc::new(broadcast::Info::default()),
			"video",
			crate::track::Info::timed().with_max_age(Duration::from_millis(held * STEP)),
		);
		routes.serve(source.consume());
		let mut next = 0;
		let mut publish = |source: &track::Producer| {
			append(source, next * STEP);
			next += 1;
			elapse(source, Duration::from_millis(STEP));
		};
		for _ in 0..before {
			publish(&source);
		}
		let end = window * STEP;
		let range = track::Range::groups(0..end).with_order(crate::track::Order::Ascending);
		let all = Subscription::default().with_ranges([range]);
		let consumer = if front { logical.consume() } else { source.consume() };
		let mut sub = consumer.subscribe(all).now_or_never().unwrap().unwrap();
		let mut told = rangemap::RangeSet::new();
		if let Poll::Ready((run, _)) = sub.poll_drop(&kio::Waiter::noop()) {
			told.insert(run);
		}
		let mut plan = Vec::new();
		let steps = 40 + below(40);
		for step in 0..steps + 3 {
			let (drops, groups) = match step < steps {
				true => (below(4), below(3)),
				false => (1000, 1000),
			};
			plan.push((drops, groups));
			for _ in 0..drops {
				let Poll::Ready((run, _)) = sub.poll_drop(&kio::Waiter::noop()) else {
					break;
				};
				told.insert(run);
			}
			for _ in 0..groups {
				let Poll::Ready(Ok(Some(group))) = sub.poll_recv_group(&kio::Waiter::noop()) else {
					break;
				};
				told.insert(group.start..group.start + 1);
				sub.record_mut()
					.tell(group.start..group.start + 1, crate::model::record::Report::Final);
			}
			if below(3) == 0 || step >= steps {
				publish(&source);
			}
		}
		for _ in 0..held + window {
			publish(&source);
		}
		for _ in 0..3 {
			while let Poll::Ready((run, _)) = sub.poll_drop(&kio::Waiter::noop()) {
				told.insert(run);
			}
			while let Poll::Ready(Ok(Some(group))) = sub.poll_recv_group(&kio::Waiter::noop()) {
				told.insert(group.start..group.start + 1);
			}
		}
		let untold: Vec<_> = told.gaps(&(0..end)).collect();
		assert!(
			untold.is_empty(),
			"case {case}, front {front}: {before} groups each held for {held}, a window of {window}, \
			 read by (drops, groups) {plan:?}, leaves {untold:?} untold"
		);
	}
}

#[cfg(feature = "async")]
const GAP_BUDGET: Duration = Duration::from_millis(300);
/// How long each route serves: [`GAP_BUDGET`] runs out during the second.
#[cfg(feature = "async")]
const FLAP: Duration = Duration::from_millis(200);

/// Let `duration` pass, then collect `pool` as its driver does, waking what waits on a deadline.
#[cfg(feature = "async")]
async fn pass(pool: &crate::cache::Pool, duration: Duration) {
	kio::clock::sleep(duration).await;
	pool.poll(crate::model::clock::wall(), &kio::Waiter::noop());
}

/// A route's received copy cached in `pool`, as every route of one origin is.
#[cfg(feature = "async")]
fn pooled_copy(pool: &crate::cache::Pool) -> track::Producer {
	let broadcast = broadcast::Info {
		pool: pool.clone(),
		..Default::default()
	};
	let copy = track::Producer::new(Arc::new(broadcast), "video", crate::track::Info::timed());
	copy.received();
	copy
}

/// A route replacing the one that lost group 1: it repeats group 2 and leaves the fill below
/// unanswered.
#[cfg(feature = "async")]
fn repeats_the_successor(routes: &Producer, pool: &crate::cache::Pool) -> (track::Producer, track::Requests) {
	let mut copy = pooled_copy(pool);
	let fills = copy.requests();
	copy.start_resolved(2).unwrap();
	routes.serve(copy.consume());
	write(&copy, 2);
	(copy, fills)
}

/// Fail `copy` as a lost session does.
#[cfg(feature = "async")]
fn lose(copy: track::Producer) {
	copy.abort(Error::Stream(StreamError::Session(SessionError::Cancel)))
		.unwrap();
}

/// Answer the fill waiting on `fills` with group `key`, which still owes the rest until dropped.
#[cfg(feature = "async")]
fn answer(fills: &track::Requests, key: u64) -> track::FillGroups {
	let Poll::Ready(Ok(Some(fill))) = fills.poll_requested_fill(&kio::Waiter::noop()) else {
		panic!("the route is asked for group {key}");
	};
	let mut group = fill.accept(key, None).unwrap().expect("a fresh group");
	group.write_frame(Frame::new(ts(key), b"x".as_ref())).unwrap();
	group.finish().unwrap();
	fill
}

/// Routes that each repeat only the lost group's successor share one budget for it: the reader
/// passes it once the whole wait reaches the budget, however fresh the route serving then.
#[kio::test]
#[cfg(feature = "async")]
async fn failing_routes_share_one_budget_for_a_lost_group() {
	for cut in [false, true] {
		let routes = Producer::new();
		let (a, mut sub) = died_above_a_lost_group(&routes, GAP_BUDGET, cut);
		let pool = a.broadcast().pool.clone();
		pass(&pool, Duration::ZERO).await;
		assert_eq!(drain_items(&mut sub), [""; 0], "cut {cut}");
		pass(&pool, FLAP).await;
		let (b, _b_fills) = repeats_the_successor(&routes, &pool);
		assert_eq!(drain_items(&mut sub), [""; 0], "cut {cut}: within the budget");
		lose(b);
		let (_c, _c_fills) = repeats_the_successor(&routes, &pool);
		assert_eq!(drain_items(&mut sub), [""; 0], "cut {cut}: within the budget");
		// No route event wakes the parked read, only the gap's deadline.
		let moment = Duration::from_millis(1);
		pass(&pool, GAP_BUDGET - FLAP - moment).await;
		assert_eq!(drain_items(&mut sub), [""; 0], "cut {cut}: within the budget");
		pass(&pool, moment).await;
		assert_eq!(drain_items(&mut sub), ["gap 1..2 old", "group 2"], "cut {cut}");
	}
}

/// A route that answers for the lost group within what is left of its budget still delivers it in
/// order, and a reader with a wider budget, or none, waits its own out.
#[kio::test]
#[cfg(feature = "async")]
async fn a_later_route_fills_a_lost_group_within_the_readers_own_budget() {
	for (max, flaps) in [(Some(GAP_BUDGET), 1), (Some(10 * FLAP), 6), (None, 20)] {
		let routes = Producer::new();
		let (a, mut sub) = died_above_a_lost_group(&routes, max.unwrap_or(HOUR), true);
		let pool = a.broadcast().pool.clone();
		pass(&pool, Duration::ZERO).await;
		if max.is_none() {
			sub.update(Subscription::default().with_max(None)).unwrap();
		}
		assert_eq!(drain_items(&mut sub), [""; 0], "{max:?}");
		for _ in 0..flaps - 1 {
			pass(&pool, FLAP).await;
			let (copy, _fills) = repeats_the_successor(&routes, &pool);
			assert_eq!(drain_items(&mut sub), [""; 0], "{max:?}");
			lose(copy);
		}
		pass(&pool, FLAP).await;
		let (_last, fills) = repeats_the_successor(&routes, &pool);
		assert_eq!(drain_items(&mut sub), [""; 0], "{max:?}");
		let _fill = answer(&fills, 1);
		assert_eq!(drain_items(&mut sub), ["group 1", "group 2"], "{max:?}");
	}
}

/// Moving the reader's `max` judges the wait again from where it started, not from the change.
#[kio::test]
#[cfg(feature = "async")]
async fn a_moved_budget_judges_a_lost_groups_wait_from_its_start() {
	for widened in [Some(5 * FLAP), None] {
		let routes = Producer::new();
		let (a, mut sub) = died_above_a_lost_group(&routes, GAP_BUDGET, true);
		let pool = a.broadcast().pool.clone();
		pass(&pool, Duration::ZERO).await;
		pass(&pool, FLAP).await;
		let (b, _b_fills) = repeats_the_successor(&routes, &pool);
		assert_eq!(drain_items(&mut sub), [""; 0]);
		lose(b);
		let (_c, _c_fills) = repeats_the_successor(&routes, &pool);
		sub.update(Subscription::default().with_max(widened)).unwrap();
		pass(&pool, 2 * FLAP).await;
		assert_eq!(drain_items(&mut sub), [""; 0], "{widened:?}: past the old budget");
		sub.update(Subscription::default().with_max(GAP_BUDGET)).unwrap();
		let items = drain_items(&mut sub);
		assert_eq!(items, ["gap 1..2 old", "group 2"], "{widened:?}");
	}
}

/// A hole in the feed of the route serving now is that route's own: after the gap the switch left
/// runs out, the hole is still waited for on its own clock.
#[kio::test]
#[cfg(feature = "async")]
async fn a_hole_in_the_next_routes_feed_keeps_its_own_budget() {
	let routes = Producer::new();
	let (a, mut sub) = died_above_a_lost_group(&routes, GAP_BUDGET, true);
	let pool = a.broadcast().pool.clone();
	pass(&pool, Duration::ZERO).await;
	assert_eq!(drain_items(&mut sub), [""; 0]);
	pass(&pool, GAP_BUDGET / 3).await;
	let (b, _fills) = repeats_the_successor(&routes, &pool);
	assert_eq!(drain_items(&mut sub), [""; 0]);
	pass(&pool, GAP_BUDGET / 6).await;
	write(&b, 4);
	assert_eq!(drain_items(&mut sub), [""; 0]);
	pass(&pool, GAP_BUDGET / 2).await;
	assert_eq!(drain_items(&mut sub), ["gap 1..2 old", "group 2"]);
	let moment = Duration::from_millis(1);
	pass(&pool, GAP_BUDGET / 2 - moment).await;
	assert_eq!(drain_items(&mut sub), [""; 0]);
	pass(&pool, moment).await;
	assert_eq!(drain_items(&mut sub), ["gap 3..4 old", "group 4"]);
}

/// A route's backfill brings a group between two lost ones and never the first: once the budget for
/// the first runs out across routes, the one it brought still goes out ahead of the successor.
#[kio::test]
#[cfg(feature = "async")]
async fn a_backfilled_group_behind_an_expired_gap_is_not_passed() {
	let routes = Producer::new();
	let logical = logical(&routes);
	let a = received_copy();
	routes.serve(a.consume());
	let mut sub = subscribe(&logical, GAP_BUDGET).ordered();
	write(&a, 0);
	assert_eq!(drain_items(&mut sub), ["group 0"]);
	let pool = a.broadcast().pool.clone();
	pass(&pool, Duration::ZERO).await;
	write(&a, 5);
	lose(a.clone());
	assert_eq!(drain_items(&mut sub), [""; 0]);
	pass(&pool, FLAP).await;
	let mut b = pooled_copy(&pool);
	let fills = b.requests();
	b.start_resolved(5).unwrap();
	routes.serve(b.consume());
	write(&b, 5);
	assert_eq!(drain_items(&mut sub), [""; 0]);
	let _fill = answer(&fills, 3);
	assert_eq!(drain_items(&mut sub), [""; 0], "1 and 2 may still land");
	pass(&pool, GAP_BUDGET - FLAP).await;
	let items = drain_items(&mut sub);
	assert_eq!(items, ["gap 1..3 old", "group 3", "gap 4..5 old", "group 5"]);
}

/// A route that aborted once its wire settled leaves a late reader nothing to wait for, whether the
/// reader's own range bounds it or a switch capped the copy: it ends as a plain read of the copy
/// does. One reaching below still meets the group the route lost, until another route settles.
#[test]
#[cfg(feature = "async")]
fn a_bounded_read_past_what_a_settled_route_lost_ends() {
	for start in [0, 1] {
		for (end, switched) in [
			(None, false),
			(Some(2), false),
			(Some(5), false),
			(None, true),
			(Some(5), true),
		] {
			let label = format!("{start}..={end:?}, switched={switched}");
			let routes = Producer::new();
			let logical = logical(&routes);
			let mut a = received_copy();
			a.anchored();
			a.proven();
			a.start_at(0).unwrap();
			routes.serve(a.consume());
			a.create_empty(group::Info { start: 0 }).unwrap().abort();
			write(&a, 1);
			write(&a, 2);
			let subscription = Subscription::default().with_ranges([track::Range {
				start: track::Start::Time(start),
				end,
				..Default::default()
			}]);
			let subscribed = logical.consume().subscribe(subscription).now_or_never();
			let mut sub = subscribed.unwrap().unwrap();
			let mut got = drain(&mut sub, false);
			got.sort_unstable();
			assert_eq!(got, [1, 2], "{label}");
			let mut b = received_copy();
			if switched {
				b.anchored();
				b.proven();
				b.start_resolved(2).unwrap();
				routes.serve(b.consume());
				assert_eq!(drain(&mut sub, false), [0; 0], "{label}");
			}
			a.finish_at(track::Position::group(3)).unwrap();
			a.finish_shared().unwrap();
			a.clone().abort(Error::Timeout).unwrap();
			if switched {
				write(&b, 3);
				assert_eq!(drain(&mut sub, false), [3], "{label}");
				b.finish_at(track::Position::group(4)).unwrap();
				b.finish_shared().unwrap();
			}
			let read = sub.poll_recv_group(&fresh());
			// The route a switch left serving settled its own end, so no other brings group 0 either.
			if start == 1 || switched {
				assert!(matches!(read, Poll::Ready(Ok(None))), "{label}");
			} else {
				assert!(!matches!(read, Poll::Ready(Ok(_))), "{label}");
			}
		}
	}
}
